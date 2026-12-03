//! Headless coverage for the T8 details enhancements.
//!
//! These tests use a real core session and a real Git fixture. They drive the
//! mounted production detail panel through the same AppState methods a user
//! action would use. Run with DISPLAY and WAYLAND_DISPLAY unset.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{point, px, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext};
use treering::app_state::{AppEvent, AppState, RowTarget};
use treering::data::{repo_graph_from_result, LoadedGraph};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering::view::WindowView;
use treering_core::types::{Action, GraphSelection, LoadGraphRequest, Preferences};

static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const CHILD: &str = "TREERING_DETAILS_MORE_CHILD";
const TEST: &str = "mounted_details_compare_message_reset_and_preferences";

struct TestRepo {
    root: PathBuf,
}

impl TestRepo {
    fn new(root: PathBuf) -> Self {
        std::fs::create_dir_all(&root).expect("create fixture repository");
        let repo = Self { root };
        repo.git(&["init", "-q", "-b", "main"], None);
        repo
    }

    fn git(&self, args: &[&str], date: Option<i64>) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(&self.root)
            .args(args)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", format!("{date} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{date} +0000"));
        }
        let output = command.output().expect("run fixture git");
        assert!(
            output.status.success(),
            "fixture git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        let path = self.root.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, bytes).unwrap();
    }

    fn commit(&self, message: &str, date: i64) {
        self.git(&["add", "-A"], None);
        self.git(&["commit", "-q", "-m", message], Some(date));
    }

    fn status(&self) -> String {
        self.git(&["status", "--porcelain"], None)
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct FixtureHome(PathBuf);

impl Drop for FixtureHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct JoinWorkers(Jobs);

impl Drop for JoinWorkers {
    fn drop(&mut self) {
        self.0.join_after_exit();
    }
}

fn open_registered(
    session: &CoreSession,
    root: &Path,
) -> Result<String, treering_core::types::AppError> {
    let service = session.service();
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => panic!("fixture picker cancelled"),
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
        request_id: "details-more-scan".into(),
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

fn selector(value: impl Into<String>) -> &'static str {
    Box::leak(value.into().into_boxed_str())
}

fn short(oid: &str) -> &str {
    oid.get(..7).unwrap_or(oid)
}

fn expect(cx: &mut VisualTestContext, selector: &'static str) {
    assert!(
        cx.debug_bounds(selector).is_some(),
        "missing debug selector {selector}"
    );
}

fn absent(cx: &mut VisualTestContext, selector: &'static str) {
    assert!(
        cx.debug_bounds(selector).is_none(),
        "stale debug selector still present: {selector}"
    );
}

fn wait_for(
    cx: &mut VisualTestContext,
    label: &str,
    mut ready: impl FnMut(&mut VisualTestContext) -> bool,
) {
    for _ in 0..2_000 {
        if ready(cx) {
            return;
        }
        cx.cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(2));
    }
    panic!("details UI did not reach the expected state: {label}");
}

fn wait_selector(cx: &mut VisualTestContext, selector: &'static str) {
    wait_for(cx, selector, |cx| cx.debug_bounds(selector).is_some());
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn right_click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_mouse_down(
        point(bounds.origin.x + px(6.0), bounds.origin.y + px(8.0)),
        MouseButton::Right,
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn view_token(state: &Entity<AppState>, cx: &mut VisualTestContext) -> String {
    state.read_with(cx, |state, _| {
        format!(
            "{}-{}-{}",
            state.repo_epoch(),
            state.selection_epoch(),
            state.graph_revision()
        )
    })
}

fn compare_token(
    state: &Entity<AppState>,
    cx: &mut VisualTestContext,
    from: &str,
    to: &str,
) -> String {
    format!(
        "{}-compare-{}-{}",
        view_token(state, cx),
        short(from),
        short(to)
    )
}

fn title_selector(title: &str) -> &'static str {
    selector(format!("detail-title-{title}"))
}

fn file_selector(token: &str, status: &str, path: &str) -> &'static str {
    selector(format!("detail-file-{token}-{status}-{path}"))
}

fn menu_selector(token: &str) -> &'static str {
    selector(format!("detail-file-menu-{token}"))
}

