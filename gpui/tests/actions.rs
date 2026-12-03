//! Normal-library mounted coverage for the local actions overlay.
//!
//! This target links `treering` and renders the real `WindowView`
//! with the production overlay registration line, so a right-click on a loaded
//! fixture row/ref must prepare authority, confirm, execute one real Git write,
//! show the trusted result and request a graph refresh. The private action
//! modules are included at crate scope only for the feature's own tests; this
//! target is still a separate integration test and never changes the library's
//! mount table.

pub use treering::{app_state, data, graph, jobs, text, view, widgets};

#[path = "../src/features/actions/mod.rs"]
mod actions;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use treering::app_state::AppState;
use treering::data::{RefKind, load_repo};
use treering::jobs::Jobs;
use treering::view::WindowView;
use gpui::{Modifiers, MouseButton, point};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let fixture = Self { root: fresh_dir() };
        fixture.git(&["init", "-q", "-b", "main"]);
        fixture.git(&["config", "user.name", "Fixture"]);
        fixture.git(&["config", "user.email", "fixture@example.invalid"]);
        fixture.git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(fixture.root.join("a.txt"), b"one\n").unwrap();
        fixture.git(&["add", "a.txt"]);
        fixture.git(&["commit", "-q", "-m", "one"]);
        fixture.git(&["branch", "feature"]);
        fixture.git(&["branch", "other"]);
        fixture
    }

    fn git_command(&self) -> Command {
        let mut command = Command::new("git");
        command.env_clear()
            .current_dir(&self.root)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("HOME", &self.root)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .env("LC_ALL", "C");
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

    fn ref_exists(&self, reference: &str) -> bool {
        self.git_command()
            .args(["show-ref", "--verify", "--quiet", reference])
            .status()
            .unwrap()
            .success()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fresh_dir() -> PathBuf {
    loop {
        let path = std::env::temp_dir().join(format!("treering-mounted-actions-{}-{}",
            std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        match std::fs::create_dir(&path) {
            Ok(()) => return path.canonicalize().unwrap(),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create isolated test directory: {error}"),
        }
    }
}

fn isolated_child(test: &str) -> bool {
    // A clean child, not a process-wide environment mutation while tests run.
    if std::env::var_os("TREERING_MOUNTED_ACTIONS_TEST").as_deref() == Some(test.as_ref()) {
        return true;
    }
    let isolation = Fixture { root: fresh_dir() };
    for sub in ["home", "data", "config", "tmp"] {
        std::fs::create_dir(isolation.root.join(sub)).unwrap();
    }
    let output = Command::new(std::env::current_exe().unwrap()).env_clear()
        .args(["--exact", test, "--test-threads=1", "--nocapture"])
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", isolation.root.join("home"))
        .env("XDG_DATA_HOME", isolation.root.join("data"))
        .env("XDG_CONFIG_HOME", isolation.root.join("config"))
        .env("TMPDIR", isolation.root.join("tmp"))
        .env("TREERING_MOUNTED_ACTIONS_TEST", test)
        .output().unwrap();
    assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated test {test} failed:\n{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
    false
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    redraw(cx);
}

fn redraw(cx: &mut gpui::VisualTestContext) {
    // GPUI's deferred overlay can retain debug bounds from a previous frame.
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn right_click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_mouse_down(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        MouseButton::Right,
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn wait_for(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cx.cx.executor().advance_clock(Duration::from_millis(20));
        redraw(cx);
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "selector {selector} did not render before the deadline"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn mounted_ref_menu_deletes_one_fixture_branch_and_refreshes(cx: &mut gpui::TestAppContext) {
    if !isolated_child("mounted_ref_menu_deletes_one_fixture_branch_and_refreshes") { return; }
    let fixture = Fixture::new();
    let graph = load_repo(&fixture.root, 1_000).unwrap();
    let feature_index = graph.commits[0]
        .refs
        .iter()
        .position(|label| {
            label.kind == RefKind::Branch
                && label.raw_name.as_deref() == Some(b"refs/heads/feature")
        })
        .expect("feature badge is part of the painted row");
    let feature_selector: &'static str =
        Box::leak(format!("treering-ref-0-{feature_index}").into_boxed_str());

    let (window_view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(fixture.root.clone(), graph, Jobs::default(), window, cx)
    });
    let state = window_view.read_with(&*cx, |view, _| view.state());
    let focus = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.focused(app));
    click(cx, "find-query");
    let find_focus = focus(cx).expect("mounted Find focused");

    // An actual no-text ActionModal (not TextField) must suppress Find's shortcut.
    right_click(cx, feature_selector);
    wait_for(cx, "treering-action-menu");
    click(cx, "treering-action-item-2");
    assert!(cx.debug_bounds("treering-action-title-删除分支").is_some());
    let modal_focus = focus(cx).expect("mounted action modal focused");
    assert_ne!(modal_focus, find_focus);
    cx.simulate_keystrokes("secondary-f");
    assert_eq!(focus(cx), Some(modal_focus));
    assert!(
        cx.debug_bounds("treering-action-trust").is_some(),
        "the write trust acknowledgement must be visible before submit"
    );
    click(cx, "treering-action-trust");
    click(cx, "treering-action-submit");

    // Change the requested query while the worker's terminal result is still
    // pending foreground delivery; that result must refresh this new query.
    assert!(cx.debug_bounds("treering-action-activity").is_some());
    assert!(cx.debug_bounds("treering-action-result").is_none());
    let (query, changed_revision) = state.update(cx, |s, cx| {
        let mut query = s.graph_query().clone();
        query.options.first_parent = true;
        s.set_graph_query(query.clone(), cx);
        (query, s.graph_revision())
    });

    wait_for(cx, "treering-action-result");
    assert!(!fixture.ref_exists("refs/heads/feature"));
    assert!(fixture.ref_exists("refs/heads/other"));
    state.read_with(&*cx, |state: &AppState, _| {
        assert_eq!(state.graph_revision(), changed_revision + 1);
        assert_eq!(state.graph_query(), &query);
    });
    assert_eq!(focus(cx), Some(find_focus));

    let deadline = Instant::now() + Duration::from_secs(15);
    while !state.read_with(cx, |s, _| s.graph().is_some()) {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.executor().advance_clock(Duration::from_millis(20));
        redraw(cx);
    }
    assert!(!state.read_with(cx, |s, _| s.graph().unwrap().refs.iter()
        .any(|r| r.raw_name == b"refs/heads/feature")));
}

#[gpui::test]
fn mounted_dialog_refuses_stale_head_without_writing(cx: &mut gpui::TestAppContext) {
    if !isolated_child("mounted_dialog_refuses_stale_head_without_writing") { return; }
    let fixture = Fixture::new();
    let graph = load_repo(&fixture.root, 1_000).unwrap();
    let feature = graph.commits[0].refs.iter()
        .position(|r| r.raw_name.as_deref() == Some(b"refs/heads/feature")).unwrap();
    let selector = Box::leak(format!("treering-ref-0-{feature}").into_boxed_str());
    let (window, cx) = cx.add_window_view(|window, cx|
        WindowView::new_loaded(fixture.root.clone(), graph, Jobs::default(), window, cx));
    let state = window.read_with(cx, |w, _| w.state());
    let revision = state.read_with(cx, |s, _| s.graph_revision());
    right_click(cx, selector);
    wait_for(cx, "treering-action-menu");
    click(cx, "treering-action-item-2");
    assert!(cx.debug_bounds("treering-action-title-删除分支").is_some());
    let before = fixture.git(&["rev-parse", "HEAD", "refs/heads/feature"]);
    fixture.git(&["switch", "-q", "other"]);
    click(cx, "treering-action-trust");
    click(cx, "treering-action-submit");
    wait_for(cx, "treering-action-error");
    assert_eq!(state.read_with(cx, |s, _| s.graph_revision()), revision + 1);
    assert_eq!(fixture.git(&["rev-parse", "HEAD", "refs/heads/feature"]), before);
    assert_eq!(fixture.git(&["symbolic-ref", "HEAD"]), "refs/heads/other");
}

#[gpui::test]
fn mounted_preview_is_discarded_when_the_query_changes(cx: &mut gpui::TestAppContext) {
    if !isolated_child("mounted_preview_is_discarded_when_the_query_changes") { return; }
    let fixture = Fixture::new();
    let graph = load_repo(&fixture.root, 1_000).unwrap();
    let feature = graph.commits[0].refs.iter()
        .position(|r| r.raw_name.as_deref() == Some(b"refs/heads/feature")).unwrap();
    let selector = Box::leak(format!("treering-ref-0-{feature}").into_boxed_str());
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx|
        WindowView::new_loaded(fixture.root.clone(), graph, jobs.clone(), window, cx));
    let state = window.read_with(cx, |w, _| w.state());
    right_click(cx, selector);
    assert!(!jobs.is_finished(), "preview should run on a Jobs worker");
    state.update(cx, |s, cx| s.refresh_graph(cx));
    let deadline = Instant::now() + Duration::from_secs(15);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
        cx.executor().advance_clock(Duration::from_millis(20));
        redraw(cx);
    }
    cx.executor().advance_clock(Duration::from_millis(20));
    redraw(cx);
    assert!(cx.debug_bounds("treering-action-menu").is_none());
    assert!(cx.debug_bounds("treering-action-error").is_none());
}
