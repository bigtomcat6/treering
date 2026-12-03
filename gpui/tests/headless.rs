//! Headless acceptance for the read-only GPUI browser.
//!
//! Run with DISPLAY and WAYLAND_DISPLAY unset:
//! `env -u DISPLAY -u WAYLAND_DISPLAY cargo test --features test-support`.
//!
//! The fixture is a real on-disk Git repository with a long fork/merge history.
//! GPUI's test platform dispatches the same click, key and scroll events as a
//! window without requiring a window server.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use treering_core::git::{Budget, Runner, discover_git};
use treering::data::{discovery_environment, load_repo};
use treering::graph::{EDGE_CAP, OVERSCAN, ROW_CAP, ROW_HEIGHT};
use treering::jobs::Jobs;
use treering::view::WindowView;
use gpui::{Modifiers, ScrollDelta, ScrollWheelEvent, point, px};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TestRepo {
    root: PathBuf,
}

impl TestRepo {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "treering-headless-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("create fixture");
        let repo = Self { root };
        repo.git(&["init", "-q", "-b", "main"], None);
        repo
    }

    fn git(&self, args: &[&str], date: Option<i64>) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(&self.root)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.com");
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

    fn commit(&self, message: &str, date: i64) {
        self.git(&["commit", "-q", "--allow-empty", "-m", message], Some(date));
    }

    fn merge(&self, branch: &str, date: i64) {
        self.git(
            &["merge", "-q", "--no-ff", "-m", "merge side branch", branch],
            Some(date),
        );
    }

    fn long_history(&self) -> usize {
        let mut clock = 1_700_000_000i64;
        let mut number = 1usize;
        for i in 0..120 {
            if i > 0 && i % 10 == 0 {
                let branch = format!("side-{i}");
                self.git(&["checkout", "-q", "-b", &branch], None);
                for _ in 0..3 {
                    clock += 60;
                    self.commit(&format!("side commit {number:04}"), clock);
                    number += 1;
                }
                self.git(&["checkout", "-q", "main"], None);
                clock += 60;
                self.commit(&format!("fixture commit {number:04}"), clock);
                number += 1;
                clock += 60;
                self.merge(&branch, clock);
                number += 1;
            } else {
                clock += 60;
                self.commit(&format!("fixture commit {number:04}"), clock);
                number += 1;
            }
        }
        self.git(&["tag", "v1"], None);
        number
    }

    // Write the script through a short-lived child so this test process never
    // holds the executable's write descriptor: a concurrent fork inherits it
    // until that child execs, and execve then fails with ETXTBSY (see #24,
    // #30). Mirrors TestRepo::executable / executable_mode in core's tests.
    fn executable(&self, path: &Path, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;

        assert!(path.starts_with(&self.root), "fixture executable outside its root");
        // The child reads a regular file, never a pipe: macOS creates pipes
        // with a non-atomic CLOEXEC fcntl, so a concurrent fork can inherit
        // the write end and keep `cat` waiting for EOF after its exec.
        let input = path.with_extension("fixture-input");
        let errors = path.with_extension("fixture-errors");
        std::fs::write(&input, body).unwrap();
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg("if [ -p /dev/stdin ]; then echo 'fixture stdin must be a regular file, not a pipe' >&2; exit 1; fi\n/bin/cat > \"$1\"")
            .arg("fixture-executable")
            .arg(path)
            .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&errors).unwrap()))
            .status()
            .unwrap();
        let stderr = std::fs::read(&errors).unwrap_or_default();
        std::fs::remove_file(&input).unwrap();
        std::fs::remove_file(&errors).unwrap();
        assert!(
            status.success(),
            "fixture executable writer failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for TestRepo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn click_row(
    cx: &mut gpui::VisualTestContext,
    list: gpui::Bounds<gpui::Pixels>,
    row: usize,
    offset: f32,
) {
    let position = point(
        list.origin.x + px(300.0),
        list.origin.y + px(row as f32 * ROW_HEIGHT + ROW_HEIGHT / 2.0 - offset),
    );
    cx.simulate_click(position, Modifiers::none());
    cx.run_until_parked();
}

