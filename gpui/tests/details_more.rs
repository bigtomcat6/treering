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
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering::view::WindowView;
use treering_core::types::{Action, GraphSelection, LoadGraphRequest, Preferences};

#[path = "../src/features/details/direction.rs"]
mod direction;

#[test]
fn mixed_pair_swap_uses_a_different_ordered_request() {
    use direction::{resolve, End};

    let commit = End::Commit("fixture-commit".into());
    let worktree = End::Uncommitted;
    let forward = resolve(&commit, &worktree, false, |_| Some(0)).unwrap();
    assert_eq!(
        resolve(&worktree, &commit, false, |_| Some(0)),
        Some(forward.clone())
    );
    let reverse = resolve(&commit, &worktree, true, |_| Some(0)).unwrap();
    assert_eq!(
        resolve(&worktree, &commit, true, |_| Some(0)),
        Some(reverse.clone())
    );
    assert_ne!(forward, reverse);
    assert_eq!(
        resolve(&commit, &worktree, false, |_| Some(0)),
        Some(forward)
    );
    assert_eq!(resolve(&worktree, &worktree, false, |_| Some(0)), None);
    assert_eq!(
        resolve(&End::Unsupported, &worktree, true, |_| Some(0)),
        None
    );
}

static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
const CHILD: &str = "TREERING_DETAILS_MORE_CHILD";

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
        self.git_with(args, date, &[])
    }

    fn git_with(&self, args: &[&str], date: Option<i64>, extra_env: &[(&str, &str)]) -> String {
        let mut command =
            Command::new(std::env::var_os("TEST_GIT").unwrap_or_else(|| "git".into()));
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
        for (key, value) in extra_env {
            command.env(key, value);
        }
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
        // `--porcelain` with GIT_OPTIONAL_LOCKS=0 still reports the real
        // worktree state without refreshing the index, so the mounted fixture
        // does not trigger its repository watcher just by asserting.
        self.git_with(
            &["status", "--porcelain"],
            None,
            &[("GIT_OPTIONAL_LOCKS", "0")],
        )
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

fn label_selector(token: &str, view: &str, label: &str) -> &'static str {
    selector(format!("detail-file-label-{token}-{view}-{label}"))
}

fn folder_selector(token: &str, key: &str, open: bool) -> &'static str {
    selector(format!(
        "detail-folder-{token}-{key}-{}",
        if open { "open" } else { "closed" }
    ))
}

fn diff_result_selector(token: &str, path: &str, state: &str) -> &'static str {
    selector(format!("detail-diff-result-{token}-{path}-{state}"))
}

fn wait_for_workers_without_pumping(jobs: &Jobs) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !jobs.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "details worker did not finish"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn menu_selector(token: &str) -> &'static str {
    selector(format!("detail-file-menu-{token}"))
}

#[test]
fn mounted_details_compare_message_reset_and_preferences() {
    with_mounted_fixture(
        "mounted_details_compare_message_reset_and_preferences",
        exercise_mounted_details,
    );
}

#[test]
fn mounted_mixed_compare_swaps_through_the_published_query() {
    with_mounted_fixture(
        "mounted_mixed_compare_swaps_through_the_published_query",
        exercise_mixed_compare,
    );
}

#[test]
fn mounted_details_keep_the_published_page_during_retained_refresh() {
    with_mounted_fixture(
        "mounted_details_keep_the_published_page_during_retained_refresh",
        exercise_retained_refresh,
    );
}

