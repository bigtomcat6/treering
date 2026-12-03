//! T10 acceptance: remaining local actions, stash/workspace menus, copy
//! entries, tag details and branch-filter selection.
//!
//! Every fixture is an exclusive temporary directory. A real core session and a
//! real Git repository are used; no test touches user data or the network. The
//! actions feature is included by path so the same engine/controller code the
//! application mounts is exercised headlessly.

pub use treering::{app_state, data, graph, jobs, session, text, view, widgets};

#[path = "../src/features/actions/mod.rs"]
mod actions;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Entity, TestAppContext, point, px};
use treering::app_state::{AppState, ContextTarget, GraphSelectionRequest, RowTarget};
use treering::data::{LoadedGraph, repo_graph_from_result};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering_core::exec::UserEnv;
use treering_core::notice::Notice;
use treering_core::service::Service;
use treering_core::types::{
    ActionStatus, ChangeDetailsRequest, ChangeTarget, GraphOptions, GraphResult,
    GraphSelection, LoadGraphRequest,
};

use actions::testing::{
    ActionEngine, ActionEnvironment, ActionsController, LocalAction, Phase,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn git_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TEST_GIT") {
        let path = PathBuf::from(path);
        assert!(path.is_absolute() && path.is_file(), "TEST_GIT must be absolute");
        return std::fs::canonicalize(path).unwrap();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("git");
            if candidate.is_file() {
                return std::fs::canonicalize(candidate).unwrap();
            }
        }
    }
    panic!("git executable not found");
}