#[test]
fn mounted_details_compare_message_reset_and_preferences() {
    if let Some(home) = std::env::var_os(CHILD) {
        let home = PathBuf::from(home);
        let home_for_run = home.clone();
        gpui::run_test(
            1,
            &[],
            0,
            &mut |dispatcher, _| {
                let workers = JoinWorkers(Jobs::default());
                let mut cx = TestAppContext::build(dispatcher, Some(TEST));
                exercise_mounted_details(&mut cx, &home_for_run, workers.0.clone());
                cx.executor().forbid_parking();
                cx.quit();
                cx.run_until_parked();
            },
            None,
        );
        return;
    }

    let home = std::env::temp_dir().join(format!(
        "treering-details-more-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(&home).expect("create isolated details fixture");
    // The fixture directory must be canonical: the app canonicalizes every read
    // and write path, and a non-canonical temp path can make the project store
    // think the repository is outside its canonical workspace.
    let home = std::fs::canonicalize(&home).expect("home must canonicalize");
    let repo = home.join("repo");
    let data = home.join("data");
    let home = FixtureHome(home);
    std::fs::create_dir_all(&repo).expect("create repository fixture");
    std::fs::create_dir_all(&data).expect("create data fixture");
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(CHILD, &home.0)
        .env("HOME", &home.0)
        .env_remove("XDG_CONFIG_HOME")
        .env("TMPDIR", &home.0)
        .output()
        .expect("launch isolated mounted details test");
    assert!(
        child.status.success(),
        "details child failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr),
    );
}

fn exercise_mounted_details(cx: &mut TestAppContext, home: &Path, jobs: Jobs) {
    let repo = TestRepo::new(home.join("repo"));
    repo.write("a.txt", b"one\n");
    repo.commit("base", 1_700_000_000);
    repo.write("a.txt", b"two\n");
    repo.write("b.txt", b"bee\n");
    repo.commit("middle\n\njavascript:alert(1)", 1_700_000_060);
    repo.write("a.txt", b"one\n");
    repo.write("c.txt", b"see\n");
    repo.commit("feature\n\nhttps://example.com/second", 1_700_000_120);

    let commits = repo.git(&["rev-list", "--max-count=3", "HEAD"], None);
    let mut commits = commits.lines().map(str::to_string);
    let feature = commits.next().unwrap();
    let middle = commits.next().unwrap();
    let base = commits.next().unwrap();

    let data = home.join("data");
    let session = CoreSession::open_in(data.clone()).expect("session");
    assert!(
        !data.join("preferences-v1.json").exists(),
        "a fresh details fixture must not start with saved preferences"
    );
    let repo_id = open_registered(&session, &repo.root).expect("open fixture repo");
    let mut options = Preferences::default().graph_options();
    options.show_stashes = false;
    options.show_uncommitted = false;
    options.show_untracked = false;
    let page = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "details-more".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: options.clone(),
                count: 10,
            },
            Default::default(),
        )
        .expect("initial page");
    let refs = session
        .retained_native_refs(&repo_id, &page.query_id)
        .expect("captured refs");
    let view = repo_graph_from_result(&page, &refs, &repo.root.display().to_string(), false)
        .expect("graph projection");

    let (window, mut cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    state.update(cx, |state, cx| {
        state.open_session_repo(
            repo.root.clone(),
            repo_id.clone(),
            Some(page.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(page),
                native_refs: refs,
            },
            cx
        ));
    });

    let initial = view_token(&state, &mut cx);
    wait_selector(
        &mut cx,
        selector(format!("detail-commit-{initial}-{feature}")),
    );

    // --- live compare: title, file list, swap, clear -----------------------
    assert!(state.update(cx, |state, cx| {
        state.set_compare(
            RowTarget::Commit { oid: base.clone() },
            RowTarget::Commit {
                oid: feature.clone(),
            },
            cx,
        )
    }));
    let compare = compare_token(&state, &mut cx, &base, &feature);
    let title = format!("Comparing {} → {}", short(&base), short(&feature));
    wait_selector(&mut cx, title_selector(&title));
    wait_selector(&mut cx, file_selector(&compare, "A", "b.txt"));
    wait_selector(&mut cx, file_selector(&compare, "A", "c.txt"));
    absent(&mut cx, file_selector(&compare, "M", "a.txt"));
    expect(&mut cx, "detail-compare-swap");
    expect(&mut cx, "detail-compare-clear");

    click(&mut cx, "detail-compare-swap");
    let swapped_title = format!("Comparing {} → {}", short(&feature), short(&base));
    wait_selector(&mut cx, title_selector(&swapped_title));
    let swapped = compare_token(&state, &mut cx, &feature, &base);
    wait_selector(&mut cx, file_selector(&swapped, "D", "b.txt"));

    click(&mut cx, "detail-compare-clear");
    wait_selector(&mut cx, title_selector("Commit details"));
    assert!(state.read_with(cx, |state, _| state.compare().is_none()));

    // --- rapid comparison switch must not show the superseded file list ----
    assert!(state.update(cx, |state, cx| {
        state.set_compare(
            RowTarget::Commit { oid: base.clone() },
            RowTarget::Commit {
                oid: middle.clone(),
            },
            cx,
        )
    }));
    assert!(state.update(cx, |state, cx| {
        state.set_compare(
            RowTarget::Commit { oid: base.clone() },
            RowTarget::Commit {
                oid: feature.clone(),
            },
            cx,
        )
    }));
    let final_compare = compare_token(&state, &mut cx, &base, &feature);
    let final_title = format!("Comparing {} → {}", short(&base), short(&feature));
    wait_selector(&mut cx, title_selector(&final_title));
    wait_selector(&mut cx, file_selector(&final_compare, "A", "c.txt"));
    absent(&mut cx, file_selector(&final_compare, "M", "a.txt"));
    absent(
        &mut cx,
        file_selector(&final_compare, "A", "old-middle-only.txt"),
    );

    state.update(cx, |state, cx| state.clear_compare(cx));
    wait_selector(&mut cx, title_selector("Commit details"));

    // --- commit body uses the safe T4 renderer and allows http links --------
    // The middle commit's body is a non-http URL: T4 must leave it literal,
    // so the details body has zero clickable links.
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 1, cx));
    });
    let middle_token = view_token(&state, &mut cx);
    wait_selector(
        &mut cx,
        selector(format!("detail-commit-{middle_token}-{middle}")),
    );
    expect(
        &mut cx,
        selector(format!("detail-body-links-{middle_token}-0")),
    );
    absent(&mut cx, "detail-body-links-1");

    // The feature commit's body is a real http link: T4 exposes exactly one
    // clickable span.
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 0, cx));
    });
    let body_token = view_token(&state, &mut cx);
    wait_selector(
        &mut cx,
        selector(format!("detail-commit-{body_token}-{feature}")),
    );
    expect(
        &mut cx,
        selector(format!("detail-body-links-{body_token}-1")),
    );
    expect(&mut cx, "detail-body");

    // --- file view and compact-folder preference round-trip -----------------
    wait_selector(
        &mut cx,
        selector(format!("detail-file-view-{body_token}-tree")),
    );
    expect(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-on")),
    );
    click(&mut cx, "detail-view-toggle");
    wait_selector(
        &mut cx,
        selector(format!("detail-file-view-{body_token}-list")),
    );
    let saved = session
        .reload_preferences()
        .expect("reload details preferences");
    assert_eq!(
        saved.preferences.details.file_view,
        treering_core::types::FileView::List,
        "the file view toggle must persist through the session"
    );
    click(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-on")),
    );
    wait_selector(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-off")),
    );
    let saved = session
        .reload_preferences()
        .expect("reload compact preference");
    assert!(
        !saved.preferences.details.compact_folders,
        "the compact-folder toggle must persist through the session"
    );

    // --- right-click reset emits the scoped action request ------------------
    let reset_commit = state.read_with(cx, |state, _| state.selected_oid().map(str::to_string));
    let reset_commit = reset_commit.expect("a commit stays selected after clearing compare");
    let token = view_token(&state, &mut cx);
    let file = file_selector(&token, "A", "c.txt");
    right_click(&mut cx, file);
    expect(&mut cx, menu_selector(&token));
    expect(&mut cx, "detail-file-menu-item");
    let (tx, rx) = mpsc::channel();
    let subscription = state.update(cx, |_, cx| {
        cx.subscribe_self(move |_, event: &AppEvent, _| {
            if let AppEvent::ActionRequested(intent) = event {
                let _ = tx.send(intent.clone());
            }
        })
    });
    click(&mut cx, "detail-file-menu-item");
    let intent = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("reset file must emit one action request");
    match intent.action {
        Action::ResetFileToRevision {
            details_id,
            file_id,
        } => {
            assert!(!details_id.is_empty());
            assert!(!file_id.is_empty());
        }
        other => panic!("unexpected action request: {other:?}"),
    }
    assert_eq!(intent.target, RowTarget::Commit { oid: reset_commit });
    assert!(
        intent.needs_dialog,
        "the actions owner must confirm the write"
    );
    drop(subscription);
    assert_eq!(
        repo.status(),
        "",
        "a reset request must not write the worktree"
    );

    // --- a comparison never offers a file reset ----------------------------
    assert!(state.update(cx, |state, cx| {
        state.set_compare(
            RowTarget::Commit { oid: base.clone() },
            RowTarget::Commit {
                oid: feature.clone(),
            },
            cx,
        )
    }));
    let compare = compare_token(&state, &mut cx, &base, &feature);
    wait_selector(&mut cx, file_selector(&compare, "A", "c.txt"));
    right_click(&mut cx, file_selector(&compare, "A", "c.txt"));
    absent(&mut cx, menu_selector(&compare));

    session.shutdown();
}