fn wheel(cx: &mut gpui::VisualTestContext, list: gpui::Bounds<gpui::Pixels>, dy: f32) {
    cx.simulate_event(ScrollWheelEvent {
        position: point(list.origin.x + px(300.0), list.origin.y + px(200.0)),
        delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
        modifiers: Modifiers::none(),
        touch_phase: Default::default(),
    });
    cx.run_until_parked();
}

#[gpui::test]
fn real_fixture_renders_bounded_rows_and_dispatches_input(cx: &mut gpui::TestAppContext) {
    let repo = TestRepo::new();
    let count = repo.long_history();
    assert!(count > 120, "fixture must be long enough to scroll: {count}");

    let graph = load_repo(&repo.root, 500).expect("load real fixture");
    let total = graph.commits.len();
    assert!(total > 120, "loaded {total} commits");
    assert!(total <= 500);
    assert!(graph.layout.lanes >= 2, "fixture must have multiple lanes, got {}", graph.layout.lanes);
    assert!(
        graph.commits.iter().any(|row| row.parents.len() > 1),
        "fixture must contain a merge commit"
    );

    let (window_view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(repo.root.clone(), graph, Jobs::default(), window, cx)
    });
    let graph_view = window_view.read_with(cx, |view, _| view.graph());

    let first_report = graph_view.read_with(cx, |view, _| view.last_render().clone());
    assert_eq!(first_report.total_rows, total);
    assert_eq!(first_report.first, 0, "initial window starts at row 0");
    assert!(first_report.rows > 0, "at least one row must be materialised");
    assert!(
        first_report.rows <= ROW_CAP,
        "drawn row cap exceeded: {} > {ROW_CAP}",
        first_report.rows
    );
    assert!(
        first_report.rows < total,
        "virtualisation must not materialise all {total} rows ({})",
        first_report.rows
    );
    assert_eq!(
        first_report.row_texts.len(),
        first_report.rows,
        "the report must contain the actual rendered row texts"
    );
    assert!(
        first_report.row_texts.iter().any(|text| text.contains("fixture commit")
            || text.contains("side commit")
            || text.contains("merge side branch")),
        "rendered text must come from the real fixture: {:?}",
        first_report.row_texts.first()
    );
    assert!(
        first_report.row_texts.iter().all(|text| text.contains("Fixture")),
        "every rendered row text must include the real author"
    );
    assert!(
        first_report.row_texts.iter().all(|text| text.contains("2023-")),
        "every rendered row text must include the real commit date"
    );
    assert!(
        first_report.row_texts.iter().any(|text| text.contains("v1")),
        "the tag on HEAD must render as a ref label"
    );
    assert!(first_report.node_dots > 0, "graph nodes must be materialised");
    assert!(
        first_report.edge_paths > 0,
        "graph edges must be materialised for a multi-lane fixture"
    );
    assert!(first_report.edge_paths <= EDGE_CAP);
    let bounded_window =
        (graph_view.read_with(cx, |view, _| view.list_height()) / ROW_HEIGHT)
        .ceil() as usize
        + 2 * OVERSCAN as usize;
    assert!(
        first_report.rows <= bounded_window,
        "visible rows must stay within the viewport plus bounded overscan: {} > {bounded_window}",
        first_report.rows
    );

    let list = cx
        .debug_bounds("treering-list")
        .expect("virtual list must be drawn and queryable");

    // Real synthetic click at row 7.
    click_row(cx, list, 7, 0.0);
    assert_eq!(graph_view.read_with(cx, |view, _| view.selected()), 7);

    // Native wheel: negative Y is downward. Headless dispatch of the native sign.
    wheel(cx, list, -120.0);
    let offset_after_down = graph_view.read_with(cx, |view, _| view.offset());
    assert!(
        (offset_after_down - 120.0).abs() < 0.5,
        "negative wheel Y must scroll down: offset={offset_after_down}"
    );
    wheel(cx, list, 60.0);
    let offset_after_up = graph_view.read_with(cx, |view, _| view.offset());
    assert!(
        (offset_after_up - 60.0).abs() < 0.5,
        "positive wheel Y must scroll up: offset={offset_after_up}"
    );

    // Wheel followed by a click must use the freshly rendered row IDs.
    click_row(cx, list, 9, offset_after_up);
    assert_eq!(graph_view.read_with(cx, |view, _| view.selected()), 9);

    // Real key dispatch through the focused root.
    cx.simulate_keystrokes("down down up");
    cx.run_until_parked();
    assert_eq!(graph_view.read_with(cx, |view, _| view.selected()), 10);

    // Selection must scroll into view; a long fixture makes this observable.
    let before_offset = graph_view.read_with(cx, |view, _| view.offset());
    let downs = vec!["down"; 40].join(" ");
    cx.simulate_keystrokes(&downs);
    cx.run_until_parked();
    let selected = graph_view.read_with(cx, |view, _| view.selected());
    let after_offset = graph_view.read_with(cx, |view, _| view.offset());
    assert_eq!(selected, 50);
    assert!(
        after_offset > before_offset,
        "arrow navigation must scroll the selection into view: {before_offset} -> {after_offset}"
    );

    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(graph_view.read_with(cx, |view, _| view.selected()), 49);

    let scrolled = graph_view.read_with(cx, |view, _| view.last_render().clone());
    assert!(scrolled.first > 0, "scrolled window must start after row 0");
    assert!(scrolled.rows > 0 && scrolled.rows <= ROW_CAP);
    assert!(scrolled.total_rows == total);
    assert_eq!(scrolled.row_texts.len(), scrolled.rows);
    assert!(
        scrolled.row_texts != first_report.row_texts,
        "the materialised row texts must change after scrolling"
    );
    assert!(
        scrolled.row_texts.iter().all(|text| text.contains("Fixture")),
        "scrolled row texts still come from the fixture"
    );
}