fn path_value(path: &Path) -> std::ffi::OsString {
    let mut values = vec![
        path.to_path_buf(),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    values.extend(
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>()),
    );
    let mut unique = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    std::env::join_paths(unique).unwrap()
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    global_config: PathBuf,
    git: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = loop {
            let candidate = std::env::temp_dir().join(format!(
                "treering-actions-more-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break std::fs::canonicalize(candidate).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("fixture root: {error}"),
            }
        };
        let repo = root.join("repo");
        let home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let global_config = home.join("gitconfig");
        std::fs::write(
            &global_config,
            b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n",
        )
        .unwrap();
        let fixture = Self {
            root,
            repo,
            home,
            global_config,
            git: git_binary(),
        };
        fixture.git(&["init", "-q", "--initial-branch=main"]);
        fixture
    }

    fn git_command(&self) -> Command {
        let mut command = Command::new(&self.git);
        assert!(self.repo.starts_with(&self.root));
        command
            .current_dir(&self.repo)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path_value(self.git.parent().unwrap()))
            .env("GIT_CONFIG_GLOBAL", &self.global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        command
    }

    fn git(&self, args: &[&str]) -> String {
        let output = self.git_command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "fixture git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, path: &str, contents: &[u8]) {
        let path = self.repo.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn read(&self, path: &str) -> Vec<u8> {
        std::fs::read(self.repo.join(path)).unwrap()
    }

    fn commit_file(&self, path: &str, contents: &[u8], message: &str) -> String {
        self.write(path, contents);
        self.git(&["add", path]);
        self.git(&["commit", "-q", "-m", message]);
        self.oid("HEAD")
    }

    fn oid(&self, reference: &str) -> String {
        self.git(&["rev-parse", reference])
    }

    fn stash(&self, args: &[&str]) {
        self.git(args);
    }

    fn user_env(&self) -> UserEnv {
        UserEnv::for_test(&self.home, &self.global_config, &self.git)
    }

    fn status(&self) -> String {
        self.git(&["status", "--porcelain"])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Register, scan and open one fixture repository through the public registry.
fn open_registered(
    service: &Service,
    root: &Path,
) -> Result<String, treering_core::types::AppError> {
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => panic!("picker cancelled"),
    };
    let project = {
        let lease = service.begin_project_operation()?;
        service
            .list_projects(&lease, None)?
            .list
            .projects
            .into_iter()
            .find(|project| project.project_id == project_id)
            .expect("registered project")
    };
    let scan = service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
        request_id: "t10-scan".into(),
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
    Ok(opened.repo.repo_id)
}

fn action_options() -> GraphOptions {
    let mut options = treering_core::settings::graph_options(
        &treering_core::types::Preferences::default(),
        None,
        None,
    );
    options.show_stashes = true;
    options.show_uncommitted = true;
    options.show_untracked = true;
    options
}

struct Harness {
    fixture: Fixture,
    session: Arc<CoreSession>,
    jobs: Jobs,
    state: Entity<AppState>,
    controller: Entity<ActionsController>,
    repo_id: String,
    query_id: String,
    result: Arc<GraphResult>,
}

impl Harness {
    fn new(fixture: Fixture, install_env: bool, cx: &mut TestAppContext) -> Self {
        let session = CoreSession::open_in(fixture.root.join("data")).unwrap();
        if install_env {
            session.service().set_user_env(fixture.user_env());
        }
        let repo_id = open_registered(session.service(), &fixture.repo).unwrap();
        let query_id = format!("graph_{}", NEXT.fetch_add(1, Ordering::SeqCst) + 1);
        // Load through the real core graph request so the query identity and
        // stash bindings are the same ones actions resolve against.
        let services = session.service();
        let result = services.load_graph(LoadGraphRequest::Load {
            request_id: "t10-graph".into(),
            repo_id: repo_id.clone(),
            selection: GraphSelection::All,
            options: action_options(),
            count: 100,
        }).unwrap();
        let native_refs = services.retained_native_refs(&repo_id, &result.query_id).unwrap();
        let view = repo_graph_from_result(
            &result,
            &native_refs,
            &fixture.repo.display().to_string(),
            false,
        )
        .unwrap();
        let jobs = Jobs::default();
        let state = cx.new(|cx| {
            AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx)
        });
        state.update(cx, |state, cx| {
            state.open_session_repo(fixture.repo.clone(), repo_id.clone(), Some(result.query_id.clone()), cx);
            let revision = state.graph_revision();
            assert!(state.publish_session_graph(
                revision,
                LoadedGraph {
                    view,
                    result: Arc::new(result.clone()),
                    native_refs,
                },
                cx,
            ));
        });
        let environment = ActionEnvironment {
            user_env: fixture.user_env(),
            data_root: fixture.root.clone(),
        };
        let engine = Arc::new(ActionEngine::new(environment, cx.executor().clone()));
        let controller = cx.new(|cx| {
            ActionsController::new_with_engine(state.clone(), engine, cx)
        });
        Self {
            fixture,
            session,
            jobs,
            state,
            controller,
            repo_id,
            query_id: result.query_id.clone(),
            result: Arc::new(result),
        }
    }

    fn target(&self, target: RowTarget, raw_ref: Option<Vec<u8>>, cx: &TestAppContext) -> ContextTarget {
        let (repo_epoch, graph_revision) = self
            .state
            .read_with(cx, |state, _| (state.repo_epoch(), state.graph_revision()));
        ContextTarget {
            repo_epoch,
            graph_revision,
            target,
            raw_ref,
            position: point(px(10.0), px(10.0)),
        }
    }

    fn commit_target(&self, oid: &str, cx: &TestAppContext) -> ContextTarget {
        self.target(RowTarget::Commit { oid: oid.to_owned() }, None, cx)
    }

    fn ref_target(&self, raw: &[u8], oid: &str, cx: &TestAppContext) -> ContextTarget {
        self.target(
            RowTarget::Commit { oid: oid.to_owned() },
            Some(raw.to_vec()),
            cx,
        )
    }

    fn stash_target(&self, stash_id: &str, cx: &TestAppContext) -> ContextTarget {
        self.target(RowTarget::Stash { stash_id: stash_id.to_owned() }, None, cx)
    }

    fn uncommitted_target(&self, cx: &TestAppContext) -> ContextTarget {
        self.target(RowTarget::Uncommitted, None, cx)
    }

    /// The continuation must settle between opening a menu and choosing an
    /// entry; the preparation runs on a Jobs worker like production.
    fn open_menu(&self, target: ContextTarget, cx: &mut TestAppContext) {
        self.controller.update(cx, |controller, cx| {
            controller.open_menu_for_test(target, cx)
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.jobs.is_finished() {
            assert!(Instant::now() < deadline, "menu preparation did not finish");
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(2));
        }
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }

    fn menu_labels(&self, cx: &TestAppContext) -> Vec<&'static str> {
        self.controller.read_with(cx, |controller, _| controller.menu_labels())
    }

    fn choose_menu(&self, index: usize, cx: &mut TestAppContext) {
        self.controller.update(cx, |controller, cx| {
            controller.choose_menu_for_test(index, cx)
        });
    }

    fn settle(&self, cx: &mut TestAppContext) -> Phase {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            let phase = self.controller.read_with(cx, |controller, _| controller.phase());
            if phase != Phase::Running && phase != Phase::Cancelling {
                return phase;
            }
            assert!(Instant::now() < deadline, "action did not settle; phase {phase:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn settle_tag_details(&self, cx: &mut TestAppContext) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            if self.jobs.is_finished() {
                cx.executor().advance_clock(Duration::from_millis(20));
                cx.run_until_parked();
                let phase = self.controller.read_with(cx, |controller, _| controller.phase());
                assert!(
                    phase != Phase::Error,
                    "tag details failed: {:?}",
                    self.controller
                        .read_with(cx, |controller, _| controller.error().map(str::to_owned))
                );
                return;
            }
            assert!(Instant::now() < deadline, "tag details did not settle");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn submit(&self, cx: &mut TestAppContext) {
        self.controller.update(cx, |controller, cx| {
            controller.dialog_accepts_trust(cx);
            controller.submit_dialog_for_test(cx);
        });
    }

    fn error_text(&self, cx: &TestAppContext) -> Option<String> {
        self.controller.read_with(cx, |controller, _| controller.error().map(str::to_owned))
    }

    fn status(&self, cx: &TestAppContext) -> Option<ActionStatus> {
        self.controller.read_with(cx, |controller, _| {
            controller.result().map(|result| result.status)
        })
    }

    fn stash_id(&self, selector: &str) -> String {
        self.result
            .commits
            .iter()
            .find_map(|commit| {
                commit
                    .stash
                    .as_ref()
                    .filter(|entry| entry.selector == selector)
                    .map(|entry| entry.stash_id.clone())
            })
            .unwrap_or_else(|| panic!("missing stash {selector}"))
    }

    fn stash_count(&self) -> usize {
        self.fixture
            .git(&["stash", "list", "--format=%H"])
            .lines()
            .filter(|line| !line.is_empty())
            .count()
    }

    fn reload_graph(&mut self, cx: &mut TestAppContext) {
        let services = self.session.service();
        let result = services
            .load_graph(LoadGraphRequest::Load {
                request_id: format!("t10-{}", NEXT.fetch_add(1, Ordering::SeqCst)),
                repo_id: self.repo_id.clone(),
                selection: GraphSelection::All,
                options: action_options(),
                count: 100,
            })
            .unwrap();
        let native_refs = services
            .retained_native_refs(&self.repo_id, &result.query_id)
            .unwrap();
        let view = repo_graph_from_result(
            &result,
            &native_refs,
            &self.fixture.repo.display().to_string(),
            false,
        )
        .unwrap();
        self.state.update(cx, |state, cx| {
            state.open_session_repo(
                self.fixture.repo.clone(),
                self.repo_id.clone(),
                Some(result.query_id.clone()),
                cx,
            );
            let revision = state.graph_revision();
            assert!(state.publish_session_graph(
                revision,
                LoadedGraph {
                    view,
                    result: Arc::new(result.clone()),
                    native_refs,
                },
                cx,
            ));
        });
        self.query_id = result.query_id.clone();
        self.result = Arc::new(result);
    }

    fn details_file(&self, oid: &str, path: &str) -> (String, String) {
        let details = self
            .session
            .service()
            .get_change_details(ChangeDetailsRequest {
                request_id: "t10-details".into(),
                repo_id: self.repo_id.clone(),
                query_id: self.query_id.clone(),
                target: ChangeTarget::Commit { oid: oid.to_owned() },
            })
            .unwrap();
        let file = details
            .files
            .iter()
            .find(|file| {
                file.to
                    .as_ref()
                    .or(file.from.as_ref())
                    .is_some_and(|side| side.display_path == path)
            })
            .unwrap_or_else(|| panic!("missing change file {path}"));
        (details.details_id, file.file_id.clone())
    }
}

fn settle_until(cx: &mut TestAppContext, mut done: impl FnMut() -> bool, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        if done() {
            return;
        }
        assert!(Instant::now() < deadline, "{what} did not settle");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[gpui::test]
fn commit_menu_copy_and_drop_use_exact_text(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    let first = fixture.commit_file("b.txt", b"one\n", "first subject");
    fixture.commit_file("c.txt", b"two\n", "second subject");
    let second = fixture.oid("HEAD");
    let harness = Harness::new(fixture, true, cx);
    let target = harness.commit_target(&second, cx);
    harness.open_menu(target, cx);
    let labels = harness.menu_labels(cx);
    assert_eq!(labels.len(), 12);
    assert_eq!(labels[8], actions::copy::MENU_DROP_COMMIT);

    harness.choose_menu(9, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(second.clone())
    );
    harness.open_menu(harness.commit_target(&second, cx), cx);
    harness.choose_menu(10, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(second[..7].to_string())
    );
    harness.open_menu(harness.commit_target(&second, cx), cx);
    harness.choose_menu(11, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("second subject".to_string())
    );

    // A commit drop rewrites history. The first commit is HEAD~1; drop it.
    harness.open_menu(harness.commit_target(&first, cx), cx);
    harness.choose_menu(8, cx);
    assert!(harness.controller.read_with(cx, |controller, _| controller.dialog_open_for_test()));
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert!(!harness.fixture.repo.join("b.txt").exists(), "the dropped commit's change is gone");
    let count = harness.fixture.git(&["rev-list", "--count", "HEAD"]);
    assert_eq!(count, "2", "the dropped commit must be rewritten out of history");
}

#[gpui::test]
fn drop_commit_refuses_a_head_change_after_confirmation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    let first = fixture.commit_file("b.txt", b"one\n", "first");
    fixture.commit_file("c.txt", b"two\n", "second");
    let harness = Harness::new(fixture, true, cx);
    harness.open_menu(harness.commit_target(&first, cx), cx);
    harness.choose_menu(8, cx);
    // An external writer moves HEAD while the confirmation is open.
    harness.fixture.commit_file("b.txt", b"outside\n", "outside");
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Error, "error: {:?}", harness.error_text(cx));
    assert_eq!(
        harness.fixture.git(&["rev-list", "--count", "HEAD"]),
        "4",
        "a moved HEAD must stop the drop before Git rewrites history"
    );
}

#[gpui::test]
fn stash_apply_pop_drop_branch_and_copy(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    fixture.write("a.txt", b"stashed\n");
    fixture.stash(&["stash", "push", "-m", "first stash"]);
    let mut harness = Harness::new(fixture, true, cx);
    let stash = harness.stash_id("refs/stash@{0}");

    // Apply keeps the stash and restores the worktree.
    harness.open_menu(harness.stash_target(&stash, cx), cx);
    let labels = harness.menu_labels(cx);
    assert_eq!(
        labels,
        vec![
            actions::copy::MENU_STASH_APPLY,
            actions::copy::MENU_STASH_POP,
            actions::copy::MENU_STASH_BRANCH,
            actions::copy::MENU_STASH_DROP,
            actions::copy::MENU_COPY_STASH_NAME,
            actions::copy::MENU_COPY_STASH_HASH,
        ]
    );
    harness.choose_menu(4, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("refs/stash@{0}".to_string())
    );
    harness.open_menu(harness.stash_target(&stash, cx), cx);
    harness.choose_menu(5, cx);
    let copied_hash = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
    assert_eq!(copied_hash, harness.fixture.oid("refs/stash@{0}"));

    harness.open_menu(harness.stash_target(&stash, cx), cx);
    harness.choose_menu(0, cx);
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.fixture.read("a.txt"), b"stashed\n");
    assert_eq!(harness.stash_count(), 1, "apply keeps the stash");

    // Pop applies and removes the stash.
    harness.fixture.git(&["reset", "--hard", "HEAD"]);
    harness.reload_graph(cx);
    let stash = harness.stash_id("refs/stash@{0}");
    harness.open_menu(harness.stash_target(&stash, cx), cx);
    harness.choose_menu(1, cx);
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.fixture.read("a.txt"), b"stashed\n");
    assert_eq!(harness.stash_count(), 0, "pop drops the stash");
}

