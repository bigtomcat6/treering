//! Headless acceptance for repository-change refresh.
//!
//! Every fixture owns a temporary HOME/data directory and a real Git
//! repository. Watch notices are delivered through the public test seam; the
//! policy, retained count, footer failure and action deferral are asserted
//! through `AppState` rather than through wall-clock sleeps.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, TestAppContext};
use treering::app_state::{ActionIntent, AppState, REFRESH_FAILURE_PREFIX, RowTarget, StatusTone};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering_core::notice::Notice;
use treering_core::types::Action;

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-refresh-test-{}-{}-{label}",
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

fn add_commit(root: &Path, home: &Path, name: &str) {
    std::fs::write(root.join(name), b"changed\n").unwrap();
    git(root, home, &["add", "-A"]);
    git(root, home, &["commit", "-q", "-m", name]);
}

/// Register -> scan -> open one repository through the public core registry.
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
        request_id: "refresh-scan".into(),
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

/// Read one page through the same public API `AppState` uses and publish it.
fn publish_first_page(
    state: &gpui::Entity<AppState>,
    session: &CoreSession,
    repo_id: &str,
    count: usize,
    cx: &mut TestAppContext,
) {
    let request = state.read_with(cx, |state, _| {
        treering_core::types::LoadGraphRequest::Load {
            request_id: "fixture-page".into(),
            repo_id: repo_id.to_string(),
            selection: state.graph_request().selection.to_core(),
            options: state.graph_request().options.clone(),
            count,
        }
    });
    let page = session
        .load_graph(request, Default::default())
        .expect("fixture page");
    let refs = session
        .retained_native_refs(repo_id, &page.query_id)
        .expect("fixture refs");
    let view = treering::data::repo_graph_from_result(
        &page,
        &refs,
        state
            .read_with(cx, |state, _| state.requested_path().display().to_string())
            .as_str(),
        false,
    )
    .expect("fixture projection");
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        assert!(state.publish_session_graph(
            revision,
            treering::data::LoadedGraph {
                view,
                result: Arc::new(page),
                native_refs: refs,
            },
            cx,
        ));
    });
}

fn settle<T>(
    cx: &mut TestAppContext,
    timeout: Duration,
    mut done: impl FnMut(&TestAppContext) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = done(cx) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the refresh policy"
        );
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// A window state with one published session-backed page.
struct Fixture {
    _temp: TempDir,
    repo: PathBuf,
    home: PathBuf,
    session: Arc<CoreSession>,
    jobs: Jobs,
    state: gpui::Entity<AppState>,
    repo_id: String,
    generation: u64,
}

impl Fixture {
    fn new(cx: &mut TestAppContext, label: &str, commits: usize) -> Self {
        let temp = TempDir::new(label);
        let home = temp.0.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = temp.0.join("repo");
        init_repo(&repo, &home, commits);
        let session = CoreSession::open_in(temp.0.join("data")).unwrap();
        let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
        let jobs = Jobs::default();
        let state =
            cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
        state.update(cx, |state, cx| {
            state.open_session_repo(repo.clone(), repo_id.clone(), None, cx)
        });
        publish_first_page(&state, &session, &repo_id, 2, cx);
        let generation = state.read_with(cx, |state, _| state.repo_session().unwrap().generation);
        Self {
            _temp: temp,
            repo,
            home,
            session,
            jobs,
            state,
            repo_id,
            generation,
        }
    }

    fn notice(&self, revision: u64, cx: &mut TestAppContext) {
        let repo_id = self.repo_id.clone();
        self.state.update(cx, |state, cx| {
            state.deliver_notice_for_test(Notice::RepoChanged { repo_id, revision }, cx);
        });
    }

    fn commit(&self, name: &str) {
        add_commit(&self.repo, &self.home, name);
    }

    fn settle_refresh(&self, cx: &mut TestAppContext, expected_commits: usize) {
        let state = self.state.clone();
        settle(cx, Duration::from_secs(20), |cx| {
            state
                .read_with(cx, |state, _| {
                    (!state.graph_stale() && state.refresh_failure().is_none())
                        .then(|| state.graph().map(|graph| graph.commits.len()))
                        .flatten()
                })
                .filter(|rows| {
                    state.read_with(cx, |state, _| state.refresh_read_count()) > 0
                        && *rows == expected_commits
                })
        });
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.jobs.join_after_exit();
        self.session.shutdown();
    }
}

