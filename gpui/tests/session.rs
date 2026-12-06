//! Headless acceptance for the one application-wide core session.
//!
//! Every fixture owns a temporary HOME/data directory and a real Git repository;
//! no test reads or writes a user's application data.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px};
use treering::app_state::{AppEvent, AppState, GraphSelectionRequest};
use treering::data::{GraphLayout, RepoGraph, append_graph_page, load_repo, repo_graph_from_result};
use treering::jobs::Jobs;
use treering::session::{CoreSession, StorageMode};
use treering::view::WindowView;
use treering_core::notice::Notice;
use treering_core::types::{
    LoadGraphRequest, Preferences, PreferencesPatch, GraphSelection, SearchPatch,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());
const DEFAULT_SESSION_LIMIT: usize = 100;

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-session-test-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TEST_GIT") {
        return PathBuf::from(path);
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git executable not found");
}

fn git(root: &Path, home: &Path, args: &[&str]) -> String {
    let output = Command::new(git_binary())
        .current_dir(root)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(root: &Path, home: &Path, commits: usize) {
    std::fs::create_dir_all(root).unwrap();
    git(root, home, &["init", "-q", "-b", "main"]);
    for index in 0..commits {
        std::fs::write(root.join(format!("f{index}.txt")), b"line\n").unwrap();
        git(root, home, &["add", "-A"]);
        git(root, home, &["commit", "-q", "-m", &format!("commit {index}")]);
    }
}

/// Register -> scan -> open one repository through the public core registry.
fn open_registered(
    session: &CoreSession,
    root: &Path,
) -> Result<(String, String), treering_core::types::AppError> {
    let service = session.service();
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => {
            panic!("fixture picker cancelled")
        }
    };
    let list = {
        let lease = service.begin_project_operation()?;
        service.list_projects(&lease, None)?
    };
    let project = list
        .list
        .projects
        .iter()
        .find(|project| project.project_id == project_id)
        .expect("registered project");
    let scan = service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
        request_id: "session-scan".into(),
        project_id: project_id.clone(),
        expected_generation: project.scan.generation,
    })?;
    let snapshot = service.refresh_project_tree(scan)?;
    let repository_id = snapshot
        .tree
        .as_ref()
        .expect("project tree")
        .repositories
        .iter()
        .find(|repository| repository.is_project_root)
        .expect("project root")
        .repository_id
        .clone();
    let opened = service.open_project(&service.begin_open(&project_id, &repository_id)?)?;
    Ok((opened.repo.repo_id, repository_id))
}