#[gpui::test]
fn stash_drop_and_branch_succeed_on_real_git(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    fixture.write("a.txt", b"first\n");
    fixture.stash(&["stash", "push", "-m", "first"]);
    fixture.write("a.txt", b"second\n");
    fixture.stash(&["stash", "push", "-m", "second"]);
    let mut harness = Harness::new(fixture, true, cx);
    let older = harness.stash_id("refs/stash@{1}");
    harness.open_menu(harness.stash_target(&older, cx), cx);
    harness.choose_menu(3, cx);
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.stash_count(), 1);

    harness.reload_graph(cx);
    let remaining = harness.stash_id("refs/stash@{0}");
    harness.open_menu(harness.stash_target(&remaining, cx), cx);
    harness.choose_menu(2, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.set_dialog_field_for_test(
            actions::testing::DialogField::Name,
            "from-stash",
            cx,
        );
    });
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(
        harness.fixture.git(&["symbolic-ref", "HEAD"]),
        "refs/heads/from-stash"
    );
    assert_eq!(harness.fixture.read("a.txt"), b"second\n");
    assert_eq!(harness.stash_count(), 0);
}

#[gpui::test]
fn stash_push_and_reset_uncommitted_and_clean(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    fixture.write("a.txt", b"tracked change\n");
    fixture.write("loose.txt", b"untracked\n");
    let mut harness = Harness::new(fixture, true, cx);
    let target = harness.uncommitted_target(cx);
    harness.open_menu(target, cx);
    assert_eq!(
        harness.menu_labels(cx),
        vec![
            actions::copy::MENU_STASH_CHANGES,
            actions::copy::MENU_RESET_UNCOMMITTED,
            actions::copy::MENU_CLEAN_UNTRACKED,
        ]
    );

    // Stash with untracked files.
    harness.choose_menu(0, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.set_dialog_untracked_for_test(true, cx);
        controller.set_dialog_field_for_test(
            actions::testing::DialogField::Message,
            "workspace",
            cx,
        );
    });
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.stash_count(), 1);
    assert_eq!(harness.fixture.status(), "");
    assert!(!harness.fixture.repo.join("loose.txt").exists());

    // Recreate changes for the mixed path, then reload so the page contains
    // the synthetic uncommitted row.
    harness.fixture.write("a.txt", b"staged\n");
    harness.fixture.git(&["add", "a.txt"]);
    harness.reload_graph(cx);
    harness.open_menu(harness.uncommitted_target(cx), cx);
    harness.choose_menu(1, cx);
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.fixture.git(&["show", ":a.txt"]), "base", "mixed clears the index");
    assert_eq!(harness.fixture.status(), "M a.txt", "the worktree edit is retained");
    assert_eq!(harness.fixture.read("a.txt"), b"staged\n");

    harness.fixture.write("a.txt", b"hard\n");
    harness.reload_graph(cx);
    harness.open_menu(harness.uncommitted_target(cx), cx);
    harness.choose_menu(1, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.set_dialog_uncommitted_hard_for_test(true, cx);
    });
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(harness.fixture.status(), "");
    assert_eq!(harness.fixture.read("a.txt"), b"base\n");

    // Clean untracked with and without directories.
    harness.fixture.write("loose.txt", b"x\n");
    harness.fixture.write("dir/nested.txt", b"y\n");
    harness.reload_graph(cx);
    harness.open_menu(harness.uncommitted_target(cx), cx);
    harness.choose_menu(2, cx);
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert!(!harness.fixture.repo.join("loose.txt").exists());
    assert!(harness.fixture.repo.join("dir/nested.txt").exists());

    harness.fixture.write("dir2/nested.txt", b"z\n");
    harness.reload_graph(cx);
    harness.open_menu(harness.uncommitted_target(cx), cx);
    harness.choose_menu(2, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.set_dialog_directories_for_test(true, cx);
    });
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert!(!harness.fixture.repo.join("dir").exists());
}