#[gpui::test]
fn newer_repo_change_refreshes_exactly_once_after_the_debounce(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "notice-once", 2);
    fixture.commit("new-tip");
    for revision in 1..=5 {
        fixture.notice(revision, cx);
    }
    assert_eq!(
        fixture
            .state
            .read_with(cx, |state, _| state.refresh_read_count()),
        0,
        "no read may start inside the 300 ms debounce window"
    );
    fixture.settle_refresh(cx, 2);
    assert_eq!(
        fixture
            .state
            .read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "five notices for one epoch must coalesce into one retained-page read"
    );
    assert_eq!(
        fixture.state.read_with(cx, |state, _| state
            .core_graph()
            .map(|graph| graph.requested_count)),
        Some(2),
        "the read must re-use the retained page count"
    );
}

#[gpui::test]
fn wrong_repo_delayed_notice_and_non_increasing_revisions_are_ignored(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "wrong-repo", 2);
    fixture.commit("new-tip");

    let state = fixture.state.clone();
    state.update(cx, |state, cx| {
        state.deliver_notice_for_test(
            Notice::RepoChanged {
                repo_id: "repo_other".into(),
                revision: 900,
            },
            cx,
        );
        assert!(
            !state.graph_stale(),
            "another repository's notice is never current"
        );
        state.deliver_notice_for_test(
            Notice::RepoChanged {
                repo_id: "repo_other".into(),
                revision: 1,
            },
            cx,
        );
        assert!(!state.graph_stale());
    });
    fixture.notice(7, cx);
    fixture.notice(7, cx);
    fixture.notice(6, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0,
        "the duplicate and lower revision must not schedule extra reads"
    );
    fixture.settle_refresh(cx, 2);
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "only the first newer notice starts a read"
    );
}

#[gpui::test]
fn refresh_during_an_action_waits_and_runs_once_after_finish(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "action-defer", 2);
    let state = fixture.state.clone();
    state.update(cx, |state, cx| state.set_action_running(true, cx));
    fixture.commit("new-tip");
    fixture.notice(1, cx);
    let elapsed = settle(cx, Duration::from_secs(2), |cx| {
        state.read_with(cx, |state, _| {
            (state.refresh_read_count() == 0
                && state.refresh_pending()
                && state.graph_revision() == 2)
                .then_some(())
        })
    });
    let _ = elapsed;
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0,
        "a running action defers the refresh"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().map(|g| g.commits.len())),
        Some(2),
        "the old page stays visible while the action owns the window"
    );

    let generation = fixture.generation;
    let started = state.update(cx, |state, cx| state.finish_action(generation, true, cx));
    assert!(
        started,
        "finishing the action starts the one deferred refresh"
    );
    fixture.settle_refresh(cx, 2);
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "the action end and the deferred notice must not read twice"
    );
}

