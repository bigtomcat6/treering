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

use app_state::AppState;
use gpui::{AppContext, TestAppContext, px, size};
use jobs::Jobs;
use treering::data::{CommitRow, GraphLayout, RepoGraph};
use treering::graph::{GraphView, LIST_HEIGHT};
use view::WindowView;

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