#[gpui::test]
fn reset_file_restores_only_the_worktree_and_keeps_staged_entries(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"base\n", "base");
    let target = fixture.commit_file("a.txt", b"committed\n", "change");
    // Stage one edit and add a different worktree edit on top.
    fixture.write("a.txt", b"staged\n");
    fixture.git(&["add", "a.txt"]);
    fixture.write("a.txt", b"worktree\n");
    let harness = Harness::new(fixture, true, cx);
    let (details_id, file_id) = harness.details_file(&target, "a.txt");
    let commit_target = harness.commit_target(&target, cx);
    let prepared = harness
        .controller
        .read_with(cx, |controller, cx| {
            controller.prepared_for_test(commit_target, cx)
        })
        .expect("prepare commit authority");
    let opened = harness.controller.update(cx, |controller, cx| {
        controller.open_bound_reset_dialog_for_test(prepared, details_id, file_id, cx)
    });
    assert!(opened, "reset file confirmation must open");
    harness.submit(cx);
    assert_eq!(harness.settle(cx), Phase::Result, "error: {:?}", harness.error_text(cx));
    assert_eq!(harness.status(cx), Some(ActionStatus::Succeeded));
    assert_eq!(
        harness.fixture.read("a.txt"),
        b"committed\n",
        "the worktree is restored to the commit"
    );
    assert_eq!(
        harness.fixture.git(&["show", ":a.txt"]),
        "staged",
        "the staged index entry must survive a worktree-only restore"
    );
    assert_eq!(harness.fixture.status(), "MM a.txt");
}