#[gpui::test]
fn a_failed_refresh_keeps_the_old_page_blocks_writes_and_retries(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "failure", 2);
    let state = fixture.state.clone();
    let old_head = state.read_with(cx, |state, _| state.selected_oid().map(str::to_string));
    fixture.commit("new-tip");

    // Start the retained-page read through the same command the footer uses,
    // then fail that exact revision through the graph-read failure seam. This
    // is the deterministic form of a read that dies before it can publish.
    let failed_revision = state.update(cx, |state, cx| {
        state.refresh_now(cx);
        state.graph_revision()
    });
    state.update(cx, |state, cx| {
        assert!(state.fail_graph_load(failed_revision, "fixture read failed", cx));
    });
    let (stale, failure, graph_rows, selected) = state.read_with(cx, |state, _| {
        (
            state.graph_stale(),
            state.refresh_failure().map(str::to_string),
            state.graph().map(|graph| graph.commits.len()),
            state.selected_oid().map(str::to_string),
        )
    });
    assert!(stale, "a failed refresh marks the page stale");
    let failure = failure.expect("a failed refresh keeps its message");
    assert!(failure.starts_with(REFRESH_FAILURE_PREFIX));
    assert!(failure.contains("fixture read failed"));
    assert_eq!(graph_rows, Some(2), "the old page must remain readable");
    assert_eq!(selected, old_head, "the old selection is untouched");
    let status = state
        .read_with(cx, |state, _| state.status().cloned())
        .unwrap();
    assert_eq!(status.tone, StatusTone::Error);
    assert!(status.text.starts_with(REFRESH_FAILURE_PREFIX));
    assert!(state.read_with(cx, |state, _| state.can_retry_refresh()));

    let intent = state.read_with(cx, |state, _| ActionIntent {
        repo_epoch: state.repo_epoch(),
        graph_revision: state.graph_revision(),
        action: Action::CheckoutCommit {
            oid: old_head.clone().unwrap(),
        },
        target: RowTarget::Commit {
            oid: old_head.clone().unwrap(),
        },
        description: "Fixture write".into(),
        needs_dialog: true,
    });
    assert!(
        !state.update(cx, |state, cx| state.request_action(intent, cx)),
        "writes stay blocked while the graph is stale"
    );
    let status = state
        .read_with(cx, |state, _| state.status().cloned())
        .unwrap();
    assert!(
        status.text.contains("refresh"),
        "the block must explain the refresh step: {}",
        status.text
    );

    // The footer Retry keeps the old page while it reads; success then clears
    // the failure and unblocks writes.
    state.update(cx, |state, cx| state.retry_refresh_action(cx));
    assert!(state.read_with(cx, |state, _| state.can_retry_refresh()));
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().map(|g| g.commits.len())),
        Some(2),
        "Retry does not clear the visible page"
    );
    fixture.settle_refresh(cx, 2);
    assert!(state.read_with(cx, |state, _| state.refresh_failure().is_none()));
    assert!(!state.read_with(cx, |state, _| state.graph_stale()));
    let intent = state.read_with(cx, |state, _| ActionIntent {
        repo_epoch: state.repo_epoch(),
        graph_revision: state.graph_revision(),
        action: Action::CheckoutCommit {
            oid: old_head.clone().unwrap(),
        },
        target: RowTarget::Commit {
            oid: old_head.clone().unwrap(),
        },
        description: "Fixture write".into(),
        needs_dialog: true,
    });
    assert!(
        state.update(cx, |state, cx| state.request_action(intent, cx)),
        "a successful refresh allows the same write target again"
    );
}

#[gpui::test]
fn refresh_keeps_the_selected_commit_and_loaded_row_count(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "retain", 5);
    let state = fixture.state.clone();
    // Select the second row so a refresh must follow the target, not the index.
    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 1, cx));
    });
    let selected = state.read_with(cx, |state, _| state.selected_oid().map(str::to_string));
    // Grow the visible page through the public paging path.
    assert!(state.update(cx, |state, cx| state.request_more(cx)));
    settle(cx, Duration::from_secs(20), |cx| {
        (!state.read_with(cx, |state, _| state.loading_more())).then_some(())
    });
    let loaded = state.read_with(cx, |state, _| state.graph().unwrap().commits.len());
    assert_eq!(
        loaded, 5,
        "the fixture page must grow past the initial two rows"
    );
    let requested = state.read_with(cx, |state, _| state.core_graph().unwrap().requested_count);
    assert_eq!(requested, 2002, "core reports the accumulated page count");

    fixture.commit("new-tip");
    fixture.notice(1, cx);
    fixture.settle_refresh(cx, 5);
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        selected,
        "the selected commit survives a refresh"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().unwrap().commits.len()),
        loaded,
        "the refresh keeps the number of loaded commits"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.core_graph().unwrap().requested_count),
        loaded,
        "the read uses the actual loaded count, not the previous request size"
    );
}

#[gpui::test]
fn newer_notice_survives_an_interrupted_claimed_read_and_then_refreshes(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "claimed-read", 2);
    let state = fixture.state.clone();
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    let count = state.update(cx, |state, _| state.begin_graph_load(revision));
    assert_eq!(count, Some(2), "the claim returns the retained page count");
    assert_eq!(
        state.update(cx, |state, _| state.begin_graph_load(revision)),
        None,
        "one revision can be claimed only once"
    );

    fixture.commit("new-tip");
    fixture.notice(1, cx);
    for _ in 0..20 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0,
        "a notice waits while another graph read is claimed"
    );
    assert!(state.read_with(cx, |state, _| state.refresh_pending()));
    assert!(state.update(cx, |state, cx| state.fail_graph_load(
        revision,
        "fixture read interrupted",
        cx
    )));
    fixture.settle_refresh(cx, 2);
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "the pending newer notice starts exactly one read after the claim settles"
    );
    assert!(!state.read_with(cx, |state, _| state.refresh_pending()));
}

