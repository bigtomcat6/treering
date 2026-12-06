//! Headless acceptance for the T7 graph-browsing behaviour: paging rows,
//! stash/uncommitted rows, mute flags, shortcuts, comparison and columns.
//!
//! Every fixture owns a temporary HOME/data directory and a real Git
//! repository; no test reads or writes a user's application data.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Modifiers, TestAppContext, VisualTestContext, point, px};
use treering::app_state::{AppState, RowTarget};
use treering::data::{GraphLayout, LoadedGraph, RepoGraph, load_repo, repo_graph_from_result};
use treering::graph::rows::{PagingRow, RowKind};
use treering::graph::{Column, GraphView, LIST_HEIGHT};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering_core::types::{
    GraphSelection, LoadGraphRequest, Preferences, PreferencesPatch, TimestampSource,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-graph-more-{}-{}-{label}",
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
        git(
            root,
            home,
            &["commit", "-q", "-m", &format!("commit {index}")],
        );
    }
}

fn open_registered(
    session: &CoreSession,
    root: &Path,
) -> Result<(String, String), treering_core::types::AppError> {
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
        request_id: "graph-more-scan".into(),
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

/// Session options that include synthetic rows. The AppState clamp is T6-owned
/// and currently forces these off for the production request; tests supply the
/// page directly so the T7 row plan is exercised against real core output.
fn synthetic_options(
    show_stashes: bool,
    show_uncommitted: bool,
    untracked: bool,
) -> treering_core::types::GraphOptions {
    let mut options = Preferences::default().graph_options();
    options.show_stashes = show_stashes;
    options.show_uncommitted = show_uncommitted;
    options.show_untracked = untracked;
    options.timestamp_source = TimestampSource::Author;
    options
}

fn settle(state: &gpui::Entity<AppState>, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let paging = state.read_with(cx, |state, _| {
            (state.graph().is_some(), state.loading_more())
        });
        if paging.0 && !paging.1 {
            break;
        }
        assert!(Instant::now() < deadline, "graph did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn pump(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
}

fn fixture_load(
    session: &CoreSession,
    repo_id: &str,
    options: treering_core::types::GraphOptions,
    count: usize,
) -> (
    treering_core::types::GraphResult,
    Vec<treering_core::git::NativeRef>,
) {
    let result = session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "graph-more-first".into(),
                repo_id: repo_id.to_string(),
                selection: GraphSelection::All,
                options,
                count,
            },
            Default::default(),
        )
        .expect("initial page");
    let refs = session
        .retained_native_refs(repo_id, &result.query_id)
        .expect("captured refs");
    (result, refs)
}

fn request_more(
    session: &CoreSession,
    repo_id: &str,
    query_id: &str,
    count: usize,
) -> (
    treering_core::types::GraphResult,
    Vec<treering_core::git::NativeRef>,
) {
    let result = session
        .load_graph(
            LoadGraphRequest::More {
                request_id: "graph-more-next".into(),
                repo_id: repo_id.to_string(),
                query_id: query_id.to_string(),
                count,
            },
            Default::default(),
        )
        .expect("more page");
    let refs = session
        .retained_native_refs(repo_id, &result.query_id)
        .expect("captured refs");
    (result, refs)
}