#[gpui::test]
fn tag_details_cover_annotated_lightweight_and_unavailable_signature(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "base");
    fixture.git(&["tag", "-a", "annotated", "-m", "annotated message"]);
    fixture.git(&["tag", "lightweight"]);
    let mut harness = Harness::new(fixture, true, cx);
    let annotated_target = harness.ref_target(b"refs/tags/annotated", &head, cx);
    harness.open_menu(annotated_target, cx);
    assert_eq!(
        harness.menu_labels(cx),
        vec![
            actions::copy::MENU_VIEW_TAG_DETAILS,
            actions::copy::MENU_COPY_TAG_NAME,
            actions::copy::MENU_DELETE_TAG,
        ]
    );
    harness.choose_menu(0, cx);
    harness.settle_tag_details(cx);
    // The rendered details are the core projection; read the same call core
    // serves the panel to assert the exact annotated fields.
    let tag_ref_id = |harness: &Harness, name: &str| {
        harness
            .result
            .refs
            .iter()
            .find(|reference| {
                reference.r#type == treering_core::types::RefType::Tag && reference.name == name
            })
            .unwrap()
            .ref_id
            .clone()
    };
    let annotated = harness
        .session
        .service()
        .get_tag_details(treering_core::types::TagDetailsRequest {
            request_id: "t10-tag".into(),
            repo_id: harness.repo_id.clone(),
            query_id: harness.query_id.clone(),
            ref_id: tag_ref_id(&harness, "annotated"),
        })
        .unwrap();
    assert_eq!(annotated.name, "annotated");
    assert_eq!(annotated.commit_oid, head);
    assert_eq!(annotated.tagger, "Fixture");
    assert_eq!(annotated.message, "annotated message");
    assert!(!annotated.signed, "an unsigned annotated tag has no signature");
    harness.controller.update(cx, |controller, cx| {
        controller.dismiss_tag_details_for_test(cx)
    });

    let lightweight_target = harness.ref_target(b"refs/tags/lightweight", &head, cx);
    harness.open_menu(lightweight_target, cx);
    harness.choose_menu(0, cx);
    harness.settle_tag_details(cx);
    let lightweight = harness
        .session
        .service()
        .get_tag_details(treering_core::types::TagDetailsRequest {
            request_id: "t10-tag-light".into(),
            repo_id: harness.repo_id.clone(),
            query_id: harness.query_id.clone(),
            ref_id: tag_ref_id(&harness, "lightweight"),
        })
        .unwrap();
    assert_eq!(lightweight.name, "lightweight");
    assert_eq!(lightweight.commit_oid, head);
    assert_eq!(lightweight.tag_oid, head, "a lightweight tag stores the commit object");
    assert!(lightweight.message.is_empty());
    harness.controller.update(cx, |controller, cx| {
        controller.dismiss_tag_details_for_test(cx)
    });

    // Copy tag name is exact.
    let tag_target = harness.ref_target(b"refs/tags/annotated", &head, cx);
    harness.open_menu(tag_target, cx);
    harness.choose_menu(1, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("annotated".to_string())
    );
    let _ = &mut harness;

    // A signed-looking tag with no installed user environment reports why the
    // signature could not be checked instead of hiding the details.
    let fixture = Fixture::new();
    let base = fixture.commit_file("b.txt", b"one\n", "base");
    // Build a valid annotated tag, then re-sign its object with an unverifiable
    // signature block. This is the signature-unavailable case, not a corrupt tag.
    fixture.git(&["tag", "-a", "fake", "-m", "fake message"]);
    let object = fixture.oid("refs/tags/fake");
    let mut signed = fixture
        .git_command()
        .args(["cat-file", "tag", &object])
        .output()
        .unwrap();
    assert!(signed.status.success());
    signed
        .stdout
        .extend_from_slice(b"\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n");
    let path = fixture.root.join("signed-tag");
    std::fs::write(&path, &signed.stdout).unwrap();
    let signed_object = fixture.git(&[
        "hash-object",
        "-t",
        "tag",
        "-w",
        &path.to_string_lossy(),
    ]);
    fixture.git(&["update-ref", "refs/tags/fake", &signed_object]);
    let harness = Harness::new(fixture, false, cx);
    let fake_target = harness.ref_target(b"refs/tags/fake", &base, cx);
    harness.open_menu(fake_target, cx);
    harness.choose_menu(0, cx);
    harness.settle_tag_details(cx);
    let signed = harness
        .session
        .service()
        .get_tag_details(treering_core::types::TagDetailsRequest {
            request_id: "t10-tag-fake".into(),
            repo_id: harness.repo_id.clone(),
            query_id: harness.query_id.clone(),
            ref_id: harness
                .result
                .refs
                .iter()
                .find(|reference| reference.name == "fake")
                .unwrap()
                .ref_id
                .clone(),
        })
        .unwrap();
    assert!(signed.signed, "the signature block is detected");
    assert!(signed.signature.is_none());
    assert!(
        signed
            .warnings
            .iter()
            .any(|warning| warning.code == "signatureUnavailable"
                && !warning.message.is_empty()),
        "the reason signature verification is unavailable must be reported"
    );
}