#[gpui::test]
fn notice_and_paging_interleave_without_losing_either_read(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "paging-interleave", 6);
    let state = fixture.state.clone();
    fixture.commit("new-tip");
    let tip = git(&fixture.repo, &fixture.home, &["rev-parse", "HEAD"]);
    fixture.notice(1, cx);
    assert!(state.update(cx, |state, cx| state.request_more(cx)));
    // Deliver More before the debounce expires. Its frozen roots cannot cover
    // this notice even though the appended page is useful to the reader.
    let deadline = Instant::now() + Duration::from_secs(15);
    while !fixture.jobs.is_finished() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.executor().advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
    state.read_with(cx, |state, _| {
        assert!(!state.loading_more());
        assert_eq!(state.graph().unwrap().commits.len(), 6);
        assert!(state.graph_stale(), "a frozen result cannot cover a live notice");
    });
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    settle(cx, Duration::from_secs(20), |cx| {
        state.read_with(cx, |state, _| {
            (!state.loading_more()
                && !state.refresh_pending()
                && !state.graph_stale()
                && state.refresh_read_count() > 0)
                .then_some(())
        })
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "the notice and the page append must coalesce into one refresh"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().unwrap().commits.len()),
        6,
        "the live refresh retains the appended page size"
    );
    assert_eq!(state.read_with(cx, |state, _| state.graph().unwrap().commits[0].hash.clone()), tip);
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

fn flush_workers(cx: &mut TestAppContext, jobs: &Jobs) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.executor().advance_clock(Duration::from_millis(40));
    cx.run_until_parked();
}

fn mounted_fixture<'a>(
    cx: &'a mut TestAppContext, fixture: &Fixture,
) -> (gpui::Entity<AppState>, &'a mut gpui::VisualTestContext) {
    let (window, cx) = cx.add_window_view(|window, cx| {
        treering::view::WindowView::new_launch_with_session(
            None, fixture.session.clone(), fixture.jobs.clone(), window, cx,
        )
    });
    let state = window.read_with(cx, |view, _| view.state());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.repo.clone(), fixture.repo_id.clone(), None, cx)
    });
    publish_first_page(&state, &fixture.session, &fixture.repo_id, 2, cx);
    (state, cx)
}

#[gpui::test]
fn notice_disables_mounted_menu_and_preexisting_confirmation(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "stale-mounted-action", 2);
    let (state, cx) = mounted_fixture(cx, &fixture);
    let open_menu = |cx: &mut gpui::VisualTestContext| {
        state.update(cx, |s, cx| {
            let oid = s.selected_oid().unwrap().to_owned();
            assert!(s.emit_context_target(s.graph_revision(), &oid, None, gpui::point(gpui::px(260.), gpui::px(110.)), cx));
        });
        flush_workers(cx, &fixture.jobs);
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        assert!(cx.debug_bounds("treering-action-menu").is_some());
    };
    open_menu(cx);
    click(cx, "treering-action-item-0");
    click(cx, "treering-action-trust");
    state.update(cx, |s, cx| {
        s.deliver_notice_for_test(Notice::RepoChanged { repo_id: fixture.repo_id.clone(), revision: 1 }, cx);
    });
    click(cx, "treering-action-submit");
    assert!(!state.read_with(cx, |s, _| s.action_running()));
    assert_eq!(git(&fixture.repo, &fixture.home, &["symbolic-ref", "HEAD"]), "refs/heads/main");
    click(cx, "treering-action-cancel");

    // This menu is prepared from the retained snapshot; keep virtual time
    // inside the debounce while its worker finishes.
    open_menu(cx);
    click(cx, "treering-action-item-0");
    assert!(cx.debug_bounds("treering-action-menu").is_some());
    assert!(!state.read_with(cx, |s, _| s.action_running()));
}

