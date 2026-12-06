//! Startup-facing integration coverage for the launch path and the graph's
//! empty-selection state. The sidebar's own storage tests live in
//! `gpui/tests/project_tree.rs`.

mod app_state {
    pub use treering::app_state::*;
}

mod jobs {
    pub use treering::jobs::*;
}

mod view {
    pub use treering::view::*;
}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use app_state::AppState;
use gpui::{
    AppContext, Entity, Modifiers, TestAppContext, VisualTestContext, point, px, size,
};
use jobs::Jobs;
use treering::data::{CommitRow, GraphLayout, RepoGraph};
use treering::graph::{GraphView, LIST_HEIGHT, ROW_HEIGHT};
use view::WindowView;

/// Parent process variables. The children get their own isolated HOME and a
/// phase; the test process itself never mutates its environment.
const STARTUP_HOME: &str = "TREERING_TEST_STARTUP_HOME";
const STARTUP_PHASE: &str = "TREERING_TEST_STARTUP_PHASE";
const STARTUP_PROJECT: &str = "TREERING_TEST_STARTUP_PROJECT";
static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

const PHASE_EMPTY: &str = "empty";
const PHASE_FIRST: &str = "first";
const PHASE_RELAUNCH: &str = "relaunch";
const PHASE_CONTENTION: &str = "contention";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-startup-{}-{}-{label}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let executable = std::env::var_os("TEST_GIT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("git"));
    let output = Command::new(executable)
        .current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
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

fn init_repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    fs::write(path.join("tracked.txt"), b"one\n").unwrap();
    git(path, &["add", "tracked.txt"]);
    git(path, &["commit", "-q", "-m", "one"]);
}

fn pump(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    std::thread::sleep(Duration::from_millis(1));
}