#[gpui::test]
fn branch_filter_selects_and_removes_the_exact_ref(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.git(&["branch", "feature"]);
    let mut harness = Harness::new(fixture, true, cx);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness.open_menu(target, cx);
    let labels = harness.menu_labels(cx);
    assert_eq!(labels[6], actions::copy::MENU_SELECT_IN_FILTER);
    // Copy branch name is exact and comes from the retained ref identity.
    harness.choose_menu(5, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some("feature".to_string())
    );
    harness.open_menu(harness.ref_target(b"refs/heads/feature", &head, cx), cx);
    let expected_ref_id = harness
        .result
        .refs
        .iter()
        .find(|reference| {
            reference.r#type == treering_core::types::RefType::Head && reference.name == "feature"
        })
        .unwrap()
        .ref_id
        .clone();
    harness.choose_menu(6, cx);
    let selection = harness.state.read_with(cx, |state, _| {
        state.graph_request().selection.clone()
    });
    match selection {
        GraphSelectionRequest::Branches { ref_ids, names, globs } => {
            assert_eq!(ref_ids, vec![expected_ref_id.clone()]);
            assert!(names.is_empty() && globs.is_empty());
        }
        other => panic!("unexpected selection {other:?}"),
    }

    // Republish the filtered graph so the same ref menu can offer removal.
    let services = harness.session.service();
    let result = services
        .load_graph(LoadGraphRequest::Load {
            request_id: "t10-filtered".into(),
            repo_id: harness.repo_id.clone(),
            selection: GraphSelection::Branches {
                ref_ids: vec![expected_ref_id.clone()],
                names: Vec::new(),
                globs: Vec::new(),
            },
            options: action_options(),
            count: 100,
        })
        .unwrap();
    let native_refs = services
        .retained_native_refs(&harness.repo_id, &result.query_id)
        .unwrap();
    let view = repo_graph_from_result(
        &result,
        &native_refs,
        &harness.fixture.repo.display().to_string(),
        false,
    )
    .unwrap();
    harness.state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(result.clone()),
                native_refs,
            },
            cx,
        ));
    });
    harness.query_id = result.query_id.clone();
    harness.result = Arc::new(result);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness.open_menu(target, cx);
    let labels = harness.menu_labels(cx);
    assert_eq!(labels[6], actions::copy::MENU_REMOVE_FROM_FILTER);
    harness.choose_menu(6, cx);
    let selection = harness.state.read_with(cx, |state, _| {
        state.graph_request().selection.clone()
    });
    assert_eq!(selection, GraphSelectionRequest::All);
}

#[gpui::test]
fn zero_state_has_no_stash_or_uncommitted_menu(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(fixture, true, cx);
    // No stash exists: a synthetic stash target is rejected before a menu.
    harness.open_menu(harness.stash_target("stash_999", cx), cx);
    assert!(harness.menu_labels(cx).is_empty());
    assert!(harness
        .controller
        .read_with(cx, |controller, _| controller.error().is_some()));
    // Clean worktree: no uncommitted row target can be prepared.
    harness.open_menu(harness.uncommitted_target(cx), cx);
    assert!(harness.menu_labels(cx).is_empty());
}