#[test]
fn linked_worktree_never_probes_path_git() {
    const FIXTURE: &str = "TREERING_TEST_LINKED_WORKTREE";
    if let Some(path) = std::env::var_os(FIXTURE) {
        let path = Path::new(&path);
        let mut environment = discovery_environment(path).unwrap();
        // Simulate no usable fixed install, without modifying system files.
        for executable in ["/usr/bin/git", "/opt/homebrew/bin/git", "/usr/local/bin/git"] {
            if let Ok(canonical) = std::fs::canonicalize(executable) {
                environment.excluded.push(canonical);
            }
        }
        assert!(discover_git(&Runner::new(), &environment, &Budget::rpc()).is_err());
        let loaded = load_repo(path, 50).expect("fixed Git must load the linked worktree");
        assert_eq!(loaded.commits.len(), 1);
        return;
    }

    let repo = TestRepo::new();
    repo.commit("linked worktree fixture", 1_700_000_000);
    let fixture = TestRepo::new();
    let linked = fixture.root.join("linked");
    repo.git(&["worktree", "add", "--detach", linked.to_str().unwrap()], None);

    let common_dir = repo.root.join(".git");
    let private_dir = common_dir.join("worktrees/linked");
    let mut aliases = Vec::new();
    let mut sentinels = Vec::new();
    for (name, domain) in [("common", common_dir), ("private", private_dir)] {
        let bin = domain.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let fake = bin.join("git");
        repo.executable(&fake, b"#!/bin/sh\n: > \"$0.ran\"\nexit 1\n");
        sentinels.push(bin.join("git.ran"));
        let alias = fixture.root.join(name);
        std::os::unix::fs::symlink(&bin, &alias).unwrap();
        aliases.push(alias);
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "linked_worktree_never_probes_path_git"])
        .env(FIXTURE, &linked)
        .env("PATH", std::env::join_paths(aliases).unwrap())
        .output()
        .unwrap();
    assert!(
        sentinels.iter().all(|sentinel| !sentinel.exists()),
        "Git discovery probed an executable in linked worktree metadata"
    );
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stdout));
}