fn click_repository_row(cx: &mut VisualTestContext) {
    let Some(body) = cx.debug_bounds("treering-project-tree-body") else {
        return;
    };
    cx.simulate_click(
        point(
            body.origin.x + px(48.0),
            body.origin.y + px(4.0 + ROW_HEIGHT * 1.5),
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn wait_for_sidebar(cx: &mut VisualTestContext, writable: bool) {
    let expected = if writable {
        "treering-project-tree-add"
    } else {
        "treering-project-tree-read-only"
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while cx.debug_bounds(expected).is_none() {
        assert!(
            Instant::now() < deadline,
            "the sidebar did not reach {expected}"
        );
        pump(cx);
    }
}

fn open_nested_repository(
    cx: &mut VisualTestContext,
    state: &Entity<AppState>,
    repository: &Path,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while state.read_with(cx, |state, _| state.requested_path() != repository) {
        assert!(
            Instant::now() < deadline,
            "the sidebar never opened {}",
            repository.display()
        );
        click_repository_row(cx);
        pump(cx);
    }
    while state.read_with(cx, |state, _| {
        state
            .graph()
            .is_none_or(|graph| graph.commits.is_empty())
    }) {
        assert!(
            Instant::now() < deadline,
            "the opened repository never published its graph"
        );
        pump(cx);
    }
}

fn app_data_dir(home: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library")
            .join("Application Support")
            .join("io.github.bigtomcat6.treering")
    }
    #[cfg(not(target_os = "macos"))]
    {
        // The child sets XDG_DATA_HOME to its isolated HOME.
        home.join("io.github.bigtomcat6.treering")
    }
}

fn remove_window(cx: &mut VisualTestContext, jobs: &Jobs) {
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    jobs.join_after_exit();
}

fn launch_child(phase: &str, home: &Path, project: Option<&Path>) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command.args([
        "--exact",
        "production_launch_registers_a_nested_repository_and_persists_across_relaunch",
    ]);
    command
        .env(STARTUP_HOME, home)
        .env(STARTUP_PHASE, phase)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home);
    if let Some(project) = project {
        command.env(STARTUP_PROJECT, project);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "startup child {phase}: {stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[gpui::test]
fn production_launch_registers_a_nested_repository_and_persists_across_relaunch(
    cx: &mut TestAppContext,
) {
    let phase = std::env::var(STARTUP_PHASE).ok();
    if phase.is_none() {
        // Parent: one isolated empty HOME, two separate child processes. The
        // second process proves the list survived a real process restart.
        let home = TempDir::new("isolated-home");
        let fixtures = TempDir::new("fixtures");
        let project = fixtures.path.join("project-folder");
        fs::create_dir_all(&project).unwrap();
        init_repo(&project.join("nested").join("repo"));
        assert!(
            fs::symlink_metadata(project.join(".git")).is_err(),
            "the project folder itself is not a repository"
        );
        assert!(
            fs::read_dir(&home.path).unwrap().next().is_none(),
            "the child HOME must start empty"
        );
        let empty_home = TempDir::new("isolated-empty-home");
        launch_child(PHASE_EMPTY, &empty_home.path, None);
        launch_child(PHASE_FIRST, &home.path, Some(&project));
        assert!(
            app_data_dir(&home.path).join("project-tree.json").exists(),
            "the first child must persist the list inside the isolated store"
        );
        launch_child(PHASE_RELAUNCH, &home.path, Some(&project));
        launch_child(PHASE_CONTENTION, &home.path, Some(&project));
        return;
    }

    // Child process: the isolated HOME is already set; never mutate the
    // parent process environment from here.
    let home = PathBuf::from(std::env::var_os(STARTUP_HOME).unwrap());
    assert_eq!(
        home.parent(),
        Some(fs::canonicalize(std::env::temp_dir()).unwrap().as_path())
    );
    assert!(
        home.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("treering-startup-")
            && home
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("-isolated-"),
    );
    assert_eq!(
        std::env::var_os("HOME").map(PathBuf::from).as_deref(),
        Some(home.as_path()),
        "the child must run with its own isolated HOME"
    );

    let project = std::env::var_os(STARTUP_PROJECT).map(PathBuf::from);
    let first = phase.as_deref() == Some(PHASE_FIRST);
    let empty = phase.as_deref() == Some(PHASE_EMPTY);
    if empty {
        let jobs = Jobs::default();
        let (window_view, cx) = cx.add_window_view(|window, cx| {
            WindowView::new_launch(None, jobs.clone(), window, cx)
        });
        let graph = window_view.read_with(cx, |view, _| view.graph());
        wait_for_sidebar(cx, true);
        assert!(
            cx.debug_bounds("treering-project-tree-add-empty").is_some(),
            "an empty isolated HOME must show the Add project folder action"
        );
        assert_eq!(
            graph.read_with(cx, |graph, _| graph.empty_message().map(|(m, _)| m.to_string())),
            Some("Select a repository in the sidebar".to_string())
        );
        assert!(
            cx.debug_bounds("treering-empty-state").is_some(),
            "the production graph must show its empty-selection state"
        );
        remove_window(cx, &jobs);
        return;
    }
    let project = project.expect("both startup children need the fixture project folder");
    if phase.as_deref() == Some(PHASE_CONTENTION) {
        // Hold the production writer lease from this process, then launch the
        // real no-argument window against the saved list.
        let data = app_data_dir(&home);
        let writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(data.join("writer.lock"))
            .expect("saved writer lock");
        writer.try_lock().expect("fixture holds the writer lease");
        let jobs = Jobs::default();
        let (window_view, cx) = cx.add_window_view(|window, cx| {
            WindowView::new_launch(None, jobs.clone(), window, cx)
        });
        let state = window_view.read_with(cx, |view, _| view.state());
        wait_for_sidebar(cx, false);
        assert!(
            cx.debug_bounds("treering-project-tree-add").is_none(),
            "a read-only window must not offer Add project folder"
        );
        let repo = fs::canonicalize(project.join("nested").join("repo")).unwrap();
        open_nested_repository(cx, &state, &repo);
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            None,
            "browsing the saved list must not report a registration failure"
        );
        remove_window(cx, &jobs);
        drop(writer);
        return;
    }

    let jobs = Jobs::default();
    let startup = if first {
        Some(project.clone())
    } else {
        None
    };
    let (window_view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch(startup.clone(), jobs.clone(), window, cx)
    });
    let state = window_view.read_with(cx, |view, _| view.state());

    if first {
        // The command-line folder is registered and scanned, but not opened.
        let deadline = Instant::now() + Duration::from_secs(30);
        while state.read_with(cx, |state, _| state.has_repo()) {
            assert!(
                Instant::now() < deadline,
                "launch must not auto-open a non-repository folder"
            );
            pump(cx);
        }
    } else {
        assert!(
            !state.read_with(cx, |state, _| state.has_repo()),
            "a no-argument launch starts with no repository selected"
        );
    }

    wait_for_sidebar(cx, true);
    let repo = fs::canonicalize(project.join("nested").join("repo")).unwrap();
    open_nested_repository(cx, &state, &repo);
    remove_window(cx, &jobs);
}

#[gpui::test]
fn launch_without_a_path_shows_the_empty_selection_state(cx: &mut TestAppContext) {
    let state = cx.new(|cx| AppState::new_launch(None, Jobs::default(), cx));
    let (graph, cx) = cx.add_window_view({
        let state = state.clone();
        move |window, cx| GraphView::for_state(state, LIST_HEIGHT, window, cx)
    });
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    assert_eq!(
        graph.read_with(cx, |graph, _| graph.total_rows()),
        0,
        "no repository is loaded before the sidebar selects one"
    );
    assert!(
        graph.read_with(cx, |graph, _| graph.last_render().frame) > 0,
        "the empty state must be rendered"
    );
    assert_eq!(
        graph.read_with(cx, |graph, _| graph.empty_message().map(|(m, _)| m.to_string())),
        Some("Select a repository in the sidebar".to_string())
    );
    assert!(
        cx.debug_bounds("treering-empty-state").is_some(),
        "the graph area must explain the empty selection"
    );
    assert!(
        !state.read_with(cx, |state, _| state.has_repo()),
        "a launch without a path does not open a repository"
    );
}

#[gpui::test]
fn startup_error_is_visible_in_the_graph_empty_state(cx: &mut TestAppContext) {
    let state = cx.new(|cx| AppState::new_launch(None, Jobs::default(), cx));
    let (graph, cx) = cx.add_window_view({
        let state = state.clone();
        move |window, cx| GraphView::for_state(state, LIST_HEIGHT, window, cx)
    });
    let reason = "The project list is in use by another TreeRing window.";
    state.update(cx, |state, cx| state.report_startup_error(reason, cx));
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
        Some(reason.to_string())
    );
    assert_eq!(
        graph.read_with(cx, |graph, _| graph.empty_message().map(|(m, e)| (m.to_string(), e))),
        Some((reason.to_string(), true)),
        "the graph must explain why the command-line folder could not be registered"
    );
    assert_eq!(
        graph.read_with(cx, |graph, _| graph.total_rows()),
        0,
        "an unregisterable command-line folder still opens no repository"
    );
    assert!(
        cx.debug_bounds("treering-empty-state").is_some(),
        "the graph must keep the empty state visible with the reason"
    );
}