#[gpui::test]
fn copy_subject_preserves_backslashes_and_other_escape_like_bytes(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let subject = r"literal \n is not a newline; C:\path\to\file \\ doubled";
    fixture.commit_file("a.txt", b"one\n", subject);
    let head = fixture.oid("HEAD");
    let harness = Harness::new(fixture, true, cx);
    harness.open_menu(harness.commit_target(&head, cx), cx);
    let copy_index = harness
        .menu_labels(cx)
        .iter()
        .position(|label| *label == actions::copy::MENU_COPY_SUBJECT)
        .expect("copy-subject entry");
    harness.choose_menu(copy_index, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(subject.to_string()),
        "clipboard must contain the exact UTF-8 subject, not the escaped display form"
    );
}

#[gpui::test]
fn copy_subject_is_exact_utf8_when_git_configures_legacy_output(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.git(&["config", "i18n.commitEncoding", "ISO-8859-1"]);
    fixture.git(&["config", "i18n.logOutputEncoding", "ISO-8859-1"]);
    fixture.write("a.txt", b"one\n");
    fixture.write("commit-message", b"caf\xe9 \\n\n");
    fixture.git(&["add", "a.txt"]);
    fixture.git(&["commit", "-q", "-F", "commit-message"]);
    std::fs::remove_file(fixture.repo.join("commit-message")).unwrap();
    let native = fixture.git_command().args(["log", "-1", "--format=%s"]).output().unwrap();
    assert!(native.status.success());
    assert_eq!(native.stdout, b"caf\xe9 \\n\n");

    let head = fixture.oid("HEAD");
    let harness = Harness::new(fixture, true, cx);
    harness.open_menu(harness.commit_target(&head, cx), cx);
    let copy_index = harness.menu_labels(cx).iter()
        .position(|label| *label == actions::copy::MENU_COPY_SUBJECT).unwrap();
    harness.choose_menu(copy_index, cx);
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(r"café \n"));
}

#[gpui::test]
fn read_only_disables_writes_but_keeps_copy(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(fixture, true, cx);
    // The session-unavailable state is the same ReadOnly storage mode a second
    // instance produces, while keeping the already-open read session usable.
    harness.state.update(cx, |state, cx| {
        state.mark_session_unavailable("fixture read-only", cx)
    });
    assert_eq!(
        harness.state.read_with(cx, |state, _| state.storage_mode()),
        treering::app_state::StorageMode::ReadOnly
    );
    let target = harness.commit_target(&head, cx);
    harness.open_menu(target, cx);
    let labels = harness.menu_labels(cx);
    assert_eq!(labels.len(), 12);
    let disabled: Vec<Option<String>> = harness.controller.read_with(cx, |controller, _| {
        (0..labels.len()).map(|index| controller.menu_disabled_reason(index)).collect()
    });
    for index in 0..9 {
        assert_eq!(
            disabled[index].as_deref(),
            Some(actions::copy::READ_ONLY),
            "write entry {index} must be disabled in read-only mode"
        );
    }
    for index in 9..12 {
        assert!(disabled[index].is_none(), "copy entry {index} must stay enabled");
    }
    // The copy path actually dispatches through the production menu handler.
    harness.choose_menu(9, cx);
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(head.clone())
    );
    // A write remains refused by final admission, without touching the repo.
    let target = harness.commit_target(&head, cx);
    let failed = harness.controller.update(cx, |controller, cx| {
        controller.start_for_test(target, LocalAction::CheckoutCommit { oid: head.clone() }, cx)
    });
    assert!(failed.is_err());
    assert_eq!(harness.fixture.git(&["symbolic-ref", "HEAD"]), "refs/heads/main");
}

struct MountedController(Entity<ActionsController>);
impl gpui::Render for MountedController {
    fn render(&mut self, _: &mut gpui::Window, _: &mut gpui::Context<Self>) -> impl gpui::IntoElement {
        self.0.clone()
    }
}

fn mounted_click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        gpui::Modifiers::none(),
    );
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

#[gpui::test]
fn mounted_stale_copy_dispatches_through_the_production_menu(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(fixture, true, cx);
    harness.open_menu(harness.commit_target(&head, cx), cx);
    let controller = harness.controller.clone();
    let (_view, cx) = cx.add_window_view(|_, _| MountedController(controller.clone()));
    cx.run_until_parked();
    assert!(cx.debug_bounds("treering-action-menu").is_some());
    harness.state.update(cx, |state, cx| {
        state.set_repo_switch_pending(true, cx);
        state.deliver_notice_for_test(
            Notice::RepoChanged { repo_id: harness.repo_id.clone(), revision: 1 },
            cx,
        );
    });
    assert!(harness.state.read_with(cx, |state, _| state.graph_stale()));
    mounted_click(cx, "treering-action-item-9");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(head.clone()),
        "copy must still dispatch while the graph is stale"
    );
}

