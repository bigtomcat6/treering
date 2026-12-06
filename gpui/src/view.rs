//! Window composition only: shared state, mount registration, and the
//! toolbar/sidebar/graph/detail/overlay layout. The commit graph lives in
//! [`crate::graph`]; feature panels live in their own directories.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AnyView, App, Context, Entity, IntoElement, Render, SharedString, Window, deferred, div, prelude::*, px, rgb};

use crate::app_state::AppState;
use crate::data::RepoGraph;
use crate::graph::{FOOTER_HEIGHT, GraphView, HEADER_HEIGHT, ROW_HEIGHT};
use crate::jobs::{JobSlot, Jobs};
use crate::mounts::Mounts;
use crate::perf_trace;
use crate::session::{self, CoreSession};

pub const WINDOW_TITLE: &str = "TreeRing";
pub const WINDOW_WIDTH: f32 = 1280.0;
pub const WINDOW_HEIGHT: f32 = 760.0;
pub const WINDOW_MIN_WIDTH: f32 = 900.0;
pub const WINDOW_MIN_HEIGHT: f32 = 560.0;

/// Height an occupied toolbar reserves from the graph list.
pub const TOOLBAR_HEIGHT: f32 = 36.0;
const SIDEBAR_WIDTH: f32 = 240.0;
const DETAIL_WIDTH: f32 = 320.0;
const STATUS_HEIGHT: f32 = 22.0;

const APP_BG: u32 = 0x17191c;
const TEXT: u32 = 0xe5e7eb;

pub struct WindowView {
    state: Entity<AppState>,
    graph: Entity<GraphView>,
    jobs: Jobs,
    sidebar: Option<AnyView>,
    detail: Option<AnyView>,
    toolbar: Option<AnyView>,
    overlays: Vec<AnyView>,
    startup_slot: JobSlot,
    mount_pending: bool,
    state_observer: Option<gpui::Subscription>,
}

impl WindowView {
    /// Create a window around a repository that has not been read yet. This
    /// constructor is for feature-level tests; production startup uses
    /// [`WindowView::new_launch`], which owns project-list autoload.
    pub fn new(path: PathBuf, jobs: Jobs, window: &mut Window, cx: &mut App) -> Self {
        let (state, session_error) = match session::install(CoreSession::open) {
            Ok(session) => {
                session.install_user_env();
                session.install_askpass();
                let state = cx.new(|cx| {
                    AppState::new_launch_with_session(None, session, jobs.clone(), cx)
                });
                state.update(cx, |state, cx| {
                    state.open_repo(path, cx);
                });
                (state, None)
            }
            Err(error) => (cx.new(|cx| AppState::new_window(path, false, jobs.clone(), cx)), Some(error)),
        };
        if let Some(error) = session_error {
            state.update(cx, |state, cx| {
                state.mark_session_unavailable(error.message().to_string(), cx)
            });
        }
        Self::assemble(state, jobs, window, cx)
    }

    /// Create a window before a repository is selected. `startup` is the
    /// optional command-line project folder, never a repository to load until
    /// discovery confirms the folder itself is a repository root.
    pub fn new_launch(
        startup: Option<PathBuf>,
        jobs: Jobs,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if let Some(session) = session::installed() {
            return Self::new_launch_with_session(startup, session, jobs, window, cx);
        }
        Self::launch_on_worker(startup, jobs, window, cx, || {
            let session = CoreSession::open()?;
            session.install_user_env();
            session.install_askpass();
            Ok(session)
        })
    }

    fn launch_on_worker(
        startup: Option<PathBuf>, jobs: Jobs, window: &mut Window, cx: &mut Context<Self>,
        load: impl FnOnce() -> Result<Arc<CoreSession>, session::SessionError> + Send + 'static,
    ) -> Self {
        let state = cx.new(|cx| AppState::new_launch(None, jobs.clone(), cx));
        let mut view = Self::compose(state, jobs.clone(), None, window, cx);
        let state_jobs = jobs.clone();
        view.startup_slot.start(&jobs, cx, move |_| load(), move |view, result, cx| {
            let result = match result {
                Ok(Ok(session)) => session::install(|| Ok(session)).map_err(|error| error.message().to_string()),
                Ok(Err(error)) => Err(error.message().to_string()),
                Err(error) => Err(format!("Unable to start TreeRing: {error:?}")),
            };
            view.state.update(cx, |state, cx| {
                match result {
                    Ok(session) => *state = AppState::new_launch_with_session(startup, session, state_jobs, cx),
                    Err(error) => state.mark_session_unavailable(error, cx),
                }
                cx.notify();
            });
            view.mount_pending = true;
            cx.notify();
        });
        view
    }

