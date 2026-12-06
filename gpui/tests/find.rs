//! Feature-owned integration tests for the find toolbar.
//!
//! The pure and private-helper tests live in the included find module. The
//! mounted test below uses the normal production constructor and a child
//! process started with an isolated HOME/XDG_DATA_HOME, so the one-line toolbar
//! mount can be exercised without mutating this test process's environment or
//! touching a real settings store. Preloaded headless windows deliberately do
//! not open the store (see the toolbar mount comment).

pub mod app_state {
    pub use treering::app_state::*;
}
pub mod data {
    pub use treering::data::*;
}
pub mod jobs {
    pub use treering::jobs::*;
}
pub mod widgets {
    pub use treering::widgets::*;
}
pub mod view {
    pub use treering::view::*;
}

#[path = "../src/features/find/mod.rs"]
mod find_feature;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gpui::{Modifiers, TestAppContext, point, px};
use treering::jobs::Jobs;
use treering::view::WindowView;

const MOUNTED_TEST: &str = "mounted_toolbar_shortcuts_and_settings_use_isolated_store";

fn temporary_root() -> PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    std::env::temp_dir().join(format!(
        "treering-find-mounted-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ))
}

/// Run this test only in a child process started with isolated HOME/XDG values.
/// A test process cannot safely change its environment for parallel tests, so
/// the parent becomes a launcher and the child runs the actual assertion.
fn isolated_child() -> bool {
    if std::env::var_os("TREERING_FIND_TEST_CHILD").is_some() {
        return true;
    }
    let root = temporary_root();
    let home = root.join("home");
    let data = root.join("xdg-data");
    let tmp = root.join("tmp");
    fs::create_dir_all(&home).expect("create isolated HOME");
    fs::create_dir_all(&data).expect("create isolated XDG_DATA_HOME");
    fs::create_dir_all(&tmp).expect("create isolated TMPDIR");
    let executable = std::env::current_exe().expect("current test executable");
    let output = Command::new(executable)
        .args(["--exact", MOUNTED_TEST, "--test-threads=1", "--nocapture"])
        .env("TREERING_FIND_TEST_CHILD", "1")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data)
        .env("TMPDIR", &tmp)
        .env_remove("TREERING_DATA_DIR")
        .output()
        .expect("spawn isolated find test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = fs::remove_dir_all(&root);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated find test failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    false
}

fn fixture_repo() -> (PathBuf, [String; 4]) {
    let root = temporary_root().join("repo");
    fs::create_dir_all(&root).expect("create fixture repo");
    let git = |args: &[&str], timestamp: i64| {
        let output = Command::new("git")
            .current_dir(&root)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Test Author")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
            .env("GIT_AUTHOR_DATE", format!("{timestamp} +0000"))
            .env("GIT_COMMITTER_DATE", format!("{timestamp} +0000"))
            .output()
            .expect("run fixture git");
        assert!(
            output.status.success(),
            "fixture git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let commit = |subject, timestamp| {
        git(&["commit", "-q", "--allow-empty", "-m", subject], timestamp);
        git(&["rev-parse", "HEAD"], timestamp)
    };
    git(&["init", "-q", "-b", "main"], 1_700_000_000);
    let base = commit("fixture first", 1_700_000_000);
    git(&["checkout", "-q", "-b", "side"], 1_700_000_000);
    let side = commit("side only", 1_700_000_060);
    git(&["checkout", "-q", "main"], 1_700_000_000);
    let main = commit("fixture second", 1_700_000_120);
    let head = commit("main tip", 1_700_000_180);
    (root, [base, side, main, head])
}

fn settle_status(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    for _ in 0..10_000 {
        cx.run_until_parked();
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    panic!("mounted find toolbar did not reach {selector}");
}

fn settle_graph(
    state: &gpui::Entity<treering::app_state::AppState>,
    cx: &mut gpui::VisualTestContext,
) {
    for _ in 0..10_000 {
        cx.run_until_parked();
        if state.read_with(cx, |state, _| state.graph().is_some()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
        cx.executor().advance_clock(Duration::from_millis(20));
    }
    panic!("mounted graph did not load");
}

fn selected_raw_refs(
    state: &gpui::Entity<treering::app_state::AppState>,
    cx: &gpui::VisualTestContext,
) -> Vec<Vec<u8>> {
    state.read_with(cx, |state, _| {
        // The path-only fallback carries exact raw refs in the legacy query;
        // a session-backed window carries retained ids in the v2 request.
        if let Some(branches) = state.graph_query().branches.clone() {
            return branches;
        }
        let treering::app_state::GraphSelectionRequest::Branches { ref_ids, .. } =
            state.graph_request().selection.clone()
        else {
            return Vec::new();
        };
        let Some(core) = state.core_graph() else {
            return Vec::new();
        };
        let native = state.native_refs().to_vec();
        ref_ids
            .iter()
            .filter_map(|id| {
                core.refs
                    .iter()
                    .position(|reference| &reference.ref_id == id)
                    .and_then(|index| native.get(index))
                    .map(|reference| reference.raw_name.clone())
            })
            .collect()
    })
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing {selector}"));
    cx.simulate_click(
        point(bounds.origin.x + px(4.0), bounds.origin.y + px(10.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

#[gpui::test]
fn mounted_toolbar_shortcuts_and_settings_use_isolated_store(cx: &mut TestAppContext) {
    if !isolated_child() {
        return;
    }
    let (root, [base, side, parent, head]) = fixture_repo();
    let (window_view, cx) =
        cx.add_window_view(|window, cx| WindowView::new(root.clone(), Jobs::default(), window, cx));
    let state = window_view.read_with(cx, |view, _| view.state());
    settle_graph(&state, cx);

    assert!(
        cx.debug_bounds("find-query").is_some(),
        "the one documented toolbar mount must render find"
    );
    assert!(cx.debug_bounds("treering-list").is_some());

    let selected = |cx: &gpui::VisualTestContext| {
        state.read_with(cx, |state, _| state.selected_oid().unwrap().to_owned())
    };
    assert_eq!(selected(cx), head);
    assert_eq!(
        state.read_with(cx, |state, _| state.graph().unwrap().layout.lanes),
        2
    );

    // The graph owns focus initially. Cmd/Ctrl+Up must follow the parent, not
    // let the graph's plain arrow handler move one row.
    cx.simulate_keystrokes("secondary-up");
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        Some(parent.clone()),
        "graph-focus parent shortcut must reach the loaded parent"
    );

    cx.simulate_keystrokes("secondary-f");
    cx.simulate_input("fixture");
    settle_status(cx, "find-status-1-of-2");

    // Escape clears the query and restores graph focus: a plain Up now moves
    // the graph selection instead of editing/blurring with no visible effect.
    cx.simulate_keystrokes("escape");
    assert!(cx.debug_bounds("find-status-0-of-0").is_some());
    cx.simulate_keystrokes("up");
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        Some(head.clone()),
        "Escape must restore the graph focus"
    );

    click(cx, "find-regex-off");

    // Clicking a toolbar chip must not hand keyboard focus to the query.
    cx.simulate_keystrokes("down");
    assert_eq!(
        state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
        Some(parent.clone()),
        "a toolbar chip click must leave the graph keyboard context active"
    );

    // Use the real mounted picker and GraphView's production query worker, not
    // a seeded graph or handcrafted publication. Check OIDs and the lane golden.
    // Each iteration first returns to All so a single exact branch root is
    // asserted; the multi-select accumulation is covered separately below.
    for (raw, selector, rows, selection) in [
        (
            "refs/heads/main",
            "find-branch-option-refs/heads/main",
            vec![head.as_str(), parent.as_str(), base.as_str()],
            parent.as_str(),
        ),
        (
            "refs/heads/side",
            "find-branch-option-refs/heads/side",
            vec![side.as_str(), base.as_str()],
            side.as_str(),
        ),
    ] {
        click(cx, "find-branch-toggle");
        click(cx, "find-branch-option-all");
        click(cx, "find-branch-toggle");
        click(cx, selector);
        click(cx, "find-branch-done");
        settle_graph(&state, cx);
        let selected_raw = selected_raw_refs(&state, cx);
        assert_eq!(selected_raw, vec![raw.as_bytes().to_vec()]);
        state.read_with(cx, |state, _| {
            let actual = state.graph().unwrap();
            assert_eq!(
                actual
                    .commits
                    .iter()
                    .map(|c| c.hash.as_str())
                    .collect::<Vec<_>>(),
                rows
            );
            assert_eq!(actual.layout.lanes, 1);
            assert_eq!(
                actual
                    .layout
                    .rows
                    .iter()
                    .map(|row| row.node_column)
                    .collect::<Vec<_>>(),
                vec![0; rows.len()]
            );
        });
        assert_eq!(selected(cx), selection);
    }

    // Multi-select: start from All, check main, then add side without
    // clearing. The request carries both exact branch identities and the graph
    // paints their union.
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-all");
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/heads/main");
    click(cx, "find-branch-option-refs/heads/side");
    click(cx, "find-branch-done");
    settle_graph(&state, cx);
    let both = selected_raw_refs(&state, cx);
    assert_eq!(
        both,
        vec![b"refs/heads/main".to_vec(), b"refs/heads/side".to_vec()],
        "multi-select must keep both exact branches in the request"
    );
    state.read_with(cx, |state, _| {
        let actual = state.graph().unwrap();
        let hashes: Vec<&str> = actual.commits.iter().map(|c| c.hash.as_str()).collect();
        for expected in [head.as_str(), parent.as_str(), side.as_str(), base.as_str()] {
            assert!(
                hashes.contains(&expected),
                "{expected} missing from the multi-branch graph"
            );
        }
    });

    let home = std::env::var_os("HOME").expect("child HOME");
    #[cfg(target_os = "macos")]
    let app_dir =
        Path::new(&home).join("Library/Application Support/io.github.bigtomcat6.treering");
    #[cfg(target_os = "linux")]
    let app_dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .expect("child XDG_DATA_HOME")
        .join("io.github.bigtomcat6.treering");
    let settings = app_dir.join("preferences-v1.json");
    let contents = fs::read_to_string(&settings)
        .expect("find preferences written to the one application store");
    assert!(
        contents.contains("\"regex\":true"),
        "confirmed regex option missing from {contents}"
    );

    // The earlier find-specific store is deliberately left untouched: the
    // unified preferences file above is the only authority, and this fresh
    // isolated HOME never creates the legacy directory.
    #[cfg(target_os = "macos")]
    let legacy_find_dir =
        Path::new(&home).join("Library/Application Support/io.github.bigtomcat6.treering-find");
    #[cfg(target_os = "linux")]
    let legacy_find_dir = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .expect("child XDG_DATA_HOME")
        .join("io.github.bigtomcat6.treering-find");
    assert!(
        !legacy_find_dir.exists(),
        "find must not create, migrate or read the previous find-specific store"
    );
}