fn exercise_retained_refresh(cx: &mut TestAppContext, home: &Path, jobs: Jobs) {
    let repo = TestRepo::new(home.join("repo"));
    repo.write("a.txt", b"one\n");
    repo.commit("base", 1_700_000_000);
    repo.write("b.txt", b"two\n");
    repo.commit("second", 1_700_000_060);
    let head = repo.git(&["rev-parse", "HEAD"], None);
    let session = CoreSession::open_in(home.join("data")).unwrap();
    let repo_id = open_registered(&session, &repo.root).unwrap();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.root.clone(), repo_id, None, cx)
    });
    wait_for(cx, "initial page", |cx| state.read_with(cx, |s, _| s.core_graph().is_some()));
    let before = view_token(&state, cx);
    let file = file_selector(&before, "A", "b.txt");
    wait_selector(cx, file);
    let (old_graph, old_query) = state.read_with(cx, |s, _| (s.graph().unwrap(), s.core_graph().unwrap()));
    let (tx, rx) = mpsc::channel();
    let _subscription = state.update(cx, |_, cx| {
        cx.subscribe_self(move |_, event: &AppEvent, _| {
            if matches!(event, AppEvent::ActionRequested(_)) { let _ = tx.send(()); }
        })
    });
    right_click(cx, file);
    let menu = cx.debug_bounds("detail-file-menu-item").unwrap().center();
    // Queue a real diff result without servicing its foreground receiver.
    // Start refresh and paint synchronously before either reply can deliver.
    click(cx, file);
    expect(cx, "detail-diff-loading");
    wait_for_workers_without_pumping(&jobs);
    state.update(cx, |s, cx| s.refresh_now(cx));
    let pending = view_token(&state, cx);
    assert_ne!(pending, before);
    state.read_with(cx, |s, _| {
        assert!(s.graph_stale());
        assert!(Arc::ptr_eq(&s.graph().unwrap(), &old_graph));
        assert!(Arc::ptr_eq(&s.core_graph().unwrap(), &old_query));
    });
    cx.update(|window, cx| window.draw(cx).clear());
    expect(cx, file);
    absent(cx, file_selector(&pending, "A", "b.txt"));
    absent(cx, selector(format!("detail-loading-{pending}")));
    cx.simulate_click(menu, Modifiers::none());
    assert!(rx.try_recv().is_err(), "retired file menu requested a reset");
    absent(cx, diff_result_selector(&before, "b.txt", "text"));

    wait_for(cx, "replacement page", |cx| state.read_with(cx, |s, _| {
        !s.graph_stale() && s.core_graph().is_some_and(|g| g.query_id != old_query.query_id)
    }));
    let after = view_token(&state, cx);
    assert_ne!(after, pending);
    wait_selector(cx, selector(format!("detail-commit-{after}-{head}")));
    absent(cx, diff_result_selector(&after, "b.txt", "text"));
    click(cx, file_selector(&after, "A", "b.txt"));
    wait_selector(cx, diff_result_selector(&after, "b.txt", "text"));
    session.shutdown();
}