fn graph_with_commits(count: usize) -> RepoGraph {
    let hashes: Vec<String> = (0..count).map(|index| format!("{index:040x}")).collect();
    let layout = GraphLayout::from_commits(
        hashes.iter().enumerate().map(|(index, hash)| {
            (
                hash.clone(),
                hashes.get(index + 1).cloned().into_iter().collect(),
            )
        }),
        false,
    )
    .unwrap();
    RepoGraph {
        repo_label: "fixture".to_string(),
        path: "fixture".to_string(),
        head: hashes.first().cloned(),
        commits: hashes
            .iter()
            .enumerate()
            .map(|(index, hash)| CommitRow {
                hash: hash.clone(),
                parents: Vec::new(),
                subject: format!("row {index}"),
                author: "Fixture".to_string(),
                date: 1_700_000_000 + index as i64,
                refs: Vec::new(),
            })
            .collect(),
        layout,
        more_commits_available: false,
        refs: Vec::new(),
    }
}

#[gpui::test]
fn resizing_window_changes_visible_row_count(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(
            "fixture".into(),
            graph_with_commits(200),
            Jobs::default(),
            window,
            cx,
        )
    });
    let graph = view.read_with(cx, |view, _| view.graph());
    cx.run_until_parked();
    let tall_rows = graph.read_with(cx, |graph, _| graph.last_render().rows);
    assert!(tall_rows > 0, "the initial frame must render rows");

    cx.simulate_resize(size(px(900.0), px(560.0)));
    cx.run_until_parked();
    let short_rows = graph.read_with(cx, |graph, _| graph.last_render().rows);
    assert!(
        short_rows < tall_rows,
        "a shorter window must show fewer rows: tall={tall_rows} short={short_rows}"
    );

    cx.simulate_resize(size(px(1280.0), px(900.0)));
    cx.run_until_parked();
    let restored_rows = graph.read_with(cx, |graph, _| graph.last_render().rows);
    assert!(
        restored_rows > short_rows,
        "a taller window must show more rows: short={short_rows} restored={restored_rows}"
    );
}

#[gpui::test]
fn end_keeps_last_row_visible_when_window_grows_past_row_cap(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded("fixture".into(), graph_with_commits(200), Jobs::default(), window, cx)
    });
    let graph = view.read_with(cx, |view, _| view.graph());
    cx.run_until_parked();
    let list = cx.debug_bounds("treering-list").unwrap();
    cx.simulate_click(point(list.origin.x + px(10.0), list.origin.y + px(12.0)), Modifiers::none());
    cx.simulate_keystrokes("end");
    cx.run_until_parked();
    for height in [1_900.0, 2_200.0] {
        cx.simulate_resize(size(px(1280.0), px(height)));
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let report = graph.read_with(cx, |graph, _| graph.last_render().clone());
        assert_eq!(report.selected, 199);
        let list = cx.debug_bounds("treering-list").unwrap();
        assert!(f32::from(list.size.height) > 64.0 * ROW_HEIGHT, "list did not grow: {:?}", list.size.height);
        assert_eq!(report.last, 200, "the current frame must contain the last row: {report:?}");
        let last = cx.debug_bounds("treering-row-199").expect("End must paint the last commit");
        assert!(last.origin.y >= list.origin.y);
        assert!(last.origin.y + last.size.height <= list.origin.y + list.size.height + px(0.5));
        assert!(report.rows <= (f32::from(list.size.height) / ROW_HEIGHT).ceil() as usize + 9);
        cx.simulate_keystrokes("home end");
        cx.run_until_parked();
        assert!(cx.debug_bounds("treering-row-199").is_some(), "End must also work from Home in a tall window");
    }
}