    /// Production launch with an explicitly owned session. Tests use this to
    /// keep the one service and its writer lock inside a temporary data
    /// directory.
    pub fn new_launch_with_session(
        startup: Option<PathBuf>,
        session: std::sync::Arc<CoreSession>,
        jobs: Jobs,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        let state = cx.new(|cx| {
            AppState::new_launch_with_session(startup, session, jobs.clone(), cx)
        });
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
        Self::compose(state, jobs, Some(mounts), window, cx)
    }

    fn compose(state: Entity<AppState>, jobs: Jobs, mounts: Option<Mounts>, window: &mut Window, cx: &mut App) -> Self {
        let mounts = mounts.unwrap_or(Mounts {
            sidebar: None,
            detail: None,
            toolbar: None,
            overlays: Vec::new(),
        });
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
            overlays: mounts.overlays,
            startup_slot: JobSlot::default(),
            mount_pending: false,
            state_observer: None,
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
        // The status footer and its Retry action live in this window view, so a
        // state notification (new status, cleared refresh failure) must repaint
        // the window, not only the graph child.
        if self.state_observer.is_none() {
            self.state_observer = Some(cx.observe(&self.state, |_, _, cx| cx.notify()));
        }
        if std::mem::take(&mut self.mount_pending) {
            let mounts = Mounts::build(self.state.clone(), window, cx);
            self.sidebar = mounts.sidebar;
            self.detail = mounts.detail;
            self.toolbar = mounts.toolbar;
            self.overlays = mounts.overlays;
        }
        let toolbar_height = if self.toolbar.is_some() {
            TOOLBAR_HEIGHT
        } else {
            0.0
        };
        let status = self.state.read_with(cx, |state, _| state.status().cloned());
        let status_height = if status.is_some() { STATUS_HEIGHT } else { 0.0 };
        let available = (f32::from(window.viewport_size().height) - toolbar_height - status_height)
            .max(0.0);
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

        if let Some(status) = status {
            let colour = match status.tone {
                crate::app_state::StatusTone::Info => rgb(0x9ca3af),
                crate::app_state::StatusTone::Success => rgb(0x6ee7b7),
                crate::app_state::StatusTone::Error => rgb(0xfca5a5),
            };
            let retry = self
                .state
                .read_with(cx, |state, _| state.can_retry_refresh());
            let state = self.state.clone();
            let mut line = div()
                .id("treering-status-line")
                .debug_selector(|| "treering-status-line".to_string())
                .h(px(STATUS_HEIGHT))
                .w_full()
                .flex_shrink_0()
                .px_3()
                .flex()
                .items_center()
                .gap_3()
                .bg(rgb(0x1e2126))
                .text_color(colour)
                .text_xs()
                .child(SharedString::from(status.text));
            if retry {
                line = line.child(
                    div()
                        .id("treering-status-retry")
                        .debug_selector(|| "treering-status-retry".to_string())
                        .flex_shrink_0()
                        .cursor_pointer()
                        .text_color(rgb(0x93c5fd))
                        .child("Retry")
                        .on_click(cx.listener(move |_view, _: &gpui::ClickEvent, _window, cx| {
                            state.update(cx, |state, cx| state.retry_refresh_action(cx));
                        })),
                );
            }
            root = root.child(line);
        }

        // Every overlay paints inside its own absolute full-window layer. The
        // registered order is explicit stacking: each entry gets a higher
        // deferred priority than the previous one, so later overlays paint
        // on top of earlier ones. Closed overlays render nothing and their
        // wrapper carries no hitbox, so they take no input or focus.
        for (index, overlay) in self.overlays.iter().enumerate() {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .child(deferred(overlay.clone()).with_priority(index + 1)),
            );
        }

        root
    }
}