fn with_mounted_fixture(test: &'static str, exercise: fn(&mut TestAppContext, &Path, Jobs)) {
    if let Some(home) = std::env::var_os(CHILD) {
        let home = PathBuf::from(home);
        let home_for_run = home.clone();
        gpui::run_test(
            1,
            &[],
            0,
            &mut |dispatcher, _| {
                let workers = JoinWorkers(Jobs::default());
                let mut cx = TestAppContext::build(dispatcher, Some(test));
                exercise(&mut cx, &home_for_run, workers.0.clone());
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
        .args(["--exact", test, "--nocapture"])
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

fn exercise_mixed_compare(cx: &mut TestAppContext, home: &Path, jobs: Jobs) {
    use treering::graph::rows::RowKind;
    use treering_core::types::{
        ChangeDetailsRequest, ChangeDiffRequest, ChangeTarget, CompareEnd, ErrorCode,
    };

    let repo = TestRepo::new(home.join("repo"));
    repo.write("tracked.txt", b"base line\n");
    repo.commit("base", 1_700_000_000);
    let head = repo.git(&["rev-parse", "HEAD"], None);
    repo.write("tracked.txt", b"working line\n");
    repo.write("loose.txt", b"loose line\n");
    let session = CoreSession::open_in(home.join("data")).expect("session");
    let repo_id = open_registered(&session, &repo.root).expect("open fixture repo");
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    let graph = window.read_with(cx, |view, _| view.graph());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.root.clone(), repo_id.clone(), None, cx)
    });

    let row_index = |cx: &mut VisualTestContext, kind| {
        graph.read_with(cx, |view, _| {
            view.rows().iter().position(|row| row.kind() == kind)
        })
    };
    wait_for(cx, "published uncommitted row", |cx| {
        row_index(cx, RowKind::Uncommitted).is_some()
    });
    let commit_row = selector(format!(
        "treering-row-{}",
        row_index(cx, RowKind::Commit).unwrap()
    ));
    let worktree_row = selector(format!(
        "treering-row-{}",
        row_index(cx, RowKind::Uncommitted).unwrap()
    ));
    wait_selector(cx, commit_row);
    click(cx, commit_row);
    wait_selector(cx, worktree_row);
    let bounds = cx.debug_bounds(worktree_row).unwrap();
    cx.simulate_click(
        point(bounds.origin.x + px(300.), bounds.center().y),
        Modifiers {
            platform: cfg!(target_os = "macos"),
            control: !cfg!(target_os = "macos"),
            ..Modifiers::none()
        },
    );
    cx.run_until_parked();
    let pair = (
        RowTarget::Commit { oid: head.clone() },
        RowTarget::Uncommitted,
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.compare().cloned()),
        Some(pair.clone())
    );
    let query_id = state.read_with(cx, |state, _| state.core_graph().unwrap().query_id.clone());

    let forward = format!(
        "{}-compare-{}-Working tree",
        view_token(&state, cx),
        short(&head)
    );
    let reverse = format!(
        "{}-compare-Working tree-{}",
        view_token(&state, cx),
        short(&head)
    );
    let forward_title = title_selector(&format!("Comparing {} → Working tree", short(&head)));
    let reverse_title = title_selector(&format!("Comparing Working tree → {}", short(&head)));
    let check_patch = |cx: &mut VisualTestContext, token: &str, status, path, kind, line| {
        let file = file_selector(token, status, path);
        wait_selector(cx, file);
        click(cx, file);
        wait_selector(cx, diff_result_selector(token, path, "text"));
        wait_selector(
            cx,
            selector(format!("detail-diff-line-{token}-{kind}-{line}")),
        );
    };
    wait_selector(cx, forward_title);
    check_patch(cx, &forward, "U", "loose.txt", "add", "+loose line");
    check_patch(cx, &forward, "M", "tracked.txt", "add", "+working line");
    click(cx, "detail-compare-swap");
    wait_selector(cx, reverse_title);
    assert_eq!(
        state.read_with(cx, |state, _| state.compare().cloned()),
        Some(pair.clone())
    );
    check_patch(cx, &reverse, "M", "tracked.txt", "del", "-working line");
    check_patch(cx, &reverse, "D", "loose.txt", "del", "-loose line");
    // Capture a real binding for the currently displayed direction on the same
    // query. The UI does not expose its own opaque details/file IDs.
    let old = session
        .change_details(
            ChangeDetailsRequest {
                request_id: "before-swap-back".into(),
                repo_id: repo_id.clone(),
                query_id: query_id.clone(),
                target: ChangeTarget::Compare {
                    from: CompareEnd::Uncommitted,
                    to: CompareEnd::Commit { oid: head },
                },
            },
            Default::default(),
        )
        .unwrap();
    let old_file = old
        .files
        .iter()
        .find(|file| {
            file.from
                .as_ref()
                .is_some_and(|side| side.display_path == "loose.txt")
        })
        .unwrap();
    let previous_diff = ChangeDiffRequest {
        request_id: "previous-file".into(),
        repo_id,
        query_id: query_id.clone(),
        details_id: old.details_id.clone(),
        file_id: old_file.file_id.clone(),
    };
    assert!(session
        .change_diff(previous_diff.clone(), Default::default())
        .is_ok());

    click(cx, "detail-compare-swap");
    wait_selector(cx, forward_title);
    check_patch(cx, &forward, "M", "tracked.txt", "add", "+working line");
    wait_selector(cx, file_selector(&forward, "U", "loose.txt"));
    right_click(cx, file_selector(&forward, "U", "loose.txt"));
    absent(cx, menu_selector(&forward));
    assert_eq!(
        state.read_with(cx, |state, _| state.compare().cloned()),
        Some(pair)
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.core_graph().unwrap().query_id.clone()),
        query_id
    );
    assert_eq!(
        session
            .change_diff(previous_diff, Default::default())
            .unwrap_err()
            .code,
        ErrorCode::StaleSession
    );
    click(cx, "detail-compare-clear");
    wait_selector(cx, title_selector("Commit details"));
    session.shutdown();
}