/// Core-level coverage for the stash and working-tree targets the details
/// model consumes. The panel selection for these rows is owned by T7, so this
/// test drives the same retained-query reads without claiming a mounted row.
#[test]
fn stash_and_uncommitted_details_honor_the_untracked_part() {
    use treering_core::types::{ChangeDetailsRequest, ChangeFileStatus, ChangeTarget};

    let temp = std::env::temp_dir().join(format!(
        "treering-details-more-targets-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&temp);
    std::fs::create_dir_all(&temp).unwrap();
    let temp = std::fs::canonicalize(&temp).unwrap();
    let repo = TestRepo::new(temp.join("repo"));
    let data = temp.join("data");
    std::fs::create_dir_all(&data).unwrap();
    repo.write("tracked.txt", b"base\n");
    repo.commit("base", 1_700_000_000);
    repo.write("tracked.txt", b"stashed\n");
    repo.write("stash-untracked.txt", b"stash untracked\n");
    repo.git(&["stash", "push", "-u", "-q", "-m", "fixture stash"], None);
    repo.write("tracked.txt", b"working\n");
    repo.write("work-untracked.txt", b"work untracked\n");

    let session = CoreSession::open_in(data).expect("session");
    let repo_id = open_registered(&session, &repo.root).expect("open fixture repo");

    let mut options = Preferences::default().graph_options();
    options.show_stashes = true;
    options.show_uncommitted = true;
    options.show_untracked = true;
    let page = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "details-targets".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: options.clone(),
                count: 50,
            },
            Default::default(),
        )
        .expect("targets page");
    let stash = page
        .commits
        .iter()
        .find(|commit| commit.stash.is_some())
        .and_then(|commit| commit.stash.clone())
        .expect("the graph must publish the stash row");
    assert!(
        page.uncommitted.is_some(),
        "the graph must publish the working-tree row"
    );

    let stash_details = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "stash-details".into(),
                repo_id: repo_id.clone(),
                query_id: page.query_id.clone(),
                target: ChangeTarget::Stash {
                    stash_id: stash.stash_id.clone(),
                },
            },
            Default::default(),
        )
        .expect("stash details");
    let stash_paths = stash_details
        .files
        .iter()
        .map(|file| {
            (
                file.status,
                file.to
                    .as_ref()
                    .map(|side| side.display_path.clone())
                    .unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>();
    assert!(stash_paths
        .iter()
        .any(|(status, path)| { *status == ChangeFileStatus::U && path == "stash-untracked.txt" }));

    let uncommitted_details = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "worktree-details".into(),
                repo_id: repo_id.clone(),
                query_id: page.query_id.clone(),
                target: ChangeTarget::Uncommitted,
            },
            Default::default(),
        )
        .expect("uncommitted details");
    assert!(uncommitted_details.files.iter().any(|file| {
        file.status == ChangeFileStatus::U
            && file
                .to
                .as_ref()
                .is_some_and(|side| side.display_path == "work-untracked.txt")
    }));

    options.show_untracked = false;
    let page = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "details-targets-no-untracked".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options,
                count: 50,
            },
            Default::default(),
        )
        .expect("targets page without untracked");
    let uncommitted_details = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "worktree-details-no-untracked".into(),
                repo_id: repo_id.clone(),
                query_id: page.query_id.clone(),
                target: ChangeTarget::Uncommitted,
            },
            Default::default(),
        )
        .expect("uncommitted details without untracked");
    assert!(uncommitted_details.files.iter().all(|file| {
        file.status != ChangeFileStatus::U
            && file
                .to
                .as_ref()
                .is_none_or(|side| side.display_path != "work-untracked.txt")
    }));

    // A commit-to-working-tree comparison is a core-supported target. T8's
    // panel maps it from AppState.compare; AppState itself still rejects an
    // uncommitted compare endpoint, so this is the load-level contract only.
    let head = repo.git(&["rev-parse", "HEAD"], None);
    let page = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "details-targets-compare-worktree".into(),
                repo_id: repo_id.clone(),
                selection: GraphSelection::All,
                options: Preferences::default().graph_options(),
                count: 50,
            },
            Default::default(),
        )
        .expect("targets page for compare");
    let compare_to_worktree = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "compare-worktree-details".into(),
                repo_id: repo_id.clone(),
                query_id: page.query_id.clone(),
                target: ChangeTarget::Compare {
                    from: treering_core::types::CompareEnd::Commit { oid: head },
                    to: treering_core::types::CompareEnd::Uncommitted,
                },
            },
            Default::default(),
        )
        .expect("commit-to-worktree compare details");
    assert!(compare_to_worktree.files.iter().any(|file| {
        file.to
            .as_ref()
            .is_some_and(|side| side.display_path == "work-untracked.txt")
    }));

    session.shutdown();
    let _ = std::fs::remove_dir_all(&temp);
}