fn settle_graph(state: &gpui::Entity<AppState>, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !state.read_with(cx, |state, _| state.graph().is_some()) {
        assert!(Instant::now() < deadline, "graph did not publish");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn settle_t5_graph(window: &gpui::Entity<WindowView>, state: &gpui::Entity<AppState>, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !state.read_with(cx, |state, _| state.graph().is_some()) {
        let graph = window.read_with(cx, |v, _| v.graph());
        graph.read_with(cx, |g, _| assert!(g.load_error().is_none(), "graph error: {:?}", g.load_error()));
        assert!(Instant::now() < deadline, "no graph: {:?}", state.read_with(cx, |s, _| (s.has_repo(), s.startup_error().map(str::to_owned), s.status().cloned())));
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[gpui::test]
fn t5_live_find_selects_exact_refs_and_rebinds_on_reload(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("exact-refs");
    let repo = temp.0.join("repo");
    init_repo(&repo, &temp.0, 3);
    let parent = git(&repo, &temp.0, &["rev-parse", "HEAD^" ]);
    let root = git(&repo, &temp.0, &["rev-parse", "HEAD^^" ]);
    let tip = git(&repo, &temp.0, &["rev-parse", "HEAD"]);
    git(&repo, &temp.0, &["branch", "feature/topic", &parent]);
    git(&repo, &temp.0, &["branch", "topic", &tip]);
    git(&repo, &temp.0, &["update-ref", "refs/remotes/origin/feature/topic", &root]);
    git(&repo, &temp.0, &["tag", "feature/topic", &tip]);
    let session = CoreSession::open_in(temp.0.join("data")).unwrap();
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(Some(repo.clone()), session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    settle_t5_graph(&window, &state, cx);
    let click = |cx: &mut VisualTestContext, selector| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    };
    // The picker lists only local and currently displayed remote branches; a
    // tag with the very same short name is not a branch row. Selecting each
    // row still binds its exact retained ref id, including the slash-named
    // local branch and the slash-named remote that share the `feature/topic`
    // tail. The assertions read the retained id back into the native raw name,
    // so a same-name tag or same-name branch can never be confused.
    click(cx, "find-branch-toggle");
    assert!(
        cx.debug_bounds("find-branch-option-refs/tags/feature/topic")
            .is_none(),
        "the branch picker must not offer tag rows"
    );
    click(cx, "find-branch-option-all");
    settle_t5_graph(&window, &state, cx);
    for (selector, raw, oid) in [
        (
            "find-branch-option-refs/heads/feature/topic",
            "refs/heads/feature/topic",
            &parent,
        ),
        (
            "find-branch-option-refs/remotes/origin/feature/topic",
            "refs/remotes/origin/feature/topic",
            &root,
        ),
    ] {
        click(cx, "find-branch-toggle");
        click(cx, "find-branch-option-all");
        settle_t5_graph(&window, &state, cx);
        click(cx, "find-branch-toggle");
        click(cx, selector);
        click(cx, "find-branch-done");
        settle_t5_graph(&window, &state, cx);
        let selected = state.read_with(cx, |s, _| {
            let graph = s.core_graph().unwrap();
            assert_eq!(&graph.commits[0].hash, oid);
            let treering_core::types::EffectiveSelection::Branches { ref_ids, .. } = &graph.selection else { panic!("not filtered") };
            assert_eq!(ref_ids.len(), 1, "one exact row binds one exact ref id");
            let selected_ref = graph.refs.iter().find(|r| r.ref_id == ref_ids[0]).unwrap();
            let native = s.native_refs().iter().find(|r| r.raw_name == raw.as_bytes()).unwrap();
            assert_eq!(&selected_ref.r#type, &native.kind);
            assert_eq!(&selected_ref.name, &native.name);
            (graph.query_id.clone(), ref_ids[0].clone())
        });
        state.update(cx, |s, cx| s.refresh_graph(cx));
        settle_t5_graph(&window, &state, cx);
        state.read_with(cx, |s, _| {
            let graph = s.core_graph().unwrap();
            assert_ne!(graph.query_id, selected.0);
            assert_eq!(&graph.commits[0].hash, oid);
            let treering_core::types::EffectiveSelection::Branches { ref_ids, .. } = &graph.selection else { panic!("not filtered") };
            assert_ne!(ref_ids, &[selected.1]);
            let native = s.native_refs().iter().find(|r| r.raw_name == raw.as_bytes()).unwrap();
            let rebound = graph.refs.iter().find(|r| r.ref_id == ref_ids[0]).unwrap();
            assert_eq!(
                (&rebound.name, &rebound.r#type),
                (&native.name, &native.kind),
                "a reload rebinds the same raw branch, never the same-name tag"
            );
        });
    }
    // The same-name tag stays externally selectable through the same AppState
    // request authority, even though the mounted picker does not offer it.
    let (tag_request, tag_label) = state.read_with(cx, |s, _| {
        let tag = s
            .native_refs()
            .iter()
            .find(|r| r.raw_name == b"refs/tags/feature/topic")
            .unwrap();
        let tag_id = s
            .core_graph()
            .unwrap()
            .refs
            .iter()
            .find(|r| r.name == tag.name && r.r#type == tag.kind)
            .unwrap()
            .ref_id
            .clone();
        let branch = s
            .native_refs()
            .iter()
            .find(|r| r.raw_name == b"refs/heads/feature/topic")
            .unwrap();
        assert_eq!(tag.name, branch.name, "the fixture shares one short name");
        let mut request = s.graph_request().clone();
        request.selection = GraphSelectionRequest::Branches {
            ref_ids: vec![tag_id],
            names: Vec::new(),
            globs: Vec::new(),
        };
        (request, tag.name.clone())
    });
    state.update(cx, |s, cx| s.set_graph_request(tag_request, cx));
    settle_t5_graph(&window, &state, cx);
    let selected_tag = state.read_with(cx, |s, _| {
        let graph = s.core_graph().unwrap();
        assert_eq!(&graph.commits[0].hash, &tip);
        let treering_core::types::EffectiveSelection::Branches { ref_ids, .. } = &graph.selection else { panic!("not filtered") };
        assert_eq!(ref_ids.len(), 1);
        let selected_ref = graph.refs.iter().find(|r| r.ref_id == ref_ids[0]).unwrap();
        assert_eq!(selected_ref.name, tag_label.as_str());
        assert_eq!(selected_ref.r#type, treering_core::types::RefType::Tag);
        (graph.query_id.clone(), ref_ids[0].clone())
    });
    // Reload must retain the exact external tag selection even though a
    // same-name branch exists in the same repository.
    state.update(cx, |s, cx| s.refresh_graph(cx));
    settle_t5_graph(&window, &state, cx);
    state.read_with(cx, |s, _| {
        let graph = s.core_graph().unwrap();
        assert_ne!(graph.query_id, selected_tag.0);
        assert_eq!(&graph.commits[0].hash, &tip);
        let treering_core::types::EffectiveSelection::Branches { ref_ids, .. } = &graph.selection else { panic!("not filtered") };
        assert_ne!(ref_ids, &[selected_tag.1]);
        let selected_ref = graph.refs.iter().find(|r| r.ref_id == ref_ids[0]).unwrap();
        assert_eq!(selected_ref.name, tag_label.as_str());
        assert_eq!(selected_ref.r#type, treering_core::types::RefType::Tag);
    });
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn t5_action_intents_reach_existing_dialog_without_implicit_consent(cx: &mut TestAppContext) {
    use treering::app_state::{ActionIntent, RowTarget};
    use treering_core::types::{Action, ResetMode};
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("intents");
    let repo = temp.0.join("repo");
    init_repo(&repo, &temp.0, 2);
    let session = CoreSession::open_in(temp.0.join("data")).unwrap();
    session.install_user_env();
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(Some(repo.clone()), session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    settle_t5_graph(&window, &state, cx);
    let request = |state: &AppState, needs_dialog, action| ActionIntent {
        repo_epoch: state.repo_epoch(), graph_revision: state.graph_revision(),
        target: RowTarget::Commit { oid: state.core_graph().unwrap().commits[1].hash.clone() },
        description: "Fixture intent".into(), needs_dialog, action,
    };
    let parent = git(&repo, &temp.0, &["rev-parse", "HEAD^"]);
    let head = git(&repo, &temp.0, &["rev-parse", "HEAD"]);
    let mut stale = state.read_with(cx, |s, _| request(s, true, Action::CheckoutCommit { oid: parent.clone() }));
    stale.graph_revision += 1;
    assert!(!state.update(cx, |s, cx| s.request_action(stale, cx)));
    let unsupported = state.read_with(cx, |s, _| request(s, false, Action::DropCommit { oid: parent.clone() }));
    state.update(cx, |s, cx| s.request_action(unsupported, cx));
    let deadline = Instant::now() + Duration::from_secs(3);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline);
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    assert!(cx.debug_bounds("treering-action-dialog").is_none());
    let click = |cx: &mut VisualTestContext, selector| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    };
    // gpui's test-support `debug_bounds` map is append-only, so a dialog selector
    // painted for an earlier intent stays visible after it closes. Gate each
    // intent on the dialog title unique to it, then paint once so the clicks
    // below use this dialog's hitboxes rather than the previous frame.
    for (needs_dialog, action, dialog_selector) in [
        (
            false,
            Action::ResetBranch { oid: parent.clone(), mode: ResetMode::Hard },
            "treering-action-title-重置当前分支",
        ),
        (
            true,
            Action::CreateBranch { name: "prefilled".into(), target_oid: parent.clone(), checkout: false, force: false },
            "treering-action-title-创建分支",
        ),
    ] {
        let intent = state.read_with(cx, |s, _| request(s, needs_dialog, action));
        assert!(state.update(cx, |s, cx| s.request_action(intent, cx)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while cx.debug_bounds(dialog_selector).is_none() {
            assert!(Instant::now() < deadline, "the actions owner did not show the required dialog");
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        // One more paint cycle makes the title/hitbox frame current.
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert_eq!(git(&repo, &temp.0, &["rev-parse", "HEAD"]), head);
        assert_eq!(git(&repo, &temp.0, &["branch", "--list", "prefilled"]), "");
        click(cx, "treering-action-submit");
        assert!(!state.read_with(cx, |s, _| s.action_running()), "submit without trust must never start Git");
        if !needs_dialog {
            click(cx, "treering-action-cancel");
        } else {
            click(cx, "treering-action-trust");
            click(cx, "treering-action-submit");
            let deadline = Instant::now() + Duration::from_secs(5);
            while state.read_with(cx, |s, _| s.action_running()) {
                assert!(Instant::now() < deadline, "confirmed prefilled action did not finish");
                cx.executor().advance_clock(Duration::from_millis(20));
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(1));
            }
            assert_eq!(git(&repo, &temp.0, &["rev-parse", "refs/heads/prefilled"]), parent);
        }
    }
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn t5_reclick_displayed_repo_supersedes_switch_before_admission(cx: &mut TestAppContext) {
    use treering_core::service::project_tree_test_support::{active_snapshot, before_open};
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("latest-open");
    let a = temp.0.join("a");
    let b = temp.0.join("b");
    init_repo(&a, &temp.0, 1);
    init_repo(&b, &temp.0, 1);
    let session = CoreSession::open_in(temp.0.join("data")).unwrap();
    let (_, b_leaf) = open_registered(&session, &b).unwrap();
    let (a_id, a_leaf) = open_registered(&session, &a).unwrap();
    let service = session.service();
    let list = service.list_projects(&service.begin_project_operation().unwrap(), None).unwrap();
    let selector = |root: &Path, leaf: &str| -> (&'static str, &'static str) {
        let project = list.list.projects.iter().find(|p| p.display_path == root.display().to_string()).unwrap();
        (Box::leak(format!("treering-project-tree-project-{}", project.project_id).into_boxed_str()),
         Box::leak(format!("treering-project-tree-repo-{}-{leaf}", project.project_id).into_boxed_str()))
    };
    let (a_project, a_row) = selector(&a, &a_leaf);
    let (b_project, b_row) = selector(&b, &b_leaf);
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |v, _| v.state());
    state.update(cx, |s, cx| s.open_session_repo(a.clone(), a_id.clone(), None, cx));
    let click = |cx: &mut VisualTestContext, selector| {
        let deadline = Instant::now() + Duration::from_secs(5);
        while cx.debug_bounds(selector).is_none() {
            assert!(Instant::now() < deadline, "missing {selector}");
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        let bounds = cx.debug_bounds(selector).unwrap();
        cx.simulate_click(bounds.center(), Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, a_project);
    click(cx, b_project);
    settle_t5_graph(&window, &state, cx);
    let revision = state.read_with(cx, |s, _| s.graph_revision());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    before_open(service, move || { entered_tx.send(()).unwrap(); let _ = release_rx.recv_timeout(Duration::from_secs(5)); });
    click(cx, b_row);
    entered_rx.recv_timeout(Duration::from_secs(3)).expect("B open worker reached the pre-lease gate");
    click(cx, a_row);
    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline, "open or refresh did not finish");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    assert_eq!(active_snapshot(service).unwrap().1.as_deref(), Some(a_id.as_str()));
    assert_eq!(state.read_with(cx, |s, _| s.requested_path().to_path_buf()), a);
    assert!(state.read_with(cx, |s, _| s.graph_revision()) > revision);
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn t5_read_only_action_request_is_refused_before_dispatch(cx: &mut TestAppContext) {
    use treering::app_state::{ActionIntent, RowTarget};
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("read-only-action");
    let data = temp.0.join("data");
    let writer = CoreSession::open_in(data.clone()).unwrap();
    let reader = CoreSession::open_in(data).unwrap();
    let state = cx.new(|cx| AppState::new_launch_with_session(None, reader.clone(), Jobs::default(), cx));
    assert!(!state.update(cx, |s, cx| s.request_action(ActionIntent {
        repo_epoch: s.repo_epoch(), graph_revision: s.graph_revision(),
        action: treering_core::types::Action::CheckoutCommit { oid: "0".repeat(40) },
        target: RowTarget::Commit { oid: "0".repeat(40) },
        description: "Read-only checkout".into(), needs_dialog: true,
    }, cx)));
    assert!(state.read_with(cx, |s, _| s.status().unwrap().text.contains("another instance")));
    reader.shutdown();
    writer.shutdown();
}

#[test]
fn session_opens_and_closes_a_fresh_data_directory() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("fresh");
    let data = temp.0.join("data");
    let session = CoreSession::open_in(data.clone()).expect("fresh session");
    assert_eq!(session.storage_mode(), StorageMode::Writable);
    assert_eq!(session.preferences(), Preferences::default());
    assert!(!data.join("preferences-v1.json").exists());
    session.shutdown();
}

#[test]
fn second_instance_is_read_only_and_changes_the_legacy_store_not_at_all() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("reader");
    let data = temp.0.join("data");
    let owner = CoreSession::open_in(data.clone()).expect("owner");
    let reader = CoreSession::open_in(data.clone()).expect("reader");
    assert_eq!(reader.storage_mode(), StorageMode::ReadOnly);
    let patch = PreferencesPatch {
        search: Some(SearchPatch {
            regex: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    let (applied, warning) = reader.update_preferences(patch).expect("in-memory patch");
    assert!(applied.search.regex);
    assert!(warning.is_some(), "read-only changes are visibly not saved");
    assert!(!owner.preferences().search.regex);
    assert!(
        !data.join("preferences-v1.json").exists(),
        "the read-only in-memory patch must not write the owner's file"
    );
    owner.shutdown();
    reader.shutdown();
}

#[gpui::test]
fn notifications_reach_the_ui_thread(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("notice");
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let jobs = Jobs::default();
    let (tx, rx) = mpsc::channel();
    let state = cx.new(|cx| {
        AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx)
    });
    let _subscription = state.update(cx, |_, cx| {
        cx.subscribe_self(move |_, event: &AppEvent, _| {
            if let AppEvent::PromptPending { generation } = event {
                let _ = tx.send((*generation, std::thread::current().id()));
            }
        })
    });
    let ui_thread = std::thread::current().id();
    std::thread::spawn(move || session.dispatch_notice(Notice::PromptPending(9)));
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if let Ok((generation, thread)) = rx.try_recv() {
            assert_eq!(generation, 9);
            assert_eq!(thread, ui_thread, "the event must be emitted on the UI thread");
            break;
        }
        assert!(Instant::now() < deadline, "notice was not delivered");
        std::thread::sleep(Duration::from_millis(2));
    }
    jobs.join_after_exit();
}

#[gpui::test]
fn one_preferences_handle_serves_find_and_sidebar_readers(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("prefs");
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let jobs = Jobs::default();
    let state = cx.new(|cx| {
        AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx)
    });
    state.update(cx, |state, cx| {
        state
            .update_preferences(
                PreferencesPatch {
                    search: Some(SearchPatch {
                        regex: Some(true),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                cx,
            )
            .unwrap();
    });
    assert!(session.preferences().search.regex, "find writes the one handle");
    // The sidebar reads the same handle after its own save.
    let depth_patch = PreferencesPatch {
        discovery: Some(treering_core::types::DiscoveryPatch {
            scan_depth: Some(8),
            ..Default::default()
        }),
        ..Default::default()
    };
    session.update_preferences(depth_patch).unwrap();
    state.update(cx, |state, cx| state.adopt_session_preferences(cx));
    assert_eq!(state.read_with(cx, |state, _| state.preferences().discovery.scan_depth), 8);
    assert_eq!(session.preferences().discovery.scan_depth, 8);
    jobs.join_after_exit();
}

#[gpui::test]
fn switching_repositories_rejects_a_late_old_page(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("stale");
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let jobs = Jobs::default();
    let state = cx.new(|cx| {
        AppState::new_launch_with_session(None, session, jobs.clone(), cx)
    });
    let old_revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        state.open_session_repo("a".into(), "repo_a".into(), None, cx);
        let layout = GraphLayout::from_commits([("a".to_string(), Vec::<String>::new())], false)
            .unwrap();
        let graph = RepoGraph {
            repo_label: "a".into(),
            path: "a".into(),
            head: Some("a".into()),
            commits: Vec::new(),
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        };
        assert!(
            !state.publish_graph(old_revision, Arc::new(graph), cx),
            "a page from the previous session must not publish"
        );
        assert!(state.graph().is_none());
    });
    jobs.join_after_exit();
}

#[test]
fn request_more_appends_the_same_layout_as_one_full_read() {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("paging");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 6);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");

    let mut options = Preferences::default().graph_options();
    options.show_stashes = false;
    options.show_uncommitted = false;
    options.show_untracked = false;
    let cancelled = treering_core::exec::CancelToken::new();
    cancelled.cancel();
    let cancelled_page = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "cancelled".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: options.clone(),
                count: 2,
            },
            cancelled,
        )
        .expect_err("a pre-cancelled job must not publish");
    assert_eq!(cancelled_page.code, treering_core::types::ErrorCode::Cancelled);
    let first = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "first".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: options.clone(),
                count: 2,
            },
            Default::default(),
        )
        .expect("initial page");
    let refs = session
        .retained_native_refs(&repo_id, &first.query_id)
        .expect("captured refs");
    let first_view = repo_graph_from_result(&first, &refs, &repo.display().to_string(), false)
        .expect("first projection");
    assert_eq!(first_view.commits.len(), 2);
    assert!(first.more_commits_available);

    let more = session
        .load_graph(
            LoadGraphRequest::More {
                request_id: "more".into(),
                repo_id: repo_id.clone(),
                query_id: first.query_id.clone(),
                count: 4,
            },
            Default::default(),
        )
        .expect("more page");
    let more_refs = session
        .retained_native_refs(&repo_id, &more.query_id)
        .expect("captured refs");
    let appended = append_graph_page(&first_view, &more, &more_refs, false)
        .expect("append")
        .expect("prefix matches");
    assert_eq!(appended.commits.len(), 6);

    let expected = load_repo(&repo, DEFAULT_SESSION_LIMIT).expect("full direct read");
    assert_eq!(
        appended
            .commits
            .iter()
            .map(|commit| (commit.hash.clone(), commit.parents.clone()))
            .collect::<Vec<_>>(),
        expected
            .commits
            .iter()
            .map(|commit| (commit.hash.clone(), commit.parents.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(appended.layout, expected.layout);
    session.shutdown();
}

#[gpui::test]
fn production_actions_reuse_the_window_service(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("actions");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 2);
    treering_core::service::reset_service_creation_count();
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    session.install_user_env();
    assert_eq!(treering_core::service::service_creation_count(), 1);
    let jobs = Jobs::default();
    let (window_view, mut cx) = cx.add_window_view({
        let session = session.clone();
        let jobs = jobs.clone();
        move |window, cx| {
            WindowView::new_launch_with_session(Some(repo.clone()), session, jobs, window, cx)
        }
    });
    let state = window_view.read_with(&*cx, |view, _| view.state());
    settle_graph(&state, &mut cx);
    assert!(state.read_with(&*cx, |state, _| state.repo_session().is_some()));
    assert_eq!(
        treering_core::service::service_creation_count(),
        1,
        "opening through the sidebar must not construct another core service"
    );
    let (token, head) = state.read_with(&*cx, |state, _| {
        (
            format!(
                "{}-{}-{}",
                state.repo_epoch(),
                state.selection_epoch(),
                state.graph_revision()
            ),
            state.selected_oid().unwrap().to_string(),
        )
    });
    let detail_selector: &'static str =
        Box::leak(format!("detail-commit-{token}-{head}").into_boxed_str());
    let deadline = Instant::now() + Duration::from_secs(30);
    while cx.debug_bounds(detail_selector).is_none() {
        assert!(Instant::now() < deadline, "session-backed details did not render");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    let file_selector: &'static str =
        Box::leak(format!("detail-file-{token}-A-f1.txt").into_boxed_str());
    let bounds = cx
        .debug_bounds(file_selector)
        .expect("session-backed changed file must render");
    cx.simulate_click(
        point(bounds.origin.x + px(6.0), bounds.origin.y + px(8.0)),
        Modifiers::none(),
    );
    let diff_selector: &'static str =
        Box::leak(format!("detail-diff-result-{token}-f1.txt-text").into_boxed_str());
    let deadline = Instant::now() + Duration::from_secs(30);
    while cx.debug_bounds(diff_selector).is_none() {
        assert!(Instant::now() < deadline, "session-backed diff did not render");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    let row = cx
        .debug_bounds("treering-row-0")
        .expect("loaded graph row must render");
    cx.simulate_mouse_down(
        point(row.origin.x + px(20.0), row.origin.y + px(10.0)),
        MouseButton::Right,
        Modifiers::none(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while cx.debug_bounds("treering-action-menu").is_none() {
        assert!(Instant::now() < deadline, "action preview did not render");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(
        treering_core::service::service_creation_count(),
        1,
        "action preparation must reuse the window session"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn app_state_request_more_publishes_the_append_atomically(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("more-ui");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 6);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state = cx.new(|cx| {
        AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx)
    });

    let mut options = Preferences::default().graph_options();
    options.show_stashes = false;
    options.show_uncommitted = false;
    options.show_untracked = false;
    let first = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "ui-first".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: options.clone(),
                count: 2,
            },
            Default::default(),
        )
        .expect("initial page");
    let refs = session
        .retained_native_refs(&repo_id, &first.query_id)
        .expect("captured refs");
    let view = repo_graph_from_result(&first, &refs, &repo.display().to_string(), false)
        .expect("projection");
    let query_id = first.query_id.clone();
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.clone(), repo_id.clone(), Some(query_id), cx);
        let live = state.graph_revision();
        let loaded = treering::data::LoadedGraph {
            view,
            result: Arc::new(first),
            native_refs: refs,
        };
        assert!(state.publish_session_graph(live, loaded, cx));
        assert!(state.more_available());
        let _ = revision;
        assert!(state.request_more(cx));
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    while state.read_with(cx, |state, _| state.loading_more()) {
        assert!(Instant::now() < deadline, "more page did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    let actual = state.read_with(cx, |state, _| state.graph().expect("graph"));
    let expected = load_repo(&repo, DEFAULT_SESSION_LIMIT).expect("full direct read");
    assert_eq!(actual.commits.len(), 6);
    assert_eq!(
        actual
            .commits
            .iter()
            .map(|commit| (commit.hash.clone(), commit.parents.clone()))
            .collect::<Vec<_>>(),
        expected
            .commits
            .iter()
            .map(|commit| (commit.hash.clone(), commit.parents.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(actual.layout, expected.layout);
    jobs.join_after_exit();
    session.shutdown();
}