fn exercise_mounted_details(cx: &mut TestAppContext, home: &Path, jobs: Jobs) {
    let repo = TestRepo::new(home.join("repo"));
    repo.write("a.txt", b"one\n");
    repo.commit("base", 1_700_000_000);
    repo.write("a.txt", b"two\n");
    repo.write("b.txt", b"bee\n");
    repo.write("gone.txt", b"gone\n");
    repo.commit("middle\n\njavascript:alert(1)", 1_700_000_060);
    repo.write("a.txt", b"one\n");
    repo.write("c.txt", b"see\n");
    repo.write("dir/deep/one.txt", b"nested\n");
    std::fs::remove_file(repo.root.join("gone.txt")).unwrap();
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

    let (window, mut cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.root.clone(), repo_id.clone(), None, cx);
    });
    wait_for(cx, "initial page", |cx| {
        state.read_with(cx, |s, _| s.core_graph().is_some() && s.graph().is_some() && s.has_restored_view())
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

    // A second click must alternate back to the original direction: the stored
    // pair is never rewritten, only the panel orientation flips.
    click(&mut cx, "detail-compare-swap");
    wait_selector(&mut cx, title_selector(&title));
    let unswapped = compare_token(&state, &mut cx, &base, &feature);
    wait_selector(&mut cx, file_selector(&unswapped, "A", "b.txt"));
    absent(&mut cx, file_selector(&unswapped, "D", "b.txt"));

    // A genuinely new pair resets the orientation to the graph order, even
    // when the new pair is stored newest-to-oldest.
    assert!(state.update(cx, |state, cx| {
        state.set_compare(
            RowTarget::Commit {
                oid: feature.clone(),
            },
            RowTarget::Commit {
                oid: middle.clone(),
            },
            cx,
        )
    }));
    let reset_title = format!("Comparing {} → {}", short(&middle), short(&feature));
    wait_selector(&mut cx, title_selector(&reset_title));
    let reset = compare_token(&state, &mut cx, &middle, &feature);
    wait_selector(&mut cx, file_selector(&reset, "A", "c.txt"));
    click(&mut cx, "detail-compare-swap");
    let reset_swapped_title = format!("Comparing {} → {}", short(&feature), short(&middle));
    wait_selector(&mut cx, title_selector(&reset_swapped_title));
    let reset_swapped = compare_token(&state, &mut cx, &feature, &middle);
    wait_selector(&mut cx, file_selector(&reset_swapped, "D", "c.txt"));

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
    wait_for(&mut cx, "file view saved", |cx| {
        state.read_with(cx, |state, _| {
            state.repository_view().file_view == treering_core::types::FileViewType::List
                && state.view_save_count() > 0
                && data.join("repo-states.json").exists()
        })
    });
    // The file view is repository-scoped: it changes here without rewriting
    // every other repository's global default.
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().details),
        treering_core::types::DetailsPreferences {
            file_view: treering_core::types::FileView::Tree,
            compact_folders: true,
        },
        "a session-backed file view toggle must not change the global default"
    );
    let saved = session
        .reload_preferences()
        .expect("reload details preferences");
    assert_eq!(
        saved.preferences.details.file_view,
        treering_core::types::FileView::Tree,
        "the global preference file keeps its default"
    );
    let stored_view = std::fs::read_to_string(data.join("repo-states.json"))
        .expect("saved repository view");
    assert!(
        stored_view.contains("\"fileView\":\"list\""),
        "the repository store owns the file view: {stored_view}"
    );
    click(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-on")),
    );
    wait_selector(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-off")),
    );
    wait_for(&mut cx, "compact preference saved", |cx| {
        state.read_with(cx, |state, _| !state.preferences().details.compact_folders)
    });
    let saved = session
        .reload_preferences()
        .expect("reload compact preference");
    assert!(
        !saved.preferences.details.compact_folders,
        "the compact-folder toggle must persist through the session"
    );

    // --- preference writes are ordered, sparse and adopt external changes --
    // The file view is repository-scoped (switched above) while the compact
    // toggle still writes the shared details preference. Click the view back
    // to the tree and flip compact off -> on back-to-back, so the compact
    // write is queued behind the earlier global write.
    let body_token = view_token(&state, &mut cx);
    click(&mut cx, "detail-view-toggle");
    click(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-off")),
    );
    wait_selector(
        &mut cx,
        selector(format!("detail-file-view-{body_token}-tree")),
    );
    wait_selector(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-on")),
    );
    wait_for_workers_without_pumping(&jobs);
    wait_for(&mut cx, "preference writes adopted", |cx| {
        state.read_with(cx, |state, _| {
            state.repository_view().file_view == treering_core::types::FileViewType::Tree
                && state.preferences().details.compact_folders
        })
    });
    wait_for(&mut cx, "repository file view saved", |cx| {
        state.read_with(cx, |state, _| {
            state.repository_view().file_view == treering_core::types::FileViewType::Tree
                && std::fs::read_to_string(data.join("repo-states.json"))
                    .is_ok_and(|contents| contents.contains("\"fileView\":\"tree\""))
        })
    });
    let saved = session
        .reload_preferences()
        .expect("reload ordered preferences");
    assert_eq!(
        saved.preferences.details.file_view,
        treering_core::types::FileView::Tree,
        "the repository-scoped view must not rewrite the global default"
    );
    assert!(
        saved.preferences.details.compact_folders,
        "a pending click must not lose its field"
    );
    // Wait for the file list to repaint after the confirmed preferences.
    // The compact preference itself is already verified as persisted by the
    // reload above. `debug_bounds` keeps every selector from earlier frames, so
    // it can never prove that a previously rendered `dir` row is gone. Probe
    // the live mounted layout instead: the first tree row is a folder in both
    // layouts, and the folder that closes when it is clicked identifies which
    // one is actually painted. The split `dir`/`dir/deep` closed selectors have
    // never been rendered before this click, so their appearance is not stale.
    let first_open_selector = folder_selector(&body_token, "dir", true);
    let first_bounds = cx
        .debug_bounds(first_open_selector)
        .expect("the earlier split tree must have captured the first folder row");
    cx.simulate_click(
        point(
            first_bounds.origin.x + px(6.0),
            first_bounds.origin.y + px(11.0),
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();

    let merged_closed = folder_selector(&body_token, "dir/deep", false);
    let split_closed = folder_selector(&body_token, "dir", false);
    wait_for(&mut cx, "first folder row clicked", |cx| {
        cx.debug_bounds(merged_closed).is_some() || cx.debug_bounds(split_closed).is_some()
    });

    if cx.debug_bounds(split_closed).is_some() {
        panic!("still in the split folder layout after compact was persisted");
    }
    assert!(
        cx.debug_bounds(merged_closed).is_some(),
        "clicking the first folder row must close the merged dir/deep chain"
    );

    // The external patch below belongs to the shared details preference. The
    // repository's explicit file view must survive it, while the compact
    // toggle (which has no repository override) adopts the new global value.

    // An external sparse patch from another panel reaches this mounted panel
    // through PreferencesChanged.
    state.update(cx, |state, cx| {
        state
            .update_preferences(
                treering_core::types::PreferencesPatch {
                    details: Some(treering_core::types::DetailsPatch {
                        file_view: Some(treering_core::types::FileView::List),
                        compact_folders: Some(false),
                    }),
                    ..treering_core::types::PreferencesPatch::default()
                },
                cx,
            )
            .expect("external details preference patch");
    });
    wait_selector(
        &mut cx,
        selector(format!("detail-compact-folders-{body_token}-off")),
    );
    state.read_with(cx, |state, _| {
        assert_eq!(
            state.preferences().details.file_view,
            treering_core::types::FileView::List,
            "the external patch reaches the shared preference"
        );
        assert_eq!(
            state.repository_view().file_view,
            treering_core::types::FileViewType::Tree,
            "a global default change must not replace this repository's view"
        );
        assert_eq!(
            state.effective_file_view(),
            treering_core::types::FileViewType::Tree,
            "the repository override stays the effective view"
        );
    });
    expect(
        &mut cx,
        folder_selector(&body_token, "dir/deep", false),
    );

    // --- a deletion has no destination revision and must not offer a reset --
    // This runs before any file menu has rendered for this view token:
    // `debug_bounds` retains selectors from every prior frame, so an absence
    // check for a selector that already appeared could never pass.
    let feature_row = state.read_with(cx, |state, _| state.selected_oid().map(str::to_string));
    assert_eq!(feature_row.as_deref(), Some(feature.as_str()));
    let token = view_token(&state, &mut cx);
    right_click(&mut cx, file_selector(&token, "D", "gone.txt"));
    absent(&mut cx, menu_selector(&token));
    absent(&mut cx, "detail-file-menu-item");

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
    let (details_id, file_id) = match intent.action.clone() {
        Action::ResetFileToRevision {
            details_id,
            file_id,
        } => {
            assert!(!details_id.is_empty());
            assert!(!file_id.is_empty());
            (details_id, file_id)
        }
        other => panic!("unexpected action request: {other:?}"),
    };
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
    // The emitted pair must address exactly this clicked file in the current
    // details binding; neither side may be a reconstructed display identity.
    let current_query = state
        .read_with(cx, |state, _| {
            state.repo_session().and_then(|repo| repo.query_id.clone())
        })
        .expect("the mounted panel must keep a retained query");
    let reset_diff = session
        .change_diff(
            treering_core::types::ChangeDiffRequest {
                request_id: "verify-reset-identity".into(),
                repo_id: repo_id.clone(),
                query_id: current_query,
                details_id,
                file_id,
            },
            Default::default(),
        )
        .expect("the reset intent must address the current clicked file");
    assert_eq!(
        reset_diff
            .to
            .as_ref()
            .map(|side| side.display_path.as_str()),
        Some("c.txt")
    );

    // --- a refresh never relabels the previous query under a new revision ----
    // Click a file so a diff is in flight, then invalidate the page. The panel
    // must wait instead of reading the previous query, and the late reply must
    // not appear once the replacement page is published.
    let refreshing = view_token(&state, &mut cx);
    click(&mut cx, file_selector(&refreshing, "A", "c.txt"));
    // The row click selects the file synchronously, so this path header exists
    // whether the worker reply has arrived yet or not.
    expect(
        &mut cx,
        selector(format!("detail-diff-file-{refreshing}-c.txt")),
    );
    state.update(cx, |state, cx| state.refresh_graph(cx));
    let waiting = view_token(&state, &mut cx);
    assert_ne!(
        waiting, refreshing,
        "a refresh must advance the graph revision"
    );
    wait_selector(&mut cx, "detail-waiting");
    absent(
        &mut cx,
        selector(format!("detail-commit-{waiting}-{feature}")),
    );
    wait_for_workers_without_pumping(&jobs);
    // The production graph panel starts its own retained-page read after the
    // refresh. Its delivery is still queued when the worker finishes, so the
    // panel above stays in `Waiting` until this page publishes. Wait for that
    // real replacement page rather than publishing a second, older-query page
    // by hand; a hand-published page would race the queued production result.
    let republished = view_token(&state, &mut cx);
    wait_selector(
        &mut cx,
        selector(format!("detail-commit-{republished}-{feature}")),
    );
    wait_selector(&mut cx, file_selector(&republished, "A", "c.txt"));
    absent(&mut cx, diff_result_selector(&republished, "c.txt", "text"));
    absent(
        &mut cx,
        diff_result_selector(&republished, "c.txt", "failed"),
    );
    click(&mut cx, file_selector(&republished, "A", "c.txt"));
    wait_selector(&mut cx, diff_result_selector(&republished, "c.txt", "text"));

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

    // --- a remounted window restores the repository view -------------------
    // A fresh window against the same store must restore the repository's own
    // saved file view. The global default was changed to List above, so only a
    // real repository restore can explain the tree view seen here.
    let mut app = cx.cx.clone();
    let (window_two, cx2) = app.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state_two = window_two.read_with(cx2, |view, _| view.state());
    state_two.update(cx2, |state, cx| {
        state.open_session_repo(repo.root.clone(), repo_id.clone(), None, cx);
    });
    wait_for(cx2, "remount page", |cx| {
        state_two.read_with(cx, |state, _| {
            state.core_graph().is_some()
                && state.graph().is_some()
                && state.has_restored_view()
        })
    });
    let remount_token = view_token(&state_two, cx2);
    wait_selector(
        cx2,
        selector(format!("detail-file-view-{remount_token}-tree")),
    );
    wait_selector(
        cx2,
        selector(format!("detail-compact-folders-{remount_token}-off")),
    );
    expect(
        cx2,
        label_selector(&remount_token, "tree", "one.txt"),
    );
    state_two.read_with(cx2, |state, _| {
        assert_eq!(
            state.repository_view().file_view,
            treering_core::types::FileViewType::Tree,
            "a remounted window restores the repository's file view"
        );
        assert_eq!(
            state.effective_file_view(),
            treering_core::types::FileViewType::Tree,
            "the restored repository view outranks the changed global default"
        );
        assert!(
            !state.preferences().details.compact_folders,
            "a remounted panel must start from the saved compact preference"
        );
    });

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

    // Confirm the session also includes untracked files when comparing a
    // displayed commit with the working tree directly.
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
