//! Window composition only: shared state, mount registration, and the
//! toolbar/sidebar/graph/detail/overlay layout. The commit graph lives in
//! [`crate::graph`]; feature panels live in their own directories.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AnyView, App, Context, Entity, IntoElement, Render, Window, deferred, div, prelude::*, px, rgb};

use crate::app_state::AppState;
use crate::data::RepoGraph;
use crate::graph::{FOOTER_HEIGHT, GraphView, HEADER_HEIGHT, ROW_HEIGHT};
use crate::jobs::Jobs;
use crate::mounts::Mounts;
use crate::perf_trace;

pub const WINDOW_TITLE: &str = "TreeRing";
pub const WINDOW_WIDTH: f32 = 1280.0;
pub const WINDOW_HEIGHT: f32 = 760.0;
pub const WINDOW_MIN_WIDTH: f32 = 900.0;
pub const WINDOW_MIN_HEIGHT: f32 = 560.0;

/// Height an occupied toolbar reserves from the graph list.
pub const TOOLBAR_HEIGHT: f32 = 36.0;
const SIDEBAR_WIDTH: f32 = 240.0;
const DETAIL_WIDTH: f32 = 320.0;

const APP_BG: u32 = 0x17191c;
const TEXT: u32 = 0xe5e7eb;

pub struct WindowView {
    state: Entity<AppState>,
    graph: Entity<GraphView>,
    jobs: Jobs,
    sidebar: Option<AnyView>,
    detail: Option<AnyView>,
    toolbar: Option<AnyView>,
    overlay: Option<AnyView>,
}

impl WindowView {
    /// Create a window around a repository that has not been read yet. This
    /// constructor is for feature-level tests; production startup uses
    /// [`WindowView::new_launch`], which owns project-list autoload.
    pub fn new(path: PathBuf, jobs: Jobs, window: &mut Window, cx: &mut App) -> Self {
        let state = cx.new(|cx| AppState::new_window(path, false, jobs.clone(), cx));
        Self::assemble(state, jobs, window, cx)
    }

    /// Create a window before a repository is selected. `startup` is the
    /// optional command-line project folder, never a repository to load until
    /// discovery confirms the folder itself is a repository root.
    pub fn new_launch(
        startup: Option<PathBuf>,
        jobs: Jobs,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| AppState::new_launch(startup, jobs.clone(), cx));
        Self::assemble(state, jobs, window, cx)
    }

    /// Seed a window with already-loaded data. Headless tests use this path so
    /// they never launch Git; it publishes through the same [`AppState`].
    pub fn new_loaded(
        path: PathBuf,
        graph: RepoGraph,
        jobs: Jobs,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        perf_trace::content_ready(graph.commits.len());
        let state = cx.new(|cx| {
            let mut state = AppState::new_window(path, false, jobs.clone(), cx);
            let revision = state.graph_revision();
            state.publish_graph(revision, Arc::new(graph), cx);
            state
        });
        Self::assemble(state, jobs, window, cx)
    }

    fn assemble(state: Entity<AppState>, jobs: Jobs, window: &mut Window, cx: &mut App) -> Self {
        let mounts = Mounts::build(state.clone(), window, cx);
        let viewport_height = f32::from(window.viewport_size().height);
        let toolbar_height = if mounts.toolbar.is_some() {
            TOOLBAR_HEIGHT
        } else {
            0.0
        };
        let list_height =
            (viewport_height - toolbar_height - HEADER_HEIGHT - FOOTER_HEIGHT).max(ROW_HEIGHT);
        let graph = cx.new(|cx| GraphView::for_state(state.clone(), list_height, window, cx));
        Self {
            state,
            graph,
            jobs,
            sidebar: mounts.sidebar,
            detail: mounts.detail,
            toolbar: mounts.toolbar,
            overlay: mounts.overlay,
        }
    }

    pub fn state(&self) -> Entity<AppState> {
        self.state.clone()
    }

    pub fn graph(&self) -> Entity<GraphView> {
        self.graph.clone()
    }

    pub fn jobs(&self) -> Jobs {
        self.jobs.clone()
    }
}

impl Render for WindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toolbar_height = if self.toolbar.is_some() {
            TOOLBAR_HEIGHT
        } else {
            0.0
        };
        let available = (f32::from(window.viewport_size().height) - toolbar_height).max(0.0);
        self.graph
            .update(cx, |graph, _| graph.set_available_height(available));

        let mut root = div()
            .id("treering-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(APP_BG))
            .text_color(rgb(TEXT));

        if let Some(toolbar) = &self.toolbar {
            root = root.child(
                div()
                    .h(px(TOOLBAR_HEIGHT))
                    .w_full()
                    .flex_shrink_0()
                    .child(toolbar.clone()),
            );
        }

        let mut content = div().flex_1().min_h_0().flex().flex_row();
        if let Some(sidebar) = &self.sidebar {
            content = content.child(
                div()
                    .w(px(SIDEBAR_WIDTH))
                    .h_full()
                    .flex_shrink_0()
                    .child(sidebar.clone()),
            );
        }
        content = content.child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(self.graph.clone()),
        );
        if let Some(detail) = &self.detail {
            content = content.child(
                div()
                    .w(px(DETAIL_WIDTH))
                    .h_full()
                    .flex_shrink_0()
                    .child(detail.clone()),
            );
        }
        root = root.child(content);

        if let Some(overlay) = &self.overlay {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .child(deferred(overlay.clone()).with_priority(1)),
            );
        }

        root
    }
}