#[gpui::test]
fn cancelling_stale_force_confirmation_drains_one_retained_refresh(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "stale-force-confirmation", 2);
    // T7 auto-paging is a user-visible default: with two retained rows and a
    // third commit on `unmerged`, the mounted view would append that commit
    // before this action starts. This test pins the T6 refresh policy around a
    // fixed two-row retained page, so keep paging manual for this fixture.
    // The refresh assertions below are unchanged.
    fixture
        .session
        .update_preferences(treering_core::types::PreferencesPatch {
            paging: Some(treering_core::types::PagingPatch {
                auto_load: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("paging preference");
    fixture
        .state
        .update(cx, |state, cx| state.adopt_session_preferences(cx));
    fixture.session.service().set_user_env(treering_core::exec::UserEnv::for_test(
        &fixture.home, &fixture.home.join(".gitconfig"), &git_binary(),
    ));
    git(&fixture.repo, &fixture.home, &["switch", "-qc", "unmerged", "HEAD^"]);
    fixture.commit("unmerged-tip");
    let oid = git(&fixture.repo, &fixture.home, &["rev-parse", "HEAD"]);
    git(&fixture.repo, &fixture.home, &["switch", "-q", "main"]);
    let (state, cx) = mounted_fixture(cx, &fixture);
    state.update(cx, |s, cx| {
        assert!(s.emit_context_target(s.graph_revision(), &oid, Some(b"refs/heads/unmerged".to_vec()), gpui::point(gpui::px(260.), gpui::px(110.)), cx));
    });
    flush_workers(cx, &fixture.jobs);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    click(cx, "treering-action-item-2");
    click(cx, "treering-action-trust");
    click(cx, "treering-action-submit");
    assert!(state.read_with(cx, |s, _| s.action_running()), "the branch deletion entered the worker");
    flush_workers(cx, &fixture.jobs);
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert!(cx.debug_bounds("treering-action-force-delete").is_some(), "expected force confirmation; error panel: {:?}", cx.debug_bounds("treering-action-error"));
    state.update(cx, |s, cx| {
        s.deliver_notice_for_test(Notice::RepoChanged { repo_id: fixture.repo_id.clone(), revision: 100 }, cx);
    });
    cx.executor().advance_clock(Duration::from_millis(320));
    cx.run_until_parked();
    assert_eq!(state.read_with(cx, |s, _| s.refresh_read_count()), 0);
    click(cx, "treering-action-force-delete");
    assert!(state.read_with(cx, |s, _| s.action_running()));
    click(cx, "treering-action-keep-branch");
    assert!(!state.read_with(cx, |s, _| s.action_running()));
    assert_eq!(state.read_with(cx, |s, _| s.graph().unwrap().commits.len()), 2);
    settle(cx, Duration::from_secs(15), |cx| {
        state.read_with(cx, |s, _| (!s.graph_stale()).then_some(()))
    });
    assert_eq!(state.read_with(cx, |s, _| s.refresh_read_count()), 1);
    assert_eq!(git(&fixture.repo, &fixture.home, &["rev-parse", "unmerged"]), oid);
}

#[gpui::test]
fn footer_retry_reopens_only_the_restored_registry_binding(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "revoked-retry", 2);
    let (state, cx) = mounted_fixture(cx, &fixture);
    state.update(cx, |s, cx| {
        let mut query = s.graph_query().clone();
        query.branches = Some(vec![b"refs/heads/main".to_vec()]);
        assert!(s.set_graph_query(query, cx));
    });
    settle(cx, Duration::from_secs(15), |cx| {
        state.read_with(cx, |s, _| s.core_graph()).map(|_| ())
    });
    let selected = state.read_with(cx, |s, _| s.selected_oid().unwrap().to_owned());
    let metadata = fixture.repo.join(".git");
    let moved = fixture._temp.0.join("saved-metadata");
    std::fs::rename(&metadata, &moved).unwrap();
    state.update(cx, |state, cx| state.refresh_now(cx));
    settle(cx, Duration::from_secs(15), |cx| {
        state.read_with(cx, |s, _| s.can_retry_refresh()).then_some(())
    });
    let query = state.read_with(cx, |s, _| s.core_graph().unwrap().query_id.clone());
    assert!(fixture.session.retained_native_refs(&fixture.repo_id, &query).is_err());
    state.read_with(cx, |s, _| {
        assert!(s.graph_stale());
        assert_eq!(s.graph().unwrap().commits.len(), 2);
        assert_eq!(s.selected_oid(), Some(selected.as_str()));
    });
    // A newly initialized repository at the same path is not the binding that
    // the user selected. Recovery needs the original metadata identity.
    git(&fixture.repo, &fixture.home, &["init", "-q", "-b", "main"]);
    assert!(matches!(
        fixture.session.service().prepare_project_reopen(&fixture.repo_id, Default::default()),
        Err(error) if error.code == treering_core::types::ErrorCode::RepositoryChanged
    ));
    std::fs::remove_dir_all(&metadata).unwrap();
    std::fs::rename(&moved, &metadata).unwrap();
    let cancel = treering_core::exec::CancelToken::new();
    let candidate = fixture.session.service()
        .prepare_project_reopen(&fixture.repo_id, cancel.clone()).unwrap().unwrap();
    cancel.cancel();
    assert!(matches!(
        fixture.session.service().publish_project_open(candidate),
        Err(error) if error.code == treering_core::types::ErrorCode::Cancelled
    ));
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    click(cx, "treering-status-retry");
    settle(cx, Duration::from_secs(15), |cx| {
        state.read_with(cx, |s, _| {
            (!s.graph_stale() || s.refresh_failure().is_some_and(|text| text.contains("No current graph reference catalog"))).then_some(())
        })
    });
    state.read_with(cx, |s, _| {
        assert!(!s.can_retry_refresh(), "{:?}", s.refresh_failure());
        assert_ne!(s.repo_session().unwrap().repo_id, fixture.repo_id);
        assert_eq!(s.graph_query().branches, Some(vec![b"refs/heads/main".to_vec()]));
        assert_eq!(s.graph().unwrap().commits.len(), 2);
        assert_eq!(s.selected_oid(), Some(selected.as_str()));
    });
}

#[gpui::test]
fn switching_repositories_discards_the_old_notice(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "switch", 2);
    let state = fixture.state.clone();
    let other = TempDir::new("switch-other");
    let other_home = other.0.join("home");
    std::fs::create_dir_all(&other_home).unwrap();
    let other_repo = other.0.join("repo");
    init_repo(&other_repo, &other_home, 2);
    let (other_id, _) = open_registered(&fixture.session, &other_repo).expect("open second repo");

    fixture.commit("old-repo-change");
    fixture.notice(1, cx);
    // Switch before the debounce fires. The old binding's timer must die.
    state.update(cx, |state, cx| {
        state.open_session_repo(other_repo.clone(), other_id.clone(), None, cx)
    });
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0,
        "a repository switch invalidates the pending refresh"
    );
    assert!(!state.read_with(cx, |state, _| state.graph_stale()));

    // A delayed notice for the previous binding must be ignored.
    state.update(cx, |state, cx| {
        state.deliver_notice_for_test(
            Notice::RepoChanged {
                repo_id: fixture.repo_id.clone(),
                revision: 2,
            },
            cx,
        );
    });
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0
    );

    publish_first_page(&state, &fixture.session, &other_id, 2, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.repo_session().unwrap().repo_id.clone()),
        other_id
    );
}