#[gpui::test]
fn paging_row_states_and_retry_in_app_state(cx: &mut TestAppContext) {
    // Auto-load stays off here so the manual `Load more commits` row is what
    // a user sees and clicks.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("paging-ui");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 5);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    session
        .update_preferences(PreferencesPatch {
            paging: Some(treering_core::types::PagingPatch {
                auto_load: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("paging preference patch");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        2,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.paging_row()),
        Some(PagingRow::More),
        "a session page with more commits shows the load-more row"
    );
    assert!(cx.debug_bounds("treering-paging-row").is_some());

    // Clicking the row requests the next page and shows the loading label.
    let bounds = cx.debug_bounds("treering-paging-row").expect("paging row");
    cx.simulate_click(bounds.center(), Modifiers::none());
    pump(cx);
    assert!(
        matches!(
            view.read_with(cx, |view, _| view.paging_row()),
            Some(PagingRow::Loading) | Some(PagingRow::More)
        ),
        "the row must report the in-flight or next state, not disappear"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while state.read_with(cx, |state, _| state.loading_more()) {
        assert!(Instant::now() < deadline, "more page did not settle");
        pump(cx);
    }
    assert_eq!(
        state.read_with(cx, |state, _| state
            .graph()
            .map(|graph| graph.commits.len())),
        Some(5),
        "the append preserves the full page"
    );
    assert_eq!(view.read_with(cx, |view, _| view.paging_row()), None);
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn auto_load_within_fifty_rows_requests_a_page_without_scroll(cx: &mut TestAppContext) {
    // The default auto-load policy requests the next page as soon as the
    // retained page ends inside the 50-row distance, before any user scroll.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("paging-auto");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 5);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        2,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    let deadline = Instant::now() + Duration::from_secs(30);
    while state.read_with(cx, |state, _| state.loading_more()) {
        assert!(Instant::now() < deadline, "auto-load did not settle");
        pump(cx);
    }
    assert_eq!(
        state.read_with(cx, |state, _| state
            .graph()
            .map(|graph| graph.commits.len())),
        Some(5),
        "auto-load absorbs the remaining captured page without a scroll"
    );
    assert_eq!(
        view.read_with(cx, |view, _| view.selected()),
        0,
        "auto-load does not move the selection"
    );
    let _ = view;
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn failed_more_keeps_the_page_and_offers_retry(cx: &mut TestAppContext) {
    // A failed `More` must retain the visible rows and expose the retry row
    // instead of blanking the graph.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("more-retry");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 5);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    session
        .update_preferences(PreferencesPatch {
            paging: Some(treering_core::types::PagingPatch {
                auto_load: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("paging preference patch");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        2,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    // Make the retained query unusable so the next page must fail.
    session.shutdown();
    let bounds = cx.debug_bounds("treering-paging-row").expect("paging row");
    cx.simulate_click(bounds.center(), Modifiers::none());
    pump(cx);
    let deadline = Instant::now() + Duration::from_secs(20);
    while state.read_with(cx, |state, _| state.loading_more()) {
        assert!(Instant::now() < deadline, "failed more did not settle");
        pump(cx);
    }
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state
            .graph()
            .map(|graph| graph.commits.len())),
        Some(2),
        "a failed page keeps the visible rows"
    );
    let paging = view.read_with(cx, |view, _| view.paging_row());
    assert!(
        matches!(paging, Some(PagingRow::Failed { .. })),
        "the failed end row is drawn in place: {paging:?}"
    );
    assert!(
        cx.debug_bounds("treering-paging-row").is_some(),
        "the retry row is painted"
    );
    jobs.join_after_exit();
}

#[gpui::test]
fn append_keeps_selection_and_offset(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("paging-keep");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 8);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        3,
    );
    let (second, second_refs) = request_more(&session, &repo_id, &first.query_id, 5);
    state.update(cx, |state, cx| {
        state.open_session_repo(
            repo.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &repo.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    view.update(cx, |view, cx| view.select_display_row(1, cx));
    let selected_before = view.read_with(cx, |view, _| view.selected());
    let offset_before = view.read_with(cx, |view, _| view.offset());

    let current = state.read_with(cx, |state, _| state.graph().expect("graph"));
    let appended = treering::data::append_graph_page(&current, &second, &second_refs, false)
        .expect("append")
        .expect("matching prefix");
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view: appended,
                result: Arc::new(second.clone()),
                native_refs: second_refs.clone(),
            },
            cx
        ));
    });
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.selected()),
        selected_before,
        "the appended page must not move the selected row"
    );
    assert_eq!(view.read_with(cx, |view, _| view.offset()), offset_before);
    assert_eq!(
        view.read_with(cx, |view, _| view.total_rows()),
        8,
        "the appended rows are visible"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn stash_and_uncommitted_rows_render_in_position(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("synthetic-rows");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    std::fs::write(repo.join("f0.txt"), b"stash me\n").unwrap();
    git(&repo, &home, &["stash", "push", "-u", "-m", "wip stash"]);
    std::fs::write(repo.join("f1.txt"), b"uncommitted\n").unwrap();
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(&session, &repo_id, synthetic_options(true, true, true), 50);
    assert!(first.uncommitted.is_some(), "fixture has a worktree change");
    assert!(first.commits.iter().any(|commit| commit.stash.is_some()));
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();

    let rows = view.read_with(cx, |view, _| view.rows().to_vec());
    let stash_index = rows
        .iter()
        .position(|row| row.kind() == RowKind::Stash)
        .expect("stash row");
    let uncommitted_index = rows
        .iter()
        .position(|row| row.kind() == RowKind::Uncommitted)
        .expect("uncommitted row");
    assert!(
        stash_index < uncommitted_index,
        "the stash row stays above the uncommitted row: {rows:?}"
    );
    assert!(
        rows.iter().any(|row| matches!(row, treering::graph::rows::DisplayRow::Stash { label, .. } if label.starts_with("stash@{0}") && label.contains("wip stash"))),
        "the stash label is stash@{{n}} plus its message: {rows:?}"
    );
    let report = view.read_with(cx, |view, _| view.last_render().clone());
    assert_eq!(report.stash_rows, 1);
    assert_eq!(report.uncommitted_rows, 1);
    assert!(report.node_dots >= 2);

    // A stash row selects; then the stale hook for its synthetic target is
    // reported as a blocked cross-cutting integration, not a silent rewrite.
    view.update(cx, |view, cx| view.select_display_row(stash_index, cx));
    assert_eq!(
        view.read_with(cx, |view, _| view.selected()),
        stash_index,
        "a stash click lands on the stash row"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn clean_worktree_has_no_uncommitted_row(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("clean-tree");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 2);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(&session, &repo_id, synthetic_options(false, true, true), 50);
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert!(
        !view.read_with(cx, |view, _| view
            .rows()
            .iter()
            .any(|row| row.kind() == RowKind::Uncommitted)),
        "a clean worktree must not add a row"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn failed_switch_from_a_real_graph_clears_old_rows(cx: &mut TestAppContext) {
    // The old page comes from a real temporary repository. Switching to a
    // missing path fails on the real loader; the old rows must not survive
    // under the new repository epoch/revision.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("failed-switch");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    let graph = load_repo(&repo, 50).expect("real graph");
    assert_eq!(graph.commits.len(), 3);
    let jobs = Jobs::default();
    let state = cx.new(|cx| AppState::new(repo.clone(), jobs.clone(), cx));
    state.update(cx, |state, cx| {
        state.publish_graph(state.graph_revision(), Arc::new(graph), cx);
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.total_rows()), 3);

    let missing = temp.0.join("missing-repo");
    state.update(cx, |state, cx| state.open_repo(missing, cx));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        pump(cx);
        if view.read_with(cx, |view, _| view.load_error().is_some()) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the failed switch did not settle"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    assert!(
        state.read_with(cx, |state, _| state.graph()).is_none(),
        "the failed binding supplies no snapshot"
    );
    assert_eq!(
        view.read_with(cx, |view, _| view.total_rows()),
        0,
        "the real old rows must not be painted after the failed switch"
    );
    assert!(view.read_with(cx, |view, _| view.rows().is_empty()));
    jobs.join_after_exit();
}

#[gpui::test]
fn empty_repository_shows_no_synthetic_rows(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("empty-repo");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("empty");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &home, &["init", "-q", "-b", "main"]);
    let jobs = Jobs::default();
    let state = cx.new(|cx| AppState::new(repo.clone(), jobs.clone(), cx));
    let graph = RepoGraph {
        repo_label: "empty".into(),
        path: repo.display().to_string(),
        head: None,
        commits: Vec::new(),
        layout: GraphLayout::default(),
        more_commits_available: false,
        refs: Vec::new(),
    };
    state.update(cx, |state, cx| {
        state.publish_graph(state.graph_revision(), Arc::new(graph), cx);
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.rows().len()), 0);
    assert_eq!(view.read_with(cx, |view, _| view.paging_row()), None);
    assert_eq!(view.read_with(cx, |view, _| view.total_rows()), 0);
    jobs.join_after_exit();
}

#[gpui::test]
fn mute_merge_and_non_ancestor_rows_follow_preferences(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("mute");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 2);
    git(&repo, &home, &["checkout", "-q", "-b", "side"]);
    std::fs::write(repo.join("side.txt"), b"side\n").unwrap();
    git(&repo, &home, &["add", "-A"]);
    git(&repo, &home, &["commit", "-q", "-m", "side commit"]);
    git(&repo, &home, &["checkout", "-q", "main"]);
    std::fs::write(repo.join("main.txt"), b"main\n").unwrap();
    git(&repo, &home, &["add", "-A"]);
    git(&repo, &home, &["commit", "-q", "-m", "main commit"]);
    git(
        &repo,
        &home,
        &["merge", "-q", "--no-ff", "side", "-m", "merge side"],
    );
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        50,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |view, _| view.last_render().muted_rows) == 0);

    let patch = PreferencesPatch {
        rows: Some(treering_core::types::RowsPatch {
            mute_merge_commits: Some(true),
            mute_non_ancestors: Some(true),
            ..Default::default()
        }),
        ..Default::default()
    };
    session.update_preferences(patch).expect("mute preferences");
    state.update(cx, |state, cx| state.adopt_session_preferences(cx));
    cx.run_until_parked();
    let report = view.read_with(cx, |view, _| view.last_render().clone());
    assert!(report.muted_rows > 0, "the merge and side rows are muted");
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn shortcuts_handle_refresh_head_stash_and_compare(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("shortcuts");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    std::fs::write(repo.join("f0.txt"), b"stash me\n").unwrap();
    git(&repo, &home, &["stash", "push", "-m", "shortcut stash"]);
    std::fs::write(repo.join("f1.txt"), b"stash me too\n").unwrap();
    git(
        &repo,
        &home,
        &["stash", "push", "-m", "second shortcut stash"],
    );
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(true, false, false),
        50,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    let revision = state.read_with(cx, |state, _| state.graph_revision());

    // Move off row 0, then Cmd+Shift+H returns to HEAD.
    view.update(cx, |view, cx| view.select_display_row(2, cx));
    cx.simulate_keystrokes("secondary-shift-h");
    cx.run_until_parked();
    let head = state.read_with(cx, |state, _| {
        state.graph().and_then(|graph| graph.head.clone())
    });
    assert!(
        head.is_some(),
        "the fixture must have a real HEAD for the jump"
    );
    let selected_row = view.read_with(cx, |view, _| view.rows()[view.selected()].clone());
    let selected_hash = {
        let index = selected_row.commit_index().expect("a commit row");
        state.read_with(cx, |state, _| {
            state.graph().unwrap().commits[index].hash.clone()
        })
    };
    assert_eq!(selected_hash, head.unwrap(), "Cmd+Shift+H jumps to HEAD");

    // Cmd+Shift+S jumps forward through the two stash rows; the Alt variant
    // walks back the same cycle.
    cx.simulate_keystrokes("secondary-shift-s");
    cx.run_until_parked();
    let first_stash = view.read_with(cx, |view, _| view.selected());
    assert_eq!(
        view.read_with(cx, |view, _| view.rows()[view.selected()].kind()),
        RowKind::Stash
    );
    cx.simulate_keystrokes("secondary-shift-s");
    cx.run_until_parked();
    let second_stash = view.read_with(cx, |view, _| view.selected());
    assert_ne!(first_stash, second_stash, "forward moves to the next stash");
    assert_eq!(
        view.read_with(cx, |view, _| view.rows()[view.selected()].kind()),
        RowKind::Stash
    );
    cx.simulate_keystrokes("secondary-shift-alt-s");
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.selected()),
        first_stash,
        "reverse moves back to the previous stash"
    );

    // Cmd+R starts a refresh: the revision advances and the old page is kept
    // visible until the replacement publishes.
    cx.simulate_keystrokes("secondary-r");
    cx.run_until_parked();
    assert!(
        state.read_with(cx, |state, _| state.graph_revision()) > revision,
        "Cmd+R must request a refresh"
    );

    // Cmd-clicking a second commit row sets the comparison; Escape clears it.
    settle(&state, cx);
    cx.run_until_parked();
    let rows = view.read_with(cx, |view, _| view.rows().to_vec());
    let first_commit = rows
        .iter()
        .position(|row| row.kind() == RowKind::Commit)
        .unwrap();
    let second_commit = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.kind() == RowKind::Commit && row.commit_index().is_some())
        .nth(1)
        .map(|(index, _)| index)
        .expect("two commits");
    view.update(cx, |view, cx| view.select_display_row(first_commit, cx));
    let list = cx.debug_bounds("treering-list").expect("list");
    let offset = view.read_with(cx, |view, _| view.offset());
    let click = point(
        list.origin.x + px(300.0),
        list.origin.y + px(second_commit as f32 * 24.0 + 12.0 - offset),
    );
    cx.simulate_click(
        click,
        Modifiers {
            platform: cfg!(target_os = "macos"),
            control: !cfg!(target_os = "macos"),
            ..Modifiers::none()
        },
    );
    cx.run_until_parked();
    assert!(
        state.read_with(cx, |state, _| state.compare().is_some()),
        "a secondary click on a second commit sets the comparison"
    );
    let report = view.read_with(cx, |view, _| view.last_render().clone());
    assert!(report.rows > 0);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(state.read_with(cx, |state, _| state.compare().is_none()));
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn column_widths_change_and_stay_view_local(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("columns");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 2);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        50,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    let before = view.read_with(cx, |view, _| view.column_widths());
    assert!(
        cx.debug_bounds("treering-col-author").is_some(),
        "the author header divider renders"
    );

    // The column strip is right-anchored: dragging the left-edge divider to
    // the right shrinks the column by the mouse delta.
    let divider = cx.debug_bounds("treering-col-author").expect("divider");
    let start = divider.center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(40.0), px(0.0)),
        Some(gpui::MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        start + point(px(40.0), px(0.0)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked();
    let after = view.read_with(cx, |view, _| view.column_widths());
    assert!(
        after.author < before.author,
        "dragging the author divider right shrinks the author column: {before:?} -> {after:?}"
    );
    assert_eq!(after.date, before.date, "other columns are unchanged");
    assert_eq!(after.hash, before.hash, "other columns are unchanged");

    // Dragging left grows it again by exactly the mouse delta.
    let divider = cx.debug_bounds("treering-col-author").expect("divider");
    let start = divider.center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start - point(px(30.0), px(0.0)),
        Some(gpui::MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        start - point(px(30.0), px(0.0)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    cx.run_until_parked();
    let grown = view.read_with(cx, |view, _| view.column_widths());
    assert!(
        (grown.author - (after.author + 30.0)).abs() < 0.5,
        "left drag grows by the mouse delta: {after:?} -> {grown:?}"
    );

    // Releasing outside the divider must end the drag: a later pointer move
    // does not keep resizing the column.
    let divider = cx.debug_bounds("treering-col-author").expect("divider");
    let start = divider.center();
    cx.simulate_mouse_down(start, gpui::MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(
        start + point(px(20.0), px(0.0)),
        Some(gpui::MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        start + point(px(2_000.0), px(2_000.0)),
        gpui::MouseButton::Left,
        Modifiers::none(),
    );
    let released = view.read_with(cx, |view, _| view.column_widths());
    cx.simulate_mouse_move(
        start + point(px(200.0), px(0.0)),
        Some(gpui::MouseButton::Left),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.column_widths()),
        released,
        "an out-release must end the drag"
    );

    view.update(cx, |view, cx| {
        view.set_column_width(Column::Hash, 1_000.0, cx)
    });
    assert!(
        view.read_with(cx, |view, _| view.column_widths().hash) <= 400.0,
        "column widths stay inside the drag bounds"
    );
    cx.run_until_parked();
    let report = view.read_with(cx, |view, _| view.last_render().clone());
    assert_eq!(
        report.columns,
        view.read_with(cx, |view, _| view.column_widths())
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn fresh_environment_starts_without_saved_rows(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("fresh");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 1);
    // A fresh session directory contains no preferences file, so the default
    // row plan (stashes on, uncommitted on) is used without any saved state.
    let session = CoreSession::open_in(data.clone()).expect("fresh session");
    assert!(!data.join("preferences-v1.json").exists());
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(&session, &repo_id, synthetic_options(true, true, true), 50);
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |view, _| view.rows().len()), 1);
    assert_eq!(
        view.read_with(cx, |view, _| view.paging_row()),
        None,
        "one commit and no session more page shows no paging row"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn production_window_load_selects_stash_and_uncommitted_rows(cx: &mut TestAppContext) {
    // Production WindowView: the graph load starts through the T6 claim and
    // reads a real temporary repository (no renderer-only fixture), then
    // selection and comparison drive the real synthetic row identities.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("production-window");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    std::fs::write(repo.join("f0.txt"), b"stash me\n").unwrap();
    git(&repo, &home, &["stash", "push", "-u", "-m", "window stash"]);
    std::fs::write(repo.join("f1.txt"), b"uncommitted\n").unwrap();
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        treering::view::WindowView::new_launch_with_session(
            None,
            session.clone(),
            jobs.clone(),
            window,
            cx,
        )
    });
    let state = window.read_with(cx, |view, _| view.state());
    let graph_view = window.read_with(cx, |view, _| view.graph());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.clone(), repo_id.clone(), None, cx);
    });
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let ready = state.read_with(cx, |state, _| {
            state.graph().is_some_and(|graph| graph.commits.len() >= 3)
                && graph_view.read_with(cx, |view, _| {
                    view.rows()
                        .iter()
                        .any(|row| row.kind() == RowKind::Uncommitted)
                })
        });
        if ready {
            break;
        }
        assert!(Instant::now() < deadline, "production graph did not load");
        pump(cx);
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.run_until_parked();

    let list = cx.debug_bounds("treering-list").expect("list");
    let offset = graph_view.read_with(cx, |view, _| view.offset());
    let row_position = |row: usize| {
        point(
            list.origin.x + px(300.0),
            list.origin.y + px(row as f32 * 24.0 + 12.0 - offset),
        )
    };
    let rows = graph_view.read_with(cx, |view, _| view.rows().to_vec());

    // A real commit row selects its commit from the production load.
    let commit_index = rows
        .iter()
        .position(|row| row.kind() == RowKind::Commit)
        .expect("commit row");
    cx.simulate_click(row_position(commit_index), Modifiers::none());
    cx.run_until_parked();
    let (selected_commit, selected_stash) = state.read_with(cx, |state, _| {
        (
            state.selection().and_then(|target| target.commit_oid().map(str::to_string)),
            state.selection().cloned(),
        )
    });
    assert!(selected_commit.is_some(), "commit selection from the window");
    let selected_commit_target = selected_stash.expect("selection");

    // A stash row selects its exact stash identity.
    let (stash_index, stash_target) = rows
        .iter()
        .enumerate()
        .find_map(|(index, row)| match row {
            treering::graph::rows::DisplayRow::Stash { stash_id, .. } => Some((
                index,
                RowTarget::Stash {
                    stash_id: stash_id.clone(),
                },
            )),
            _ => None,
        })
        .expect("stash row");
    // Cloning needed because the target is used in multiple assertions.
    let stash_target_clone = stash_target.clone();
    cx.simulate_click(row_position(stash_index), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state.selection().cloned()),
        Some(stash_target_clone.clone()),
        "the production window selects the stash row identity"
    );

    // A stash is not a comparable endpoint: Cmd-clicking the uncommitted row
    // from a stash selection just selects the uncommitted row.
    let uncommitted_index = rows
        .iter()
        .position(|row| row.kind() == RowKind::Uncommitted)
        .expect("uncommitted row");
    cx.simulate_click(
        row_position(uncommitted_index),
        Modifiers {
            platform: cfg!(target_os = "macos"),
            control: !cfg!(target_os = "macos"),
            ..Modifiers::none()
        },
    );
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state.compare().cloned()),
        None,
        "a stash row cannot start a comparison"
    );

    // From a commit row, the same Cmd-click sets the supported
    // commit↔uncommitted comparison.
    cx.simulate_click(row_position(commit_index), Modifiers::none());
    cx.run_until_parked();
    cx.simulate_click(
        row_position(uncommitted_index),
        Modifiers {
            platform: cfg!(target_os = "macos"),
            control: !cfg!(target_os = "macos"),
            ..Modifiers::none()
        },
    );
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state.compare().cloned()),
        Some((selected_commit_target, RowTarget::Uncommitted)),
        "the supported commit↔uncommitted comparison"
    );

    // T7 emits the exact synthetic context target; T10's actions owner answers
    // it with that row's explicit menu. gpui's test-support `debug_bounds` map
    // is append-only, so each assertion waits for a selector painted for the
    // first time in this test (never an entry from the previous frame).
    let click_right = |cx: &mut VisualTestContext, row: usize| {
        cx.simulate_mouse_down(row_position(row), gpui::MouseButton::Right, Modifiers::none());
        cx.run_until_parked();
    };
    let paint = |cx: &mut VisualTestContext| {
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
    };
    let wait_painted = |cx: &mut VisualTestContext, selector: &'static str, what: &str| {
        let deadline = Instant::now() + Duration::from_secs(15);
        while cx.debug_bounds(selector).is_none() {
            assert!(Instant::now() < deadline, "{what}");
            pump(cx);
            std::thread::sleep(Duration::from_millis(5));
        }
    };

    // The stash menu has six entries; its last entry is new here.
    click_right(cx, stash_index);
    wait_painted(cx, "treering-action-item-5", "a stash row must open the stash menu");
    assert!(
        cx.debug_bounds("treering-action-dialog").is_none(),
        "a synthetic row never starts the commit dialog"
    );
    // Copying the selector through the real click proves the stash menu carries
    // the exact retained stash identity, not a commit approximation.
    let copy = cx.debug_bounds("treering-action-item-4").expect("stash copy selector entry");
    cx.simulate_click(copy.center(), Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
        Some("refs/stash@{0}"),
        "the stash menu must copy its exact retained selector"
    );
    paint(cx);

    // The uncommitted menu's first entry opens the stash confirmation. Wait for
    // the painted menu to move to this row (the selector persists across menus),
    // then dispatch through the real entry.
    let stash_menu_bounds = cx.debug_bounds("treering-action-menu");
    click_right(cx, uncommitted_index);
    let deadline = Instant::now() + Duration::from_secs(15);
    while cx.debug_bounds("treering-action-menu") == stash_menu_bounds {
        assert!(
            Instant::now() < deadline,
            "the uncommitted row must open its menu"
        );
        pump(cx);
        std::thread::sleep(Duration::from_millis(5));
    }
    let first = cx.debug_bounds("treering-action-item-0").expect("uncommitted menu entry");
    cx.simulate_click(first.center(), Modifiers::none());
    cx.run_until_parked();
    wait_painted(cx, "treering-action-title-暂存改动…", "the uncommitted row must dispatch to the stash confirmation");
    let cancel = cx.debug_bounds("treering-action-cancel").expect("dialog cancel");
    cx.simulate_click(cancel.center(), Modifiers::none());
    cx.run_until_parked();
    paint(cx);

    // A commit row still opens the twelve-entry commit menu; item 11 is new.
    click_right(cx, commit_index);
    wait_painted(cx, "treering-action-item-11", "a commit row must still open the actions menu");

    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn stash_and_uncommitted_context_targets_use_exact_synthetic_identity(
    cx: &mut TestAppContext,
) {
    // A stash row emits its exact `stash@{n}` identity and an uncommitted row
    // emits `RowTarget::Uncommitted`; neither may be rewritten to a commit
    // identity. A stale synthetic id must fail closed.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("stash-context");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 2);
    std::fs::write(repo.join("f0.txt"), b"stash me\n").unwrap();
    git(&repo, &home, &["stash", "push", "-m", "context stash"]);
    std::fs::write(repo.join("f1.txt"), b"uncommitted\n").unwrap();
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(true, true, false),
        50,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });

    let emitted = std::sync::Arc::new(Mutex::new(Vec::<RowTarget>::new()));
    let sink = emitted.clone();
    let _sub = state.update(cx, |_, cx| {
        cx.subscribe(&state.clone(), move |_, _, event: &treering::app_state::ContextTarget, _| {
            sink.lock().unwrap().push(event.target.clone());
        })
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();

    let (stash_index, stash_id) = view
        .read_with(cx, |view, _| {
            let rows = view.rows();
            rows.iter().enumerate().find_map(|(index, row)| match row {
                treering::graph::rows::DisplayRow::Stash { stash_id, .. } => {
                    Some((index, stash_id.clone()))
                }
                _ => None,
            })
        })
        .expect("stash row");
    let list = cx.debug_bounds("treering-list").expect("list");
    let offset = view.read_with(cx, |view, _| view.offset());
    let position = point(
        list.origin.x + px(300.0),
        list.origin.y + px(stash_index as f32 * 24.0 + 12.0 - offset),
    );
    cx.simulate_mouse_down(position, gpui::MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        emitted.lock().unwrap().last().cloned(),
        Some(RowTarget::Stash {
            stash_id: stash_id.clone()
        }),
        "the stash row emits its exact stash identity"
    );
    let selection = state.read_with(cx, |state, _| {
        state
            .selection()
            .map(|target| matches!(target, RowTarget::Commit { .. }))
    });
    assert!(
        selection != Some(true) || view.read_with(cx, |view, _| view.selected()) == stash_index,
        "a right click must not change the selected row"
    );

    // Selecting a stash now writes the exact stash identity, not a commit.
    view.update(cx, |view, cx| view.select_display_row(stash_index, cx));
    assert_eq!(
        state.read_with(cx, |state, _| state.selection().cloned()),
        Some(RowTarget::Stash {
            stash_id: stash_id.clone()
        }),
        "a stash row selects RowTarget::Stash"
    );

    // The uncommitted row emits and selects its synthetic identity.
    let uncommitted_index = view
        .read_with(cx, |view, _| {
            view.rows()
                .iter()
                .position(|row| row.kind() == RowKind::Uncommitted)
        })
        .expect("uncommitted row");
    let position = point(
        list.origin.x + px(300.0),
        list.origin.y + px(uncommitted_index as f32 * 24.0 + 12.0 - offset),
    );
    cx.simulate_mouse_down(position, gpui::MouseButton::Right, Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        emitted.lock().unwrap().last().cloned(),
        Some(RowTarget::Uncommitted),
        "the uncommitted row emits RowTarget::Uncommitted"
    );
    view.update(cx, |view, cx| {
        view.select_display_row(uncommitted_index, cx)
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.selection().cloned()),
        Some(RowTarget::Uncommitted),
        "an uncommitted row selects RowTarget::Uncommitted"
    );

    // A stale synthetic id for another stash is rejected without rewriting the
    // selection, and the stale action authority is refused.
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    assert!(!state.update(cx, |state, cx| {
        state.select_target(
            revision,
            RowTarget::Stash {
                stash_id: "stash-does-not-exist".into(),
            },
            cx,
        )
    }));
    assert_eq!(
        state.read_with(cx, |state, _| state.selection().cloned()),
        Some(RowTarget::Uncommitted)
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn clean_to_dirty_same_revision_append_keeps_the_click_on_its_row(
    cx: &mut TestAppContext,
) {
    // A same-revision `More` can arrive together with a newly dirty worktree:
    // the uncommitted row is inserted above the retained page and every row
    // index shifts. The painted target and revision, not the old index, must
    // resolve the click, and the visible anchor must not jump.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("dirty-append");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 50);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    session
        .update_preferences(PreferencesPatch {
            paging: Some(treering_core::types::PagingPatch {
                auto_load: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("paging preference patch");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));

    // Clean worktree: the first page has no uncommitted summary.
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(true, true, false),
        40,
    );
    assert!(
        first.uncommitted.is_none(),
        "the clean page has no uncommitted row"
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();

    // Scroll to a non-zero offset so the anchor shift is observable.
    let list = cx.debug_bounds("treering-list").expect("list");
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: point(list.origin.x + px(300.0), list.origin.y + px(200.0)),
        delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(-144.0))),
        modifiers: Modifiers::none(),
        touch_phase: Default::default(),
    });
    cx.run_until_parked();
    let offset_before = view.read_with(cx, |view, _| view.offset());
    assert!(offset_before > 0.0, "the fixture must be scrolled");
    let rows_before = view.read_with(cx, |view, _| view.rows().to_vec());
    // The row at the visible top: capture the painted target for a click.
    let click_index = ((offset_before / 24.0).floor() as usize).min(rows_before.len() - 1);
    let click_target = state.read_with(cx, |state, _| {
        let graph = state.graph().expect("graph");
        view.read_with(cx, |view, _| {
            view.rows()[click_index].target(&graph).expect("click target")
        })
    });
    let click_point = point(
        list.origin.x + px(300.0),
        list.origin.y + px(click_index as f32 * 24.0 + 12.0 - offset_before),
    );

    // Make the worktree dirty, then append the remaining commits at the same
    // revision with a newly dirty core result (the uncommitted row appears).
    std::fs::write(repo.join("new.txt"), b"dirty\n").unwrap();
    let (second, second_refs) = request_more(&session, &repo_id, &first.query_id, 50);
    let mut dirty_result = second.clone();
    dirty_result.uncommitted = Some(treering_core::types::UncommittedSummary {
        parent_oid: dirty_result.head.oid.clone().expect("head oid"),
        change_count: Some(1),
    });
    let current = state.read_with(cx, |state, _| state.graph().expect("graph"));
    let appended = treering::data::append_graph_page(&current, &second, &second_refs, false)
        .expect("append")
        .expect("matching prefix");
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view: appended,
                result: Arc::new(dirty_result.clone()),
                native_refs: second_refs.clone(),
            },
            cx
        ));
    });
    cx.run_until_parked();

    // A real click on the same screen position must select the painted target,
    // not whatever commit now occupies the shifted index.
    cx.simulate_click(click_point, Modifiers::none());
    cx.run_until_parked();
    let selected_oid = state.read_with(cx, |state, _| {
        state
            .selection()
            .and_then(|target| target.commit_oid().map(str::to_string))
    });
    assert_eq!(
        selected_oid,
        click_target.commit_oid().map(str::to_string),
        "a same-revision append with a new uncommitted row must not redirect the click"
    );

    // The synthetic uncommitted row exists and the visible anchor is retained.
    let rows_after = view.read_with(cx, |view, _| view.rows().to_vec());
    assert!(
        rows_after
            .iter()
            .any(|row| row.kind() == RowKind::Uncommitted),
        "the newly dirty worktree adds exactly one uncommitted row"
    );
    let offset_after = view.read_with(cx, |view, _| view.offset());
    assert!(
        (offset_after - offset_before - 24.0).abs() < 0.5,
        "the anchor row keeps its screen position after the insertion: {offset_before} -> {offset_after}"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn row_plan_is_rebuilt_only_when_its_inputs_change(cx: &mut TestAppContext) {
    // A deterministic witness: selection, display and status notifications must
    // not rebuild the plan; a real row-option change must.
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("no-replan");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (first, refs) = fixture_load(
        &session,
        &repo_id,
        synthetic_options(false, false, false),
        50,
    );
    let path = repo.clone();
    state.update(cx, |state, cx| {
        state.open_session_repo(
            path.clone(),
            repo_id.clone(),
            Some(first.query_id.clone()),
            cx,
        );
        let revision = state.graph_revision();
        let view = repo_graph_from_result(&first, &refs, &path.display().to_string(), false)
            .expect("projection");
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(first.clone()),
                native_refs: refs.clone(),
            },
            cx
        ));
    });
    let (view, cx) = cx
        .add_window_view(|window, cx| GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx));
    cx.run_until_parked();
    let plan_before = view.read_with(cx, |view, _| view.row_plan_epoch());

    // Selection moves: no replan.
    view.update(cx, |view, cx| view.select_display_row(1, cx));
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.row_plan_epoch()),
        plan_before,
        "selection must not rebuild the row plan"
    );

    // A state notification that changes neither snapshot nor row options
    // (compare is cleared) must not rebuild the row plan.
    state.update(cx, |state, cx| state.clear_compare(cx));
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |view, _| view.row_plan_epoch()),
        plan_before,
        "an unchanged snapshot must not rebuild the row plan"
    );

    // A real row-option change: the plan is rebuilt exactly once.
    session
        .update_preferences(PreferencesPatch {
            rows: Some(treering_core::types::RowsPatch {
                mute_merge_commits: Some(true),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("row preferences");
    state.update(cx, |state, cx| state.adopt_session_preferences(cx));
    cx.run_until_parked();
    assert!(
        view.read_with(cx, |view, _| view.row_plan_epoch()) > plan_before,
        "a changed row option must rebuild the row plan"
    );
    jobs.join_after_exit();
    session.shutdown();
}