#[gpui::test]
fn mounted_read_only_copy_dispatches_through_the_production_menu(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(fixture, true, cx);
    harness.open_menu(harness.commit_target(&head, cx), cx);
    let controller = harness.controller.clone();
    let (_view, cx) = cx.add_window_view(|_, _| MountedController(controller.clone()));
    cx.run_until_parked();
    harness.state.update(cx, |state, cx| {
        state.mark_session_unavailable("fixture read-only", cx)
    });
    mounted_click(cx, "treering-action-item-9");
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()),
        Some(head.clone()),
        "copy must still dispatch in read-only mode"
    );
}

#[gpui::test]
fn mounted_read_entries_survive_an_unverifiable_write_fingerprint(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.git(&["tag", "retained"]);
    std::fs::File::create(fixture.repo.join("large-untracked")).unwrap().set_len(33 * 1024 * 1024).unwrap();
    let harness = Harness::new(fixture, true, cx);
    let controller = harness.controller.clone();
    let (_view, visual) = cx.add_window_view(|_, _| MountedController(controller.clone()));
    let pump = |visual: &mut gpui::VisualTestContext| {
        visual.cx.executor().advance_clock(Duration::from_millis(20));
        visual.update(|window, _| window.refresh());
        visual.run_until_parked();
    };
    let open_tag = |visual: &mut gpui::VisualTestContext| {
        harness.state.update(visual, |state, cx| {
            assert!(state.emit_context_target(state.graph_revision(), &head, Some(b"refs/tags/retained".to_vec()), point(px(10.), px(10.)), cx));
        });
        // gpui's test-support `debug_bounds` map is append-only, so a selector
        // from the previously closed menu stays visible after a repaint. Wait
        // on the controller's live menu state, then paint once so the click
        // hitboxes belong to this menu and not the earlier frame.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            pump(visual);
            if controller.read_with(visual, |c, _| c.menu_labels().len()) == 3 { break; }
            assert!(Instant::now() < deadline, "tag menu did not open");
            std::thread::sleep(Duration::from_millis(2));
        }
        pump(visual);
        assert!(visual.debug_bounds("treering-action-menu").is_some());
    };
    open_tag(visual);
    controller.read_with(visual, |controller, _| {
        assert_eq!(controller.menu_labels(), vec![actions::copy::MENU_VIEW_TAG_DETAILS, actions::copy::MENU_COPY_TAG_NAME, actions::copy::MENU_DELETE_TAG]);
        assert!(controller.menu_disabled_reason(0).is_none());
        assert!(controller.menu_disabled_reason(1).is_none());
        assert!(controller.menu_disabled_reason(2).is_some());
    });
    mounted_click(visual, "treering-action-item-2");
    assert!(!controller.read_with(visual, |controller, _| controller.dialog_open()), "a refused write must not present confirmation");
    mounted_click(visual, "treering-action-item-1");
    assert_eq!(visual.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("retained"));
    open_tag(visual);
    mounted_click(visual, "treering-action-item-0");
    let deadline = Instant::now() + Duration::from_secs(30);
    while visual.debug_bounds("treering-tag-details").is_none() {
        pump(visual);
        assert!(Instant::now() < deadline, "missing selector treering-tag-details");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(harness.fixture.oid("refs/tags/retained"), head);
}

#[gpui::test]
fn graph_stale_disables_writes_but_not_copy(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(fixture, true, cx);
    let target = harness.commit_target(&head, cx);
    harness.open_menu(target, cx);
    assert_eq!(harness.menu_labels(cx).len(), 12);
    // Deliver a repository-changed notice exactly like a worker would.
    harness.session.dispatch_notice(Notice::RepoChanged { repo_id: harness.repo_id.clone(), revision: 1 });
    let state = harness.state.clone();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !state.read_with(cx, |state, _| state.graph_stale()) {
        assert!(Instant::now() < deadline, "graph_stale did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    // Re-prepare against the still-retained page; only writes are disabled.
    harness.open_menu(harness.commit_target(&head, cx), cx);
    let controller = &harness.controller;
    let disabled: Vec<Option<String>> = controller.read_with(cx, |controller, _| {
        (0..12).map(|index| controller.menu_disabled_reason(index)).collect()
    });
    for index in 0..9 {
        assert_eq!(
            disabled[index].as_deref(),
            Some(actions::copy::GRAPH_STALE),
            "write entry {index} must be disabled"
        );
    }
    for index in 9..12 {
        assert!(disabled[index].is_none(), "copy entry {index} must stay enabled");
    }
    // Directly starting a write is refused with the same reason.
    let stale_target = harness.commit_target(&head, cx);
    let failed = harness.controller.update(cx, |controller, cx| {
        controller.start_for_test(
            stale_target,
            LocalAction::CheckoutCommit { oid: head.clone() },
            cx,
        )
    });
    assert!(failed.is_err());
    assert_eq!(
        harness.fixture.git(&["symbolic-ref", "HEAD"]),
        "refs/heads/main"
    );
}