#[gpui::test]
fn real_commit_notice_refreshes_within_the_timeout(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let fixture = Fixture::new(cx, "real-watch", 2);
    let state = fixture.state.clone();
    fixture.commit("watcher-tip");
    let new_head = git(&fixture.repo, &fixture.home, &["rev-parse", "HEAD"]);
    settle(cx, Duration::from_secs(30), |cx| {
        state.read_with(cx, |state, _| {
            (state.refresh_read_count() > 0
                && !state.graph_stale()
                && state.graph().is_some_and(|graph| {
                    graph
                        .commits
                        .first()
                        .is_some_and(|commit| commit.hash == new_head)
                }))
            .then_some(())
        })
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "one real watcher notice starts one retained-page refresh"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        Some(git(&fixture.repo, &fixture.home, &["rev-parse", "HEAD^"])),
        "the previous selected commit survives the refresh"
    );
}

#[gpui::test]
fn fresh_repository_first_commit_appears_after_a_notice(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempDir::new("fresh");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &home, &["init", "-q", "-b", "main"]);
    let session = CoreSession::open_in(temp.0.join("data")).unwrap();
    let (repo_id, _) = open_registered(&session, &repo).expect("open empty repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.clone(), repo_id.clone(), None, cx)
    });
    publish_first_page(&state, &session, &repo_id, 2, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().unwrap().commits.len()),
        0,
        "an unborn repository starts empty"
    );
    add_commit(&repo, &home, "first.txt");
    settle(cx, Duration::from_secs(30), |cx| {
        state.read_with(cx, |state, _| {
            state
                .graph()
                .filter(|graph| graph.commits.len() == 1)
                .map(|_| ())
        })
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        Some(git(&repo, &home, &["rev-parse", "HEAD"]))
    );
    jobs.join_after_exit();
    session.shutdown();
}
