//! The commit graph view. It owns scrolling, focus, loading/error presentation
//! and bounded painting, and reads/writes selection only through `AppState`.
//!
//! T6 integration (landed):
//!   * `start_load(revision)` calls `AppState::begin_graph_load(revision)` and
//!     starts a worker only when it returns `Some(count)`. That count is the
//!     `LoadGraphRequest::Load` count, so a refresh retains the requested count.
//!   * On a current terminal success the view publishes through
//!     `publish_session_graph`/`publish_graph`; T6 clears its claim and settles
//!     one deferred notification. The observer adopts a changed graph `Arc` even
//!     at the same revision so a matching-prefix append preserves the rows.
//!   * On a current failure it calls `AppState::fail_graph_load(revision,
//!     reason, cx)`. `true` keeps the visible page and presents the failure as
//!     the retry row; `false` falls back to `LoadState::Failed`.
//!   * `finish_action(repo_epoch, refresh_needed, cx)` is owned by
//!     AppState/actions and is never called from `graph/**`; when it triggers a
//!     refresh revision, the same-repository retention path below handles it.
//!   * `emit_row_context(revision, RowTarget, raw_ref, position)` and exact
//!     retained synthetic-target membership in `select_target` are the shared
//!     contract; stash and uncommitted rows use them instead of a commit id.

mod render;
pub mod rows;

use std::sync::Arc;

use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, Point, Render, ScrollDelta, ScrollWheelEvent, Window, div, prelude::*,
    rgb,
};
use treering_core::exec::CancelToken;
use treering_core::git::NativeRef;
use treering_core::types::{
    EffectiveSelection, GetRepoStateRequest, GraphOptions, GraphResult, LoadGraphRequest,
    RepoViewSaveHandle, SavedBranchFilter, SavedFilterMode, SavedRepoView,
    ViewColumnWidths, Warning,
};

use crate::app_state::{AppState, RowTarget};
use crate::data::{
    DEFAULT_COMMIT_LIMIT, GraphQuery, LoadedGraph, RepoGraph, load_query_cancellable,
    repo_graph_from_result,
};
use crate::jobs::{JobError, JobSlot};
use crate::perf_trace;
use render::{
    centered_body, column_header_strip, column_strip_width, footer_view, header_view, render_ready,
};
use rows::{
    DisplayRow, PagingRow, RowOptions, extends_prefix, paging_row, plan_rows, should_auto_load,
};

pub const ROW_HEIGHT: f32 = 24.0;
/// The graph list height with no occupied toolbar. Window layout may shrink it
/// by exactly the occupied toolbar height.
pub const LIST_HEIGHT: f32 = 680.0;
pub const HEADER_HEIGHT: f32 = 52.0;
pub const FOOTER_HEIGHT: f32 = 28.0;
pub const OVERSCAN: f64 = 4.0;
/// Row budget before accounting for viewports that need more visible rows.
pub const ROW_CAP: usize = 64;
/// Hard cap on painted graph paths in one frame.
pub const EDGE_CAP: usize = 1024;
/// The graph gutter shows at most this many lanes; later lanes are clipped.
pub const MAX_VISIBLE_LANES: usize = 14;

pub(crate) const GRID_OFFSET_X: f32 = 12.0;
pub(crate) const ROW_STEP: f32 = 16.0;
pub(crate) const NODE_SIZE: f32 = 7.0;

/// Fixed-row viewport span: `[first, last)` in display order, clamped to the
/// total and padded by up to `OVERSCAN` rows on both sides.
pub(crate) fn visible_row_span(offset: f32, list_height: f32, total: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let offset = offset.max(0.0);
    let first_visible = (offset / ROW_HEIGHT).floor() as usize;
    let last_visible = ((offset + list_height.max(0.0)) / ROW_HEIGHT).ceil() as usize;
    let overscan = OVERSCAN as usize;
    let first = first_visible.saturating_sub(overscan).min(total);
    // The normal budget may trim overscan, but never a row in the viewport.
    let budget_end = (first + ROW_CAP).max(last_visible);
    let last = last_visible
        .saturating_add(overscan)
        .min(total)
        .min(budget_end)
        .max(first);
    (first, last)
}

pub(crate) const APP_BG: u32 = 0x17191c;
pub(crate) const PANEL_BG: u32 = 0x1e2126;
pub(crate) const LIST_BG: u32 = 0x141619;
pub(crate) const SELECTED_BG: u32 = 0x2b3037;
pub(crate) const TEXT: u32 = 0xe5e7eb;
pub(crate) const DIM: u32 = 0x9ca3af;
pub(crate) const ERROR: u32 = 0xfca5a5;
pub(crate) const ACCENT: u32 = 0x60a5fa;

/// Painter-owned lane palette shared by edge paths and node dots. The hues
/// alternate cool and warm, are deliberately independent of historical Git
/// Graph settings, and keep at least ~7:1 contrast on `LIST_BG` (0x141619).
pub(crate) const LANE_COLOURS: [u32; 8] = [
    0x6cb6ff, 0xff8fab, 0x74d99f, 0xe6b450, 0xb48cff, 0xff7a5c, 0x45d6e0, 0xd0d45f,
];

type GraphLoader = Arc<
    dyn Fn(&std::path::Path, &GraphQuery, CancelToken) -> Result<RepoGraph, String> + Send + Sync,
>;

#[derive(Clone, Debug)]
pub struct RenderReport {
    pub frame: u64,
    pub total_rows: usize,
    pub first: usize,
    pub last: usize,
    pub rows: usize,
    pub offset: f32,
    pub selected: usize,
    pub row_texts: Vec<String>,
    pub edge_paths: usize,
    pub node_dots: usize,
    /// Rows drawn with the muted treatment in this frame.
    pub muted_rows: usize,
    /// Stash and uncommitted rows materialised in this frame.
    pub stash_rows: usize,
    pub uncommitted_rows: usize,
    /// The end-of-list paging row, when one is drawn.
    pub paging: Option<String>,
    pub columns: ColumnWidths,
}

impl Default for RenderReport {
    fn default() -> Self {
        Self {
            frame: 0,
            total_rows: 0,
            first: 0,
            last: 0,
            rows: 0,
            offset: 0.0,
            selected: 0,
            row_texts: Vec::new(),
            edge_paths: 0,
            node_dots: 0,
            muted_rows: 0,
            stash_rows: 0,
            uncommitted_rows: 0,
            paging: None,
            columns: ColumnWidths::default(),
        }
    }
}

fn row_options(
    preferences: &treering_core::types::Preferences,
    options: &GraphOptions,
) -> RowOptions {
    RowOptions {
        show_stashes: options.show_stashes,
        show_uncommitted: preferences.graph.show_uncommitted,
        mute_merge_commits: preferences.rows.mute_merge_commits,
        mute_non_ancestors: preferences.rows.mute_non_ancestors,
    }
}

enum LoadState {
    Loading { path: String },
    Ready(Arc<RepoGraph>),
    Failed { path: String, error: String },
    Empty { message: String, is_error: bool },
}

/// One first-read restoration returned by the claimed session worker. A toolbar
/// edit or refresh can move the graph revision while the store read is in
/// flight, so the view keeps the page that produced its claimed count and
/// adopts the restore for the live revision rather than discarding it.
struct RestoredView {
    view: SavedRepoView,
    handle: Option<RepoViewSaveHandle>,
    warnings: Vec<Warning>,
}

/// A graph read claimed while the repository view restore was still pending.
/// The read starts only after that restore settles; the count belongs to the
/// exact live revision so an intervening edit cannot consume it.
#[derive(Clone, Copy)]
struct RestoreWait {
    revision: u64,
    repo_epoch: u64,
    count: usize,
}

fn effective_filter(result: &GraphResult, refs: &[NativeRef]) -> SavedBranchFilter {
    match &result.selection {
        EffectiveSelection::All => SavedBranchFilter::default(),
        EffectiveSelection::Head => SavedBranchFilter {
            mode: SavedFilterMode::Head,
            ..SavedBranchFilter::default()
        },
        EffectiveSelection::Branches { ref_ids, globs } => {
            let mut raw = Vec::new();
            for id in ref_ids {
                if let Some((_, native)) = result
                    .refs
                    .iter()
                    .zip(refs)
                    .find(|(reference, _)| &reference.ref_id == id)
                {
                    raw.push(native.raw_name.clone());
                }
            }
            if raw.is_empty() && globs.is_empty() {
                SavedBranchFilter::default()
            } else {
                SavedBranchFilter {
                    mode: SavedFilterMode::Branches,
                    refs: raw,
                    globs: globs.clone(),
                }
            }
        }
    }
}

/// Widths of the right-aligned author, date and hash columns. They live in the
/// graph view only; per-repository persistence is a later task.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColumnWidths {
    pub author: f32,
    pub date: f32,
    pub hash: f32,
}

impl Default for ColumnWidths {
    fn default() -> Self {
        Self {
            author: 150.0,
            date: 118.0,
            hash: 90.0,
        }
    }
}

fn columns_from_saved(widths: ViewColumnWidths) -> ColumnWidths {
    let width = |value: u16| f32::from(value);
    ColumnWidths {
        author: width(widths.author),
        date: width(widths.date),
        hash: width(widths.hash),
    }
}

fn saved_columns(columns: ColumnWidths) -> ViewColumnWidths {
    let width = |value: f32| {
        value.round().clamp(ColumnWidths::MIN, ColumnWidths::MAX) as u16
    };
    ViewColumnWidths {
        author: width(columns.author),
        date: width(columns.date),
        hash: width(columns.hash),
    }
}

impl ColumnWidths {
    pub const MIN: f32 = 60.0;
    pub const MAX: f32 = 400.0;

    fn of(&self, column: Column) -> f32 {
        match column {
            Column::Author => self.author,
            Column::Date => self.date,
            Column::Hash => self.hash,
        }
    }

    fn set(&mut self, column: Column, width: f32) {
        let width = width.clamp(Self::MIN, Self::MAX);
        match column {
            Column::Author => self.author = width,
            Column::Date => self.date = width,
            Column::Hash => self.hash = width,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Column {
    Author,
    Date,
    Hash,
}

struct ColumnDrag {
    column: Column,
    start_x: f32,
    start_width: f32,
    /// The repository epoch the drag started in. A drag that outlives a
    /// switch must not enqueue column widths for the new repository.
    repo_epoch: u64,
}

pub struct GraphView {
    app: Entity<AppState>,
    state: LoadState,
    focus: FocusHandle,
    offset: f32,
    /// Derived from `AppState`; never a second selected identity.
    selected: usize,
    /// The ordered rows drawn for the current snapshot: commits, stash rows,
    /// one uncommitted row and (separately) the paging row.
    rows: Vec<DisplayRow>,
    row_options: RowOptions,
    auto_load: bool,
    more_error: Option<(String, usize)>,
    more_pending: bool,
    more_start_rows: usize,
    was_loading_more: bool,
    more_available: bool,
    loading_more: bool,
    limit_reached: bool,
    session_present: bool,
    auto_load_scheduled: bool,
    columns: ColumnWidths,
    drag: Option<ColumnDrag>,
    last_render: RenderReport,
    frame_count: u64,
    trace_frames: bool,
    load: JobSlot,
    /// The first-read view restore runs in its own claimed slot so an
    /// externally published page can never overlap the store read. The graph
    /// read still starts only after this restore settles and still exactly once.
    view_restore: JobSlot,
    /// A claimed read waiting for the in-flight restore. A toolbar edit or a
    /// refresh bumps the revision, claims a new read, and parks it here until
    /// the same repository epoch's restore adopts its view.
    restore_wait: Option<RestoreWait>,
    list_height: f32,
    graph_revision: u64,
    /// The repository binding this local page belongs to. A Ready page must
    /// never be retained across a different repo epoch.
    repo_epoch: u64,
    selection_epoch: u64,
    display_epoch: u64,
    preferences_epoch: u64,
    load_generation: u64,
    /// The exact snapshot and row inputs that produced `rows`. A state event
    /// that leaves these unchanged must not rebuild the row plan.
    planned_graph: Option<Arc<RepoGraph>>,
    planned_core: Option<Arc<GraphResult>>,
    planned_options: RowOptions,
    /// Deterministic witness for tests: how many times the row plan was built.
    row_plan_epoch: u64,
    loader: GraphLoader,
    _state_observer: Option<gpui::Subscription>,
}

impl GraphView {
    /// Create the graph entity for one window. A preloaded `AppState` snapshot
    /// is adopted without launching Git; otherwise the initial query starts here.
    pub fn for_state(
        state: Entity<AppState>,
        list_height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::for_state_with_loader(
            state,
            list_height,
            window,
            cx,
            Arc::new(|path, query, cancel| {
                load_query_cancellable(path, query, DEFAULT_COMMIT_LIMIT, cancel)
            }),
        )
    }

    fn for_state_with_loader(
        state: Entity<AppState>,
        list_height: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
        loader: GraphLoader,
    ) -> Self {
        let focus = cx.focus_handle();
        focus.focus(window);
        let has_repo = state.read_with(cx, |state, _| state.has_repo());
        let path = state.read_with(cx, |state, _| state.requested_path().display().to_string());
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        let selection_epoch = state.read_with(cx, |state, _| state.selection_epoch());
        let display_epoch = state.read_with(cx, |state, _| state.display_epoch());
        let preferences = state.read_with(cx, |state, _| state.preferences());
        let effective_options = state.read_with(cx, |state, _| state.effective_graph_options());
        let mut view = Self {
            app: state.clone(),
            state: if has_repo {
                LoadState::Loading { path }
            } else {
                LoadState::Empty {
                    message: "Select a repository in the sidebar".to_string(),
                    is_error: false,
                }
            },
            focus,
            offset: 0.0,
            selected: 0,
            rows: Vec::new(),
            row_options: row_options(&preferences, &effective_options),
            auto_load: preferences.paging.auto_load,
            more_error: None,
            more_pending: false,
            more_start_rows: 0,
            was_loading_more: false,
            more_available: false,
            loading_more: false,
            limit_reached: false,
            session_present: false,
            auto_load_scheduled: false,
            columns: ColumnWidths::default(),
            drag: None,
            last_render: RenderReport::default(),
            frame_count: 0,
            trace_frames: perf_trace::enabled(),
            load: JobSlot::default(),
            view_restore: JobSlot::default(),
            restore_wait: None,
            list_height,
            graph_revision: revision,
            selection_epoch,
            display_epoch,
            preferences_epoch: state.read_with(cx, |state, _| state.preferences_epoch()),
            load_generation: 0,
            planned_graph: None,
            planned_core: None,
            planned_options: row_options(&preferences, &effective_options),
            row_plan_epoch: 0,
            loader,
            repo_epoch: state.read_with(cx, |state, _| state.repo_epoch()),
            _state_observer: None,
        };
        view._state_observer = Some(cx.observe(&state, |view, state, cx| {
            view.sync_from_state(state, cx);
        }));
        if !has_repo {
            // Keep the empty-selection state; opening a repository will start a
            // load through `sync_from_state`.
        } else if let Some(graph) = state.read_with(cx, |state, _| state.graph()) {
            let core = state.read_with(cx, |state, _| state.core_graph());
            view.adopt_snapshot(graph, core, cx);
        } else {
            view.start_load(revision, cx);
        }
        view
    }

    fn start_load(&mut self, revision: u64, cx: &mut Context<Self>) {
        self.load.invalidate();
        self.load_generation = self.load_generation.wrapping_add(1);
        let (path, query, label, session, repo, repo_epoch) =
            self.app.read_with(cx, |state, _| {
                (
                    state.requested_path().to_path_buf(),
                    state.graph_query().clone(),
                    state.requested_path().display().to_string(),
                    state.session(),
                    state.repo_session().cloned(),
                    state.repo_epoch(),
                )
            });
        // Claim the read through the T6 owner. `None` means this revision has
        // no retained load for this view to own (a refresh or more read already
        // claimed it), so no worker starts here.
        let Some(count) = self
            .app
            .update(cx, |state, _| state.begin_graph_load(revision))
        else {
            return;
        };
        // A first load or a replacement shows the loading state. A
        // same-repository refresh retains the visible page and its rows until
        // T6 publishes or fails the claim.
        if !matches!(self.state, LoadState::Ready(_)) {
            self.state = LoadState::Loading {
                path: label.clone(),
            };
            self.rows.clear();
        }
        let state = self.app.clone();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        #[cfg(debug_assertions)]
        let view_restore_gate = self.app.read_with(cx, |state, _| state.view_restore_gate());
        if let (Some(session), Some(repo)) = (session, repo) {
            // Restore the saved view in the claimed session slot before the
            // first graph read. A clean restore schedules no save; only an
            // overlay of older unsaved edits is rescheduled by AppState.
            let restore = self
                .app
                .update(cx, |state, _| state.begin_view_restore());
            if let Some(overlay) = restore {
                let restore_path = path.clone();
                let repo_id = repo.repo_id.clone();
                self.view_restore.start(
                    &jobs,
                    cx,
                    move |_| {
                        #[cfg(debug_assertions)]
                        if let Some(gate) = view_restore_gate.clone() {
                            gate.wait();
                        }
                        session
                            .service()
                            .restore_repo_view(GetRepoStateRequest {
                                request_id: "graph-view-restore".into(),
                                repo_id: repo_id.clone(),
                            })
                            .map(|result| {
                                let mut view = result.view;
                                view.apply_patch(&overlay);
                                RestoredView {
                                    view,
                                    handle: result.handle,
                                    warnings: result.warnings,
                                }
                            })
                            .map_err(|error| error.message)
                    },
                    move |view, result, cx| {
                        let (live_revision, live_epoch) = state.read_with(cx, |state, _| {
                            (state.graph_revision(), state.repo_epoch())
                        });
                        if live_epoch != repo_epoch {
                            // The page moved; keep only its save capability.
                            let path = restore_path.clone();
                            let handle = match result {
                                Ok(Ok(restored)) => restored.handle,
                                _ => None,
                            };
                            state.update(cx, |state, _| {
                                state.capture_stale_view_restore(
                                    repo_epoch,
                                    path,
                                    SavedRepoView::default(),
                                    handle,
                                );
                                state.release_graph_load_claim(revision);
                            });
                            view.restore_wait = None;
                            return;
                        }
                        // A toolbar edit or refresh may have advanced the
                        // revision while the store read was running. The same
                        // repository epoch must still finish its restore before
                        // any page read, and the read that replaced ours already
                        // claimed its count in `restore_wait`.
                        let parked = view
                            .restore_wait
                            .filter(|wait| wait.repo_epoch == repo_epoch)
                            .map(|wait| (wait.revision, wait.count));
                        view.restore_wait = None;
                        let settled = match result {
                            Ok(Ok(restored)) => {
                                let adopted = state.update(cx, |state, cx| {
                                    state.adopt_restored_view(
                                        repo_epoch,
                                        restored.view,
                                        restored.handle,
                                        restored.warnings,
                                        cx,
                                    )
                                });
                                if !adopted {
                                    state.update(cx, |state, _| {
                                        state.release_graph_load_claim(revision);
                                    });
                                    return;
                                }
                                true
                            }
                            Ok(Err(message)) => {
                                state.update(cx, |state, cx| {
                                    state.report_view_restore_failure(repo_epoch, message, cx);
                                    state.abandon_view_restore(repo_epoch);
                                });
                                false
                            }
                            Err(JobError::Shutdown) => return,
                            Err(error) => {
                                let message = match error {
                                    JobError::Spawn(message) => message,
                                    JobError::Disconnected => {
                                        "the background view worker disconnected".into()
                                    }
                                    JobError::Shutdown => unreachable!(),
                                };
                                state.update(cx, |state, cx| {
                                    state.report_view_restore_failure(repo_epoch, message, cx);
                                    state.abandon_view_restore(repo_epoch);
                                });
                                false
                            }
                        };
                        // Start exactly one read: the live revision's parked
                        // claim when an edit/refresh replaced ours, otherwise
                        // the original claim. Both are gated on this restore
                        // having settled, so no default-request read ran first.
                        let (target_revision, target_count) = if live_revision == revision {
                            (revision, count)
                        } else if let Some(parked) = parked.filter(|(revision, _)| *revision == live_revision) {
                            parked
                        } else {
                            // No claimed read belongs to the live revision; the
                            // ordinary load policy starts one after this
                            // restore is visible.
                            state.update(cx, |state, _| {
                                state.release_graph_load_claim(revision);
                            });
                            view.start_load(live_revision, cx);
                            return;
                        };
                        view.start_session_read(
                            target_revision,
                            target_count,
                            repo_epoch,
                            settled,
                            cx,
                        );
                    },
                );
                return;
            }
            if self.app.read_with(cx, |state, _| state.view_restore_pending()) {
                // Another revision (a toolbar edit or refresh) already claimed
                // this read while the restore is still running. Park the exact
                // count so the restore can start the read for that revision; a
                // pre-restore read would consume the epoch's only claim and
                // publish the wrong filter.
                self.restore_wait = Some(RestoreWait {
                    revision,
                    repo_epoch,
                    count,
                });
                return;
            }
            self.start_session_read(revision, count, repo_epoch, false, cx);
            return;
        }
        let loader = self.loader.clone();
        self.load.start(
            &jobs,
            cx,
            move |cancel| loader(&path, &query, cancel),
            move |view, result, cx| {
                // Recheck against live shared state before any perf, selection
                // or error effect: a replacement may have been requested while
                // this worker was in flight.
                let live_revision = state.read_with(cx, |state, _| state.graph_revision());
                if live_revision != revision {
                    return;
                }
                match result {
                    Ok(Ok(graph)) => {
                        perf_trace::content_ready(graph.commits.len());
                        let graph = Arc::new(graph);
                        state.update(cx, |state, cx| {
                            state.publish_graph(revision, graph, cx);
                        });
                        view.sync_from_state(state.clone(), cx);
                        view.start_perf_scroll_if_requested(cx);
                    }
                    Ok(Err(error)) => view.fail_load(label.clone(), error, cx),
                    Err(JobError::Spawn(error)) => view.fail_load(label.clone(), error, cx),
                    Err(JobError::Disconnected) => view.fail_load(
                        label.clone(),
                        "background graph worker disconnected".into(),
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                }
            },
        );
    }

    /// Run the one graph read after the optional first-read restore settled.
    /// `restored` selects the core path that resolves saved full ref identities
    /// against the fresh catalog in this same read.
    fn start_session_read(
        &mut self,
        revision: u64,
        count: usize,
        repo_epoch: u64,
        restored: bool,
        cx: &mut Context<Self>,
    ) {
        let (path_label, worker_label, session, repo_id, request, raw_refs, already_published, saved_refs) =
            self.app.read_with(cx, |state, _| {
                (
                    state.requested_path().display().to_string(),
                    state.requested_path().display().to_string(),
                    state.session(),
                    state.repo_session().map(|repo| repo.repo_id.clone()),
                    state.graph_request().clone(),
                    state.requested_raw_refs().to_vec(),
                    state.graph().is_some(),
                    state.requested_saved_refs(),
                )
            });
        // A continuation of the same first-read restoration (a toolbar edit or
        // refresh advanced the revision after adoption but before the page
        // existed) still needs the saved-identity path: no live catalog exists
        // to rebind those exact bytes yet.
        let saved_view_read = restored || (!raw_refs.is_empty() && saved_refs);
        if restored && already_published {
            // A page was published by an explicit fixture while the restore ran.
            // Do not start a second production read over it; release the claim
            // so the ordinary policy can proceed.
            self.app.update(cx, |state, _| {
                state.release_graph_load_claim(revision);
            });
            return;
        }
        let (Some(session), Some(repo_id)) = (session, repo_id) else {
            self.app.update(cx, |state, _| {
                state.release_graph_load_claim(revision);
            });
            return;
        };
        let first_parent = request.options.first_parent;
        let worker_label = worker_label.clone();
        let state = self.app.clone();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.load.start(
            &jobs,
            cx,
            move |cancel| {
                let mut selection = request.selection.to_core();
                if !raw_refs.is_empty()
                    && let treering_core::types::GraphSelection::Branches { ref_ids, .. } =
                        &mut selection
                {
                    ref_ids.clear(); // exact raw bytes are rebound by the worker
                }
                let request = LoadGraphRequest::Load {
                    request_id: "graph-load".into(),
                    repo_id: repo_id.clone(),
                    selection,
                    options: request.options,
                    count,
                };
                let result = if saved_view_read {
                    session
                        .service()
                        .load_graph_for_saved_refs(request, &raw_refs, cancel)?
                } else {
                    session
                        .service()
                        .load_graph_for_retained_refs(request, &raw_refs, cancel)?
                };
                let refs = session.retained_native_refs(&repo_id, &result.query_id)?;
                let view = repo_graph_from_result(&result, &refs, &worker_label, first_parent)
                    .map_err(|error| {
                        treering_core::types::AppError::new(
                            "",
                            treering_core::types::ErrorCode::ParseError,
                            &error,
                            false,
                        )
                    })?;
                let filter = saved_view_read.then(|| effective_filter(&result, &refs));
                let warnings: Vec<Warning> = if saved_view_read {
                    result
                        .warnings
                        .iter()
                        .filter(|warning| {
                            warning.code == "viewBranchMissing"
                                || warning.code == "viewFilterEmpty"
                        })
                        .cloned()
                        .collect()
                } else {
                    Vec::new()
                };
                Ok::<_, treering_core::types::AppError>((
                    LoadedGraph {
                        view,
                        result: Arc::new(result),
                        native_refs: refs,
                    },
                    filter,
                    warnings,
                ))
            },
            move |view, result, cx| {
                let live = state.read_with(cx, |state, _| {
                    (state.graph_revision(), state.repo_epoch())
                });
                if live != (revision, repo_epoch) {
                    return;
                }
                match result {
                    Ok(Ok((loaded, filter, warnings))) => {
                        perf_trace::content_ready(loaded.view.commits.len());
                        let restored = filter.is_some();
                        state.update(cx, |state, cx| {
                            if let Some(filter) = filter {
                                state.apply_restored_filter(
                                    repo_epoch,
                                    revision,
                                    filter,
                                    warnings,
                                    cx,
                                );
                            }
                            state.publish_session_graph(revision, loaded, cx);
                        });
                        view.sync_from_state(state.clone(), cx);
                        if restored {
                            view.apply_view_columns(cx);
                        }
                        view.start_perf_scroll_if_requested(cx);
                    }
                    Ok(Err(error)) => view.fail_load(path_label.clone(), error.message, cx),
                    Err(JobError::Spawn(error)) => view.fail_load(path_label.clone(), error, cx),
                    Err(JobError::Disconnected) => view.fail_load(
                        path_label.clone(),
                        "background graph worker disconnected".into(),
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                }
            },
        );
    }

    fn fail_load(&mut self, path: String, error: String, cx: &mut Context<Self>) {
        // Release through the T6 owner first. `true` means the retained page
        // and rows stay, so the failure is presented in place (the end row)
        // instead of replacing the view. `false` (or a stale revision) keeps
        // the whole-view failure path, which is the only truthful presentation
        // when there is no retained page.
        let revision = self.graph_revision;
        let repo_epoch = self.repo_epoch;
        let had_page = matches!(self.state, LoadState::Ready(_));
        let kept = self.app.update(cx, |state, cx| {
            state.fail_graph_load(revision, error.clone(), cx)
        });
        // T6 releases the claim either way. Only a retained page for the *same*
        // repository epoch can be shown in place; a failed switch or a first
        // load has no truthful rows to keep, even if the previous binding left
        // a Ready page behind.
        let same_binding = self.repo_epoch == repo_epoch
            && self.app.read_with(cx, |state, _| {
                state.graph_revision() == revision
                    && state.repo_epoch() == repo_epoch
                    && state.graph().is_some()
            });
        if kept && had_page && same_binding {
            cx.notify();
            return;
        }
        self.state = LoadState::Failed { path, error };
        self.rows.clear();
        cx.notify();
    }

    fn sync_from_state(&mut self, state: Entity<AppState>, cx: &mut Context<Self>) {
        let (
            revision,
            repo_epoch,
            selection_epoch,
            display_epoch,
            preferences_epoch,
            snapshot,
            core,
            has_repo,
            startup_error,
            preferences,
            selection,
            more_available,
            loading_more,
            limit_reached,
            session_present,
            saved_views,
            effective_options,
        ) = state.read_with(cx, |state, _| {
            (
                state.graph_revision(),
                state.repo_epoch(),
                state.selection_epoch(),
                state.display_epoch(),
                state.preferences_epoch(),
                state.graph(),
                state.core_graph(),
                state.has_repo(),
                state.startup_error().map(str::to_string),
                state.preferences(),
                state.selection().cloned(),
                state.more_available(),
                state.loading_more(),
                state.limit_reached(),
                state.session().is_some(),
                state.view_columns(),
                state.effective_graph_options(),
            )
        });
        let mut changed = false;
        if revision != self.graph_revision || repo_epoch != self.repo_epoch {
            // A previous binding's parked read can never authorize a read for
            // this one; the ordinary load path starts the new claim.
            self.restore_wait = None;
        }
        if repo_epoch != self.repo_epoch {
            // A repository switch starts from its own (not the previous
            // repository's) column widths. A restore adopts the saved widths
            // when its first page lands.
            self.columns = columns_from_saved(saved_views);
        }
        let options = row_options(&preferences, &effective_options);
        if options != self.row_options || preferences.paging.auto_load != self.auto_load {
            self.row_options = options;
            self.auto_load = preferences.paging.auto_load;
            changed = true;
        }
        if display_epoch != self.display_epoch {
            self.display_epoch = display_epoch;
            changed = true;
        }
        if preferences_epoch != self.preferences_epoch {
            self.preferences_epoch = preferences_epoch;
            changed = true;
        }
        self.more_available = more_available;
        self.limit_reached = limit_reached;
        self.session_present = session_present;
        // The view cannot create a typed paging failure itself; the AppState
        // `More` path reports an error only through this stable status prefix.
        // A failed request leaves `more_available` and the snapshot unchanged.
        if self.more_pending && self.was_loading_more && !loading_more {
            let graph_changed = match (&self.state, &snapshot) {
                (LoadState::Ready(current), Some(next)) => !Arc::ptr_eq(current, next),
                _ => snapshot.is_some(),
            };
            if !graph_changed && more_available {
                let message = state
                    .read_with(cx, |state, _| {
                        state.status().map(|status| status.text.clone())
                    })
                    .filter(|text| text.starts_with("Unable to load more commits:"))
                    .map(|text| {
                        text.trim_start_matches("Unable to load more commits:")
                            .trim_start()
                            .to_string()
                    })
                    .unwrap_or_else(|| "the page could not be loaded".to_string());
                self.more_error = Some((message, self.more_start_rows));
            } else {
                self.more_error = None;
            }
            self.more_pending = false;
        }
        self.was_loading_more = loading_more;
        self.loading_more = loading_more;
        if !has_repo {
            if !matches!(self.state, LoadState::Empty { .. }) {
                let message = startup_error
                    .as_ref()
                    .map(|m| m.clone())
                    .unwrap_or_else(|| "Select a repository in the sidebar".to_string());
                let is_error = startup_error.is_some();
                self.state = LoadState::Empty { message, is_error };
                self.rows.clear();
                self.load.invalidate();
                changed = true;
            } else if let LoadState::Empty { message, is_error } = &mut self.state {
                let new_msg = startup_error
                    .as_ref()
                    .map(|m| m.clone())
                    .unwrap_or_else(|| "Select a repository in the sidebar".to_string());
                if message != &new_msg || *is_error != startup_error.is_some() {
                    *message = new_msg;
                    *is_error = startup_error.is_some();
                    changed = true;
                }
            }
        } else if revision != self.graph_revision {
            let same_repo = repo_epoch == self.repo_epoch;
            self.graph_revision = revision;
            self.repo_epoch = repo_epoch;
            self.load.invalidate();
            self.more_pending = false;
            self.more_error = None;
            if let Some(graph) = snapshot {
                // A retained-page refresh bumps the revision while keeping the
                // exact graph and core result. When every plan input is still
                // identical, do not rebuild rows for the same retained page.
                if !same_repo || !self.snapshot_matches_plan(&graph, &core) {
                    self.adopt_snapshot(graph, core.clone(), cx);
                }
            } else {
                // Retain a visible page only when shared state still supplies
                // the retained snapshot for this revision. A repository switch
                // or an explicit replacement clears AppState's graph, so the
                // old local rows must not be painted under the new revision.
                self.state = LoadState::Loading {
                    path: state
                        .read_with(cx, |state, _| state.requested_path().display().to_string()),
                };
                self.rows.clear();
                self.start_load(revision, cx);
            }
            changed = true;
        } else if repo_epoch != self.repo_epoch {
            // Even a same numeric revision is a different binding; never paint
            // the old rows under it.
            self.repo_epoch = repo_epoch;
            self.load.invalidate();
            self.more_pending = false;
            self.more_error = None;
            if let Some(graph) = snapshot {
                self.adopt_snapshot(graph, core.clone(), cx);
            } else {
                self.state = LoadState::Loading {
                    path: state
                        .read_with(cx, |state, _| state.requested_path().display().to_string()),
                };
                self.rows.clear();
                self.start_load(revision, cx);
            }
            changed = true;
        } else if let Some(graph) = snapshot {
            // More pages append at the same revision. Adopt every changed Arc
            // so an append is painted without waiting for a revision bump.
            let same_arc = match &self.state {
                LoadState::Ready(current) => Arc::ptr_eq(current, &graph),
                _ => false,
            };
            if !same_arc {
                self.adopt_snapshot(graph, core.clone(), cx);
                changed = true;
            }
        }

        // Replan only when the snapshot identity, its captured core result or
        // the row-relevant preferences changed. Selection, display and status
        // notifications must not rebuild (or re-walk ancestry for) the plan.
        if let LoadState::Ready(graph) = &self.state {
            let snapshot_changed =
                !self.planned_graph.as_ref().is_some_and(|p| Arc::ptr_eq(p, graph))
                    || match (&self.planned_core, &core) {
                        (None, None) => false,
                        (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
                        _ => true,
                    };
            if snapshot_changed || self.planned_options != self.row_options {
                let rows = plan_rows(graph, core.as_deref(), self.row_options);
                self.row_plan_epoch = self.row_plan_epoch.wrapping_add(1);
                if rows != self.rows {
                    self.rows = rows;
                    changed = true;
                }
                self.planned_graph = Some(graph.clone());
                self.planned_core = core.clone();
                self.planned_options = self.row_options;
            }
        }
        if self.selection_epoch != selection_epoch
            || self.row_target_index(selection.as_ref()) != Some(self.selected)
        {
            self.selection_epoch = selection_epoch;
            if let Some(index) = self.row_target_index(selection.as_ref()) {
                if index != self.selected {
                    self.selected = index;
                    self.ensure_visible(index);
                    changed = true;
                }
            }
        }
        if changed {
            cx.notify();
        }
    }

    /// Resolve the shared selection identity to a display-row index. A stale or
    /// missing target keeps the previous row rather than inventing one.
    fn row_target_index(&self, target: Option<&RowTarget>) -> Option<usize> {
        let LoadState::Ready(graph) = &self.state else {
            return None;
        };
        let target = target?;
        self.rows
            .iter()
            .position(|row| row.matches_target(graph, target))
            .or_else(|| match target {
                // The pending `RowTarget::Stash` membership hook means AppState
                // currently holds the stash's stable base OID. Keep the visible
                // stash row selected by resolving that OID to the stash row.
                RowTarget::Commit { oid } => self.rows.iter().position(|row| match row {
                    DisplayRow::Stash { commit_index, .. } => graph
                        .commits
                        .get(*commit_index)
                        .is_some_and(|commit| &commit.hash == oid),
                    _ => false,
                }),
                RowTarget::Stash { .. } | RowTarget::Uncommitted => None,
            })
    }

    /// True when this Ready page was planned from the exact graph/core/options
    /// AppState still supplies. Used to skip a redundant refresh replan.
    fn snapshot_matches_plan(
        &self,
        graph: &Arc<RepoGraph>,
        core: &Option<Arc<GraphResult>>,
    ) -> bool {
        let LoadState::Ready(current) = &self.state else {
            return false;
        };
        Arc::ptr_eq(current, graph)
            && self
                .planned_graph
                .as_ref()
                .is_some_and(|planned| Arc::ptr_eq(planned, graph))
            && match (&self.planned_core, core) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
            && self.planned_options == self.row_options
    }

    fn adopt_snapshot(
        &mut self,
        graph: Arc<RepoGraph>,
        core: Option<Arc<GraphResult>>,
        cx: &mut Context<Self>,
    ) {
        let was_ready = matches!(self.state, LoadState::Ready(_));
        let prefix_extension =
            matches!(&self.state, LoadState::Ready(current) if extends_prefix(current, &graph));
        // Preserve the *visible* anchor, not the numeric offset: an append can
        // insert the uncommitted row above the retained page and shift every
        // row down. Remember the exact identity at the viewport top so the
        // same row keeps its screen position.
        let anchor = match &self.state {
            LoadState::Ready(current) => {
                let first = (self.offset / ROW_HEIGHT).floor().max(0.0) as usize;
                self.rows
                    .get(first)
                    .and_then(|row| row.target(current))
                    .map(|target| (first, target))
            }
            _ => None,
        };
        let selection = self
            .app
            .read_with(cx, |state, _| state.selection().cloned());
        let rows = plan_rows(&graph, core.as_deref(), self.row_options);
        self.row_plan_epoch = self.row_plan_epoch.wrapping_add(1);
        self.planned_graph = Some(graph.clone());
        self.planned_core = core.clone();
        self.planned_options = self.row_options;
        self.selected = selection
            .as_ref()
            .and_then(|target| {
                rows.iter()
                    .position(|row| row.matches_target(&graph, target))
            })
            .unwrap_or(0);
        self.rows = rows;
        self.state = LoadState::Ready(graph);
        if !was_ready {
            self.offset = 0.0;
        } else if prefix_extension {
            // Shift only when the anchored identity actually moved. A click
            // painted before this append still resolves through its captured
            // target, so the amount of shift only affects the visual anchor.
            if let Some((old_index, anchor)) = anchor {
                if let LoadState::Ready(next) = &self.state
                    && let Some(new_index) = self
                        .rows
                        .iter()
                        .position(|row| row.matches_target(next, &anchor))
                {
                    self.offset += (new_index as f32 - old_index as f32) * ROW_HEIGHT;
                }
            }
        }
        if !prefix_extension && self.total_rows() > 0 {
            self.ensure_visible(self.selected);
        }
        self.offset = self.offset.clamp(0.0, self.max_offset());
        self.selection_epoch = self.app.read_with(cx, |state, _| state.selection_epoch());
        self.more_available = self.app.read_with(cx, |state, _| state.more_available());
        self.limit_reached = self.app.read_with(cx, |state, _| state.limit_reached());
        self.session_present = self.app.read_with(cx, |state, _| state.session().is_some());
        // The next painted frame decides whether another page is still inside
        // the auto-load distance; paging is never requested from inside this
        // observer notification.
        self.auto_load_scheduled = false;
    }

    pub fn last_render(&self) -> &RenderReport {
        &self.last_render
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn offset(&self) -> f32 {
        self.offset
    }

    pub fn total_rows(&self) -> usize {
        self.rows.len()
    }

    /// Number of loaded commit rows, excluding stash/uncommitted rows.
    pub fn commit_rows(&self) -> usize {
        match &self.state {
            LoadState::Ready(graph) => graph.commits.len(),
            _ => 0,
        }
    }

    /// The planned display rows, for tests and the painter.
    pub fn rows(&self) -> &[DisplayRow] {
        &self.rows
    }

    /// Deterministic witness that the row plan was rebuilt. Tests assert it
    /// does not move on selection/display/status notifications and does move
    /// when the snapshot identity or row options change.
    pub fn row_plan_epoch(&self) -> u64 {
        self.row_plan_epoch
    }

    /// The current end-of-list paging row, if one is drawn.
    pub fn paging_row(&self) -> Option<PagingRow> {
        if !matches!(self.state, LoadState::Ready(_)) {
            return None;
        }
        let error = self
            .more_error
            .as_ref()
            .map(|(message, _)| message.as_str());
        // Use only core's authoritative cap flag. The rendered row count can be
        // one higher than committed rows when a synthetic uncommitted row is included,
        // so it must not make 99,999 commits plus one synthetic row look capped.
        let limit = self.limit_reached;
        paging_row(
            self.rows.len(),
            self.session_present,
            self.more_available,
            self.loading_more || self.more_pending,
            limit,
            error,
        )
    }

    pub fn load_error(&self) -> Option<&str> {
        match &self.state {
            LoadState::Failed { error, .. } => Some(error),
            _ => None,
        }
    }

    /// Request one more page through `AppState`. The end row is the retry
    /// target after a failed attempt. A capped snapshot refuses the request in
    /// this view even if core still reports `more_available`, so Load More,
    /// retry and auto-load all agree with the Limit footer.
    pub fn request_more(&mut self, cx: &mut Context<Self>) -> bool {
        self.more_error = None;
        let before = self.app.read_with(cx, |state, _| state.graph_revision());
        if before != self.graph_revision {
            return false;
        }
        // Only core's authoritative cap may stop paging. A retained page with
        // 99,999 commits and a synthetic uncommitted row is still pageable.
        if self.limit_reached {
            return false;
        }
        let accepted = self.app.update(cx, |state, cx| state.request_more(cx));
        if accepted {
            self.more_start_rows = self.rows.len();
            self.more_pending = true;
            cx.notify();
        }
        accepted
    }

    /// The retry action on the failed end row.
    pub fn retry_more(&mut self, cx: &mut Context<Self>) -> bool {
        self.request_more(cx)
    }

    /// Auto-load when the viewport is within the configured distance of the
    /// retained page end. Loads at most one page per frame.
    fn maybe_auto_load(&mut self, cx: &mut Context<Self>) {
        // Construction and observer updates run before a frame paints; page
        // only once the view has a drawn viewport and `rows`, from render or
        // an input handler.
        if self.frame_count == 0 {
            return;
        }
        if !self.auto_load || !self.session_present || self.more_pending || self.loading_more {
            return;
        }
        if self.more_error.is_some() || !self.more_available || self.limit_reached {
            return;
        }
        if should_auto_load(
            self.offset,
            self.list_height,
            self.rows.len(),
            self.more_available,
            self.loading_more,
        ) {
            self.request_more(cx);
        }
    }

    pub fn column_widths(&self) -> ColumnWidths {
        self.columns
    }

    /// Adopt the restored per-repository column widths after a first read.
    fn apply_view_columns(&mut self, cx: &mut Context<Self>) {
        let widths = self.app.read_with(cx, |state, _| state.view_columns());
        let columns = columns_from_saved(widths);
        if columns != self.columns {
            self.columns = columns;
            cx.notify();
        }
    }

    fn commit_columns(&mut self, cx: &mut Context<Self>) {
        let epoch = self.repo_epoch;
        let widths = saved_columns(self.columns);
        self.app
            .update(cx, |state, cx| state.note_view_columns(epoch, widths, cx));
    }

    /// Select one display row through the same revision-stamped path as a
    /// click. Used by keyboard handling and tests.
    pub fn select_display_row(&mut self, index: usize, cx: &mut Context<Self>) {
        self.select_index(self.graph_revision, index, cx);
    }

    /// Index-addressed selection for keyboard handling. It resolves the live
    /// row to its identity and then uses the same fail-closed path as render
    /// clicks, so a stale index after an append cannot select a different row.
    fn select_index(&mut self, drawn_revision: u64, index: usize, cx: &mut Context<Self>) {
        let Some(target) = self
            .rows
            .get(index)
            .and_then(|row| self.row_target_of(row))
        else {
            return;
        };
        self.select_painted(drawn_revision, target, index, cx);
    }

    fn row_target_of(&self, row: &DisplayRow) -> Option<RowTarget> {
        let LoadState::Ready(graph) = &self.state else {
            return None;
        };
        row.target(graph)
    }

    /// Move the selection by `delta` display rows.
    pub fn move_display_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.move_selection(delta, cx);
    }

    /// Cmd-click equivalent used by tests: start a comparison when `compare`
    /// is set, otherwise select the row.
    pub fn click_display_row(&mut self, index: usize, compare: bool, cx: &mut Context<Self>) {
        let Some(target) = self
            .rows
            .get(index)
            .and_then(|row| self.row_target_of(row))
        else {
            return;
        };
        self.click_painted(self.graph_revision, target, index, compare, cx);
    }

    /// Called by WindowView on every render to adjust the available graph height
    /// to the current window viewport. No notify is needed because the parent
    /// element will re-render and this view's render will observe the new value.
    pub fn set_available_height(&mut self, available: f32) {
        let list = available - HEADER_HEIGHT - FOOTER_HEIGHT;
        if list > ROW_HEIGHT && (list - self.list_height).abs() > 0.5 {
            self.list_height = list;
            self.offset = self.offset.clamp(0.0, self.max_offset());
        }
    }

    pub fn graph_revision(&self) -> u64 {
        self.graph_revision
    }

    /// The empty-selection explanation, if no repository is selected.
    pub fn empty_message(&self) -> Option<(&str, bool)> {
        match &self.state {
            LoadState::Empty { message, is_error } => Some((message, *is_error)),
            _ => None,
        }
    }

    /// Current graph list height in pixels, derived from the window viewport
    /// by [`WindowView`](crate::view::WindowView).
    pub fn list_height(&self) -> f32 {
        self.list_height
    }

    /// Rows the list can scroll through, including the paging row when drawn.
    fn visual_rows(&self) -> usize {
        self.rows.len() + usize::from(self.paging_row().is_some())
    }

    fn max_offset(&self) -> f32 {
        let total = self.visual_rows() as f32;
        (total * ROW_HEIGHT - self.list_height).max(0.0)
    }

    fn ensure_visible(&mut self, index: usize) {
        let top = index as f32 * ROW_HEIGHT;
        let bottom = top + ROW_HEIGHT;
        if top < self.offset {
            self.offset = top;
        } else if bottom > self.offset + self.list_height {
            self.offset = bottom - self.list_height;
        }
        self.offset = self.offset.clamp(0.0, self.max_offset());
    }

    /// Select the row painted for `painted_target` in a frame drawn at
    /// `drawn_revision`. The identity, not the old numeric index, resolves the
    /// live row: a same-revision append can insert the uncommitted row above
    /// this row and shift every index. If the painted target no longer exists,
    /// the click fails closed instead of selecting a different row.
    fn select_painted(
        &mut self,
        drawn_revision: u64,
        painted_target: RowTarget,
        painted_index: usize,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.painted_row_index(&painted_target, painted_index) else {
            return;
        };
        let accepted = self.app.update(cx, |state, cx| {
            state.select_target(drawn_revision, painted_target, cx)
        });
        if !accepted {
            // A stale revision, a synthetic id no longer in the retained page,
            // or an unsupported target fails closed. It is never rewritten to a
            // different row identity.
            return;
        }
        self.selected = index;
        self.selection_epoch = self.app.read_with(cx, |state, _| state.selection_epoch());
        self.ensure_visible(index);
        // Shared state notifies only when the identity changes. A click that
        // merely scrolls the same row into view still has to redraw this entity.
        cx.notify();
    }

    /// Resolve a painted target to the live row that still carries it. A stale
    /// target fails closed: it is never silently resolved to whatever row now
    /// occupies the old index.
    fn painted_row_index(&self, painted_target: &RowTarget, painted_index: usize) -> Option<usize> {
        let LoadState::Ready(graph) = &self.state else {
            return None;
        };
        if self
            .rows
            .get(painted_index)
            .is_some_and(|row| row.matches_target(graph, painted_target))
        {
            return Some(painted_index);
        }
        self.rows
            .iter()
            .position(|row| row.matches_target(graph, painted_target))
    }

    /// Cmd-click on a second commit row starts a comparison with the current
    /// selection. Any other click is ordinary selection.
    fn click_painted(
        &mut self,
        drawn_revision: u64,
        painted_target: RowTarget,
        painted_index: usize,
        compare: bool,
        cx: &mut Context<Self>,
    ) {
        if !compare {
            self.select_painted(drawn_revision, painted_target, painted_index, cx);
            return;
        }
        // A frame from an older revision is stale for the unversioned compare
        // path: fail closed rather than comparing against a live graph the
        // painted row no longer describes.
        if drawn_revision != self.graph_revision {
            return;
        }
        let Some(index) = self.painted_row_index(&painted_target, painted_index) else {
            return;
        };
        // The comparison target must be a commit or the retained uncommitted
        // row; a stash row is not a comparable endpoint.
        if !matches!(
            painted_target,
            RowTarget::Commit { .. } | RowTarget::Uncommitted
        ) {
            self.select_painted(drawn_revision, painted_target, painted_index, cx);
            return;
        }
        let current = self
            .app
            .read_with(cx, |state, _| state.selection().cloned());
        let Some(current @ (RowTarget::Commit { .. } | RowTarget::Uncommitted)) = current else {
            self.select_painted(drawn_revision, painted_target, painted_index, cx);
            return;
        };
        let accepted = self
            .app
            .update(cx, |state, cx| state.set_compare(current, painted_target, cx));
        if accepted {
            self.selected = index;
            self.selection_epoch = self.app.read_with(cx, |state, _| state.selection_epoch());
            cx.notify();
        }
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let total = self.total_rows();
        if total == 0 {
            return;
        }
        let next = (self.selected as isize + delta).clamp(0, total as isize - 1) as usize;
        // Keyboard input is evaluated against the current rendered snapshot.
        self.select_index(self.graph_revision, next, cx);
    }

    fn scroll_by(&mut self, delta: f32, cx: &mut Context<Self>) {
        if self.total_rows() == 0 || delta == 0.0 {
            return;
        }
        self.offset = (self.offset + delta).clamp(0.0, self.max_offset());
        perf_trace::scroll_request(self.offset);
        self.maybe_auto_load(cx);
        cx.notify();
    }

    /// Jump to HEAD. Returns false when HEAD is not in the loaded page.
    fn jump_to_head(&mut self, cx: &mut Context<Self>) -> bool {
        let LoadState::Ready(graph) = &self.state else {
            return false;
        };
        let Some(head) = graph.head.as_deref() else {
            return false;
        };
        let index = self.rows.iter().position(|row| {
            row.commit_index()
                .and_then(|index| graph.commits.get(index))
                .is_some_and(|commit| commit.hash == head)
        });
        let Some(index) = index else {
            return false;
        };
        self.select_index(self.graph_revision, index, cx);
        true
    }

    /// Jump to the next/previous stash row. Returns false when there is none.
    fn jump_to_stash(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        let total = self.rows.len();
        if total == 0 {
            return false;
        }
        let indexes =
            (0..total).filter(|index| matches!(self.rows[*index], DisplayRow::Stash { .. }));
        let target = if forward {
            indexes
                .clone()
                .find(|index| *index > self.selected)
                .or_else(|| indexes.clone().next())
        } else {
            indexes
                .clone()
                .rev()
                .find(|index| *index < self.selected)
                .or_else(|| indexes.clone().last())
        };
        let Some(index) = target else {
            return false;
        };
        self.select_index(self.graph_revision, index, cx);
        true
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Native wheel deltas use the platform convention where a downward
        // wheel is negative Y. The list offset grows downward, so subtract.
        let delta = match event.delta {
            ScrollDelta::Pixels(p) => f32::from(p.y),
            ScrollDelta::Lines(p) => p.y * ROW_HEIGHT,
        };
        self.scroll_by(-delta, cx);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();
        if modifiers.secondary() {
            match key {
                // Cmd+R refreshes now.
                "r" if !modifiers.shift && !modifiers.alt => {
                    self.app.update(cx, |state, cx| state.refresh_now(cx));
                    return;
                }
                // Cmd+Shift+H jumps to HEAD.
                "h" if modifiers.shift && !modifiers.alt => {
                    self.jump_to_head(cx);
                    return;
                }
                // Cmd+Shift+S / Cmd+Shift+Alt+S cycle stash rows. The platform
                // reserves no secondary-shift-s combination here; the reverse
                // direction adds Alt instead of a conflicting key.
                "s" if modifiers.shift => {
                    self.jump_to_stash(!modifiers.alt, cx);
                    return;
                }
                _ => {}
            }
        }
        if key == "escape" && !modifiers.modified() {
            self.app.update(cx, |state, cx| state.clear_compare(cx));
            return;
        }
        let total = self.total_rows();
        if total == 0 {
            return;
        }
        let page = (self.list_height / ROW_HEIGHT) as isize;
        let revision = self.graph_revision;
        match key {
            "down" => self.move_selection(1, cx),
            "up" => self.move_selection(-1, cx),
            "pagedown" => self.move_selection(page, cx),
            "pageup" => self.move_selection(-page, cx),
            "home" => self.select_index(revision, 0, cx),
            "end" => self.select_index(revision, total - 1, cx),
            _ => {}
        }
    }

    fn on_column_mouse_down(
        &mut self,
        column: Column,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        self.drag = Some(ColumnDrag {
            column,
            start_x: f32::from(event.position.x),
            start_width: self.columns.of(column),
            repo_epoch: self.repo_epoch,
        });
        cx.notify();
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = &self.drag else {
            return;
        };
        let delta = f32::from(event.position.x) - drag.start_x;
        // The column strip is right-anchored: dragging the left-edge divider
        // to the right *shrinks* the column, so subtract the mouse delta.
        self.columns.set(drag.column, drag.start_width - delta);
        cx.notify();
    }

    /// Pointer-free column sizing used by drag tests and keyboard-free
    /// adjustments: set one column's width within the same bounds as a drag.
    pub fn set_column_width(&mut self, column: Column, width: f32, cx: &mut Context<Self>) {
        self.columns.set(column, width);
        self.commit_columns(cx);
        cx.notify();
    }

    fn on_mouse_up(&mut self, _event: &MouseUpEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.take() {
            if drag.repo_epoch == self.repo_epoch {
                self.commit_columns(cx);
            }
            cx.notify();
        }
    }

    /// Release outside the divider ends the drag without applying further
    /// width changes. Without this handler, releasing outside keeps the drag
    /// state alive until the next in-bounds move or up.
    fn on_mouse_up_out(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag.take().is_some() {
            cx.notify();
        }
    }

    /// Forward one row context target through `AppState` only.
    ///
    /// Commit rows keep the exact commit/ref contract (raw badges stay
    /// commit-only). Stash and uncommitted rows use the shared
    /// `emit_row_context(revision, RowTarget, …)` hook, which checks the exact
    /// retained membership and refuses a stale synthetic id.
    fn emit_context(
        &mut self,
        target: RowTarget,
        raw_ref: Option<Vec<u8>>,
        revision: u64,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let RowTarget::Commit { oid } = target else {
            // Stash/uncommitted rows: no raw ref and no commit identity.
            let target_for_hook = target.clone();
            self.app.update(cx, |state, cx| {
                state.emit_row_context(revision, target_for_hook, raw_ref, position, cx);
            });
            return;
        };
        self.app.update(cx, |state, cx| {
            state.emit_context_target(revision, &oid, raw_ref, position, cx);
        });
    }

    fn on_frame_boundary(&mut self) {
        perf_trace::frame_boundary(self.selected);
    }

    /// Opt-in benchmark driver: `TREERING_PERF_SCROLL_STEPS` scrolls through the same
    /// entry point as the wheel, avoiding synthetic HID events in a VM. Inert
    /// unless `TREERING_PERF_TRACE` is installed and the step count is positive.
    fn start_perf_scroll_if_requested(&mut self, cx: &mut Context<Self>) {
        if !perf_trace::enabled() {
            return;
        }
        let steps = std::env::var("TREERING_PERF_SCROLL_STEPS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        if steps == 0 {
            return;
        }
        let interval = std::env::var("TREERING_PERF_SCROLL_INTERVAL_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(33)
            .max(1);
        let generation = self.load_generation;
        cx.spawn(async move |this, cx| {
            // Give the first content frame time to present before driving input.
            gpui::Timer::after(std::time::Duration::from_millis(1200)).await;
            for _ in 0..steps {
                let current = this
                    .update(cx, |view, cx| {
                        if view.load_generation != generation {
                            return false;
                        }
                        view.scroll_by(ROW_HEIGHT * 5.0, cx);
                        true
                    })
                    .unwrap_or(false);
                if !current {
                    break;
                }
                gpui::Timer::after(std::time::Duration::from_millis(interval)).await;
            }
        })
        .detach();
    }
}

impl Render for GraphView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame_count += 1;
        if self.trace_frames {
            let handle = cx.entity().downgrade();
            window.on_next_frame(move |_, cx| {
                let _ = handle.update(cx, |view, _| view.on_frame_boundary());
            });
        }

        let display = self.app.read_with(cx, |state, _| state.display());
        // A viewport resize can grow the list while the offset was at the old
        // end. Clamp before painting so the frame cannot start beyond the last
        // row and render an empty page.
        if matches!(self.state, LoadState::Ready(_)) {
            self.offset = self.offset.clamp(0.0, self.max_offset());
        }
        let (header, footer, body, report) = match &self.state {
            LoadState::Loading { path } => {
                let body = centered_body(format!("Loading {path}…"), DIM, self.list_height)
                    .into_any_element();
                let report = RenderReport {
                    frame: self.frame_count,
                    offset: self.offset,
                    selected: self.selected,
                    ..RenderReport::default()
                };
                (
                    header_view("Loading…", path, false, 0.0),
                    footer_view("No commits loaded", ""),
                    body,
                    report,
                )
            }
            LoadState::Failed { path, error } => {
                let body = centered_body(
                    format!("Failed to load repository:\n{error}"),
                    ERROR,
                    self.list_height,
                )
                .into_any_element();
                let report = RenderReport {
                    frame: self.frame_count,
                    offset: self.offset,
                    selected: self.selected,
                    ..RenderReport::default()
                };
                (
                    header_view("Load failed", path, false, 0.0),
                    footer_view("", ""),
                    body,
                    report,
                )
            }
            LoadState::Empty { message, is_error } => {
                let colour = if *is_error { ERROR } else { DIM };
                let body = centered_body(message.clone(), colour, self.list_height)
                    .debug_selector(|| "treering-empty-state".to_string())
                    .into_any_element();
                let report = RenderReport {
                    frame: self.frame_count,
                    offset: self.offset,
                    selected: self.selected,
                    ..RenderReport::default()
                };
                (
                    header_view("No repository selected", "", false, 0.0),
                    footer_view("", ""),
                    body,
                    report,
                )
            }
            LoadState::Ready(graph) => {
                let paging = self.paging_row();
                let compare = self.app.read_with(cx, |state, _| state.compare().cloned());
                let (body, report) = render_ready(
                    graph,
                    &self.rows,
                    self.offset,
                    self.selected,
                    self.frame_count,
                    self.list_height,
                    display,
                    self.graph_revision,
                    self.columns,
                    compare,
                    paging.as_ref(),
                    cx,
                );
                let more = if self.more_available {
                    " · more available"
                } else {
                    ""
                };
                let subtitle = format!(
                    "{} · {} commits · {} rows · {} lanes{}",
                    graph.repo_label,
                    graph.commits.len(),
                    self.rows.len(),
                    graph.layout.lanes,
                    more
                );
                let selected_short = self
                    .rows
                    .get(self.selected)
                    .and_then(|row| row.commit_index())
                    .and_then(|index| graph.commits.get(index))
                    .map(|row| row.hash.chars().take(10).collect::<String>())
                    .unwrap_or_default();
                let footer_left = format!(
                    "{} · row {}/{} · {} px",
                    selected_short,
                    if self.rows.is_empty() {
                        0
                    } else {
                        self.selected + 1
                    },
                    self.rows.len(),
                    self.offset as i64
                );
                (
                    header_view(
                        &subtitle,
                        &graph.path,
                        true,
                        column_strip_width(self.columns),
                    )
                    .child(column_header_strip(self.columns, cx)),
                    footer_view(&footer_left, "scroll or ↑/↓"),
                    body,
                    report,
                )
            }
        };

        if matches!(self.state, LoadState::Ready(_))
            && self.auto_load
            && self.session_present
            && self.more_available
            && !self.limit_reached
            && !self.loading_more
            && !self.more_pending
            && self.more_error.is_none()
            && !self.auto_load_scheduled
            && should_auto_load(
                self.offset,
                self.list_height,
                self.rows.len(),
                self.more_available,
                self.loading_more,
            )
        {
            self.auto_load_scheduled = true;
            cx.spawn(async move |this, cx| {
                this.update(cx, |view, cx| {
                    view.auto_load_scheduled = false;
                    view.maybe_auto_load(cx);
                })
                .ok();
            })
            .detach();
        }
        perf_trace::set_rows_drawn(report.rows);
        self.last_render = report;

        div()
            .id("treering-root")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this: &mut Self, _: &MouseDownEvent, window, _| {
                    this.focus.focus(window);
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up_out))
            .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
            .w_full()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(APP_BG))
            .text_color(rgb(TEXT))
            .child(header)
            .child(body)
            .child(footer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{CommitRow, GraphLayout, RefLabel, read_repo};
    use crate::jobs::Jobs;
    use gpui::TestAppContext;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::{Mutex, mpsc};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
    use treering_core::git::DiscoveryEnv;

    #[test]
    fn lane_palette_is_distinct_and_contrasts_with_the_list_background() {
        fn luminance(colour: u32) -> f64 {
            let channel = |shift: u32| {
                let value = ((colour >> shift) & 0xff) as f64 / 255.0;
                if value <= 0.04045 {
                    value / 12.92
                } else {
                    ((value + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
        }
        let background = luminance(LIST_BG);
        let mut seen = std::collections::HashSet::new();
        for colour in LANE_COLOURS {
            assert!(
                seen.insert(colour),
                "lane colours must remain distinct: {colour:#x}"
            );
            let foreground = luminance(colour);
            let ratio = (foreground + 0.05) / (background + 0.05);
            assert!(
                ratio >= 7.0,
                "lane colour {colour:#x} has contrast {ratio:.2}"
            );
        }
        assert_eq!(seen.len(), 8);
    }

    #[test]
    fn viewport_span_is_bounded_and_overscans_both_edges() {
        let (first, last) = visible_row_span(0.0, LIST_HEIGHT, 1_000);
        assert_eq!(first, 0);
        assert_eq!(
            last,
            (LIST_HEIGHT / ROW_HEIGHT).ceil() as usize + OVERSCAN as usize
        );

        let offset = ROW_HEIGHT * 100.0;
        let (first, last) = visible_row_span(offset, ROW_HEIGHT * 10.0, 1_000);
        assert_eq!(first, 96);
        assert_eq!(last, 114);

        assert_eq!(
            visible_row_span(999_999.0, LIST_HEIGHT, 1_000),
            (1_000, 1_000)
        );
        assert_eq!(visible_row_span(0.0, LIST_HEIGHT, 0), (0, 0));
    }

    fn fixture_graph(label: &str, rows: &[(&str, &str)]) -> RepoGraph {
        let commits: Vec<(String, String)> = rows
            .iter()
            .map(|(oid, subject)| ((*oid).to_string(), (*subject).to_string()))
            .collect();
        let layout_inputs: Vec<(String, Vec<String>)> = commits
            .iter()
            .enumerate()
            .map(|(index, (hash, _))| {
                (
                    hash.clone(),
                    commits
                        .get(index + 1)
                        .map(|(parent, _)| vec![parent.clone()])
                        .unwrap_or_default(),
                )
            })
            .collect();
        let layout = GraphLayout::from_commits(layout_inputs, false).unwrap();
        RepoGraph {
            repo_label: label.to_string(),
            path: label.to_string(),
            head: commits.first().map(|(hash, _)| hash.clone()),
            commits: commits
                .into_iter()
                .map(|(hash, subject)| CommitRow {
                    hash,
                    parents: Vec::new(),
                    subject,
                    author: "Fixture".into(),
                    date: 1_700_000_000,
                    refs: Vec::<RefLabel>::new(),
                })
                .collect(),
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        }
    }

    #[gpui::test]
    fn wide_scrolled_frame_spends_edge_budget_only_on_visible_strokes(cx: &mut TestAppContext) {
        use crate::data::GraphSegment;
        use treering_graph::SegmentPart::{Outgoing, Through};

        let ids: Vec<_> = (0..40).map(|i| i.to_string()).collect();
        let rows: Vec<_> = ids.iter().map(|id| (id.as_str(), "commit")).collect();
        let mut graph = fixture_graph("wide", &rows);
        graph.layout.lanes = 64 + EDGE_CAP;
        for row in &mut graph.layout.rows {
            row.segments.clear();
        }
        let segment = |part, start_column, end_column| GraphSegment {
            part,
            start_column,
            end_column,
            color_index: 0,
        };
        graph.layout.rows[7].segments = vec![segment(Through, 0, 0)]; // Entirely above.
        let corner = &mut graph.layout.rows[8].segments;
        // These diagonals cross the right gutter edge while still above the
        // viewport. Their bounding boxes overlap its top-right corner.
        corner.extend((64..64 + EDGE_CAP).map(|lane| segment(Outgoing, 0, lane)));
        corner.push(segment(Outgoing, 0, MAX_VISIBLE_LANES)); // Visible crossing.
        corner.push(segment(Outgoing, 0, 32)); // Only the stroke width reaches the viewport.
        graph.layout.rows[9].segments = vec![
            segment(Through, MAX_VISIBLE_LANES, MAX_VISIBLE_LANES), // Entirely right.
            segment(Through, 0, 0),                                 // Fully visible.
        ];

        let state = cx.new(|cx| AppState::new("wide".into(), Jobs::default(), cx));
        state.update(cx, |state, cx| {
            state.publish_graph(state.graph_revision(), Arc::new(graph), cx);
        });
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state(state.clone(), LIST_HEIGHT, window, cx)
        });
        let offset = 8.0 * ROW_HEIGHT + 18.0;
        view.update(cx, |view, cx| view.scroll_by(offset, cx));
        cx.run_until_parked();
        let report = view.read_with(cx, |view, _| view.last_render().clone());
        assert_eq!(report.offset, offset);
        assert!(report.first <= 7 && report.last > 9);
        assert_eq!(report.edge_paths, 3);
    }

    struct Pending {
        path: String,
        cancel: CancelToken,
        reply: mpsc::Sender<Result<RepoGraph, String>>,
    }

    fn controlled_loader() -> (GraphLoader, mpsc::Receiver<Pending>) {
        let (request_tx, request_rx) = mpsc::channel();
        let request_tx = Mutex::new(request_tx);
        let loader: GraphLoader = Arc::new(move |path, _query, cancel| {
            let (reply_tx, reply_rx) = mpsc::channel();
            request_tx
                .lock()
                .unwrap()
                .send(Pending {
                    path: path.display().to_string(),
                    cancel,
                    reply: reply_tx,
                })
                .unwrap();
            reply_rx.recv().unwrap()
        });
        (loader, request_rx)
    }

    fn pump_until(cx: &mut TestAppContext, mut done: impl FnMut(&TestAppContext) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !done(cx) {
            assert!(
                Instant::now() < deadline,
                "timed out pumping the GPUI executor"
            );
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Release/terminate superseded workers before asserting that their late
    /// result had no effect. Fake-clock pumping alone can finish before the OS
    /// worker has even returned from the loader, so this also waits on the
    /// real worker handles and then drains one final foreground delivery.
    fn drain_workers(cx: &mut TestAppContext, jobs: &Jobs) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !jobs.is_finished() {
            assert!(
                Instant::now() < deadline,
                "superseded workers did not terminate within 2 s"
            );
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn current_loader_failure_leaves_the_error_state(cx: &mut TestAppContext) {
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("fixture-repo".into(), jobs.clone(), cx));
        let loader: GraphLoader = Arc::new(|_, _, _| Err("fixture load failed".into()));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });
        pump_until(cx, |cx| {
            view.read_with(cx, |view, _| view.load_error().is_some())
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.load_error().map(str::to_string)),
            Some("fixture load failed".to_string())
        );
        assert_eq!(view.read_with(cx, |view, _| view.total_rows()), 0);
    }

    #[gpui::test]
    fn stale_success_after_repo_switch_is_harmless(cx: &mut TestAppContext) {
        let (loader, requests) = controlled_loader();
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("repo-a".into(), jobs.clone(), cx));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });

        let a = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("load A must start");
        assert_eq!(a.path, "repo-a");
        assert!(!a.cancel.is_cancelled());

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        let b = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("load B must replace A");
        assert_eq!(b.path, "repo-b");
        assert!(
            a.cancel.is_cancelled(),
            "replacement must signal the old worker"
        );

        b.reply
            .send(Ok(fixture_graph(
                "repo-b",
                &[("b", "b-first"), ("b2", "b-second")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state
                    .graph()
                    .is_some_and(|graph| graph.repo_label == "repo-b")
            })
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("b".to_string())
        );

        // A late success must not overwrite B, its selection or the error slot.
        // Release the blocked worker, prove it actually terminated, and only
        // then drain/deliver so the assertion covers the real stale attempt.
        a.reply
            .send(Ok(fixture_graph("repo-a", &[("a", "stale")])))
            .unwrap();
        drain_workers(cx, &jobs);
        assert!(
            jobs.is_finished(),
            "stale success worker must have terminated"
        );
        assert_eq!(
            state.read_with(cx, |state, _| {
                state
                    .graph()
                    .map(|graph| (graph.repo_label.clone(), graph.commits.len()))
            }),
            Some(("repo-b".to_string(), 2))
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("b".to_string())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.load_error().map(str::to_string)),
            None
        );
    }

    #[gpui::test]
    fn refresh_keeps_the_selected_oid_when_it_moves_rows(cx: &mut TestAppContext) {
        let (loader, requests) = controlled_loader();
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("repo-a".into(), jobs.clone(), cx));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });

        let first = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("initial load must start");
        first
            .reply
            .send(Ok(fixture_graph(
                "repo-a",
                &[("a", "first"), ("b", "second")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state.graph().is_some_and(|graph| graph.commits.len() == 2)
            })
        });
        assert_eq!(view.read_with(cx, |view, _| view.selected()), 0);
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );

        state.update(cx, |state, cx| state.refresh_graph(cx));
        let second = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("refresh must start a replacement");
        second
            .reply
            .send(Ok(fixture_graph(
                "repo-a",
                &[("b", "second"), ("a", "first")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state.graph().is_some_and(|graph| {
                    graph
                        .commits
                        .first()
                        .is_some_and(|commit| commit.hash == "b")
                })
            })
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );
        pump_until(cx, |cx| view.read_with(cx, |view, _| view.selected()) == 1);
        assert_eq!(view.read_with(cx, |view, _| view.last_render().selected), 1);
    }

    #[gpui::test]
    fn click_from_a_stale_frame_is_rejected_by_its_drawn_revision(cx: &mut TestAppContext) {
        let (loader, requests) = controlled_loader();
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("repo-a".into(), jobs.clone(), cx));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });

        let first = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("initial load must start");
        first
            .reply
            .send(Ok(fixture_graph(
                "repo-a",
                &[("a", "first"), ("b", "second")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state.graph().is_some_and(|graph| graph.commits.len() == 2)
            })
        });

        state.update(cx, |state, cx| state.refresh_graph(cx));
        let second = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("refresh must start a replacement");
        second
            .reply
            .send(Ok(fixture_graph(
                "repo-a",
                &[("b", "second"), ("a", "first")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state.graph().is_some_and(|graph| {
                    graph
                        .commits
                        .first()
                        .is_some_and(|commit| commit.hash == "b")
                })
            })
        });

        let revision = state.read_with(cx, |state, _| state.graph_revision());
        assert_eq!(revision, 2);
        let epoch = state.read_with(cx, |state, _| state.selection_epoch());
        // Revision 1 drew row 0 as "a"; revision 2 drew it as "b". The stale
        // hook must be rejected rather than stamping row 0 with revision 2.
        view.update(cx, |view, cx| view.select_index(1, 0, cx));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selection_epoch()),
            epoch,
            "a stale click must not change selection"
        );
        assert_eq!(view.read_with(cx, |view, _| view.selected()), 1);

        // Keyboard/current-frame selection still uses the live revision.
        view.update(cx, |view, cx| view.select_index(revision, 0, cx));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("b".to_string())
        );
        assert_eq!(view.read_with(cx, |view, _| view.selected()), 0);
    }

    #[gpui::test]
    fn stale_failure_after_same_path_refresh_is_harmless(cx: &mut TestAppContext) {
        let (loader, requests) = controlled_loader();
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("repo-a".into(), jobs.clone(), cx));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });

        let a = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("initial load must start");
        state.update(cx, |state, cx| state.refresh_graph(cx));
        let b = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("refresh must start a replacement");
        assert_eq!(a.path, b.path);
        assert!(a.cancel.is_cancelled());

        b.reply
            .send(Ok(fixture_graph("repo-a", &[("n1", "new one")])))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state
                    .graph()
                    .is_some_and(|graph| graph.commits.first().is_some_and(|c| c.hash == "n1"))
            })
        });

        // Release the blocked worker, prove it actually terminated, and only
        // then drain/deliver so the assertion covers the real stale attempt.
        a.reply.send(Err("stale load failed".into())).unwrap();
        drain_workers(cx, &jobs);
        assert!(
            jobs.is_finished(),
            "stale failure worker must have terminated"
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.load_error().map(str::to_string)),
            None
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("n1".to_string())
        );
    }

    #[gpui::test]
    fn failed_repository_switch_does_not_retain_the_old_rows(cx: &mut TestAppContext) {
        let (loader, requests) = controlled_loader();
        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new("repo-a".into(), jobs.clone(), cx));
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state_with_loader(state.clone(), LIST_HEIGHT, window, cx, loader.clone())
        });

        let a = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("initial load A must start");
        a.reply
            .send(Ok(fixture_graph(
                "repo-a",
                &[("a", "first"), ("a2", "second")],
            )))
            .unwrap();
        pump_until(cx, |cx| {
            state.read_with(cx, |state, _| {
                state.graph().is_some_and(|graph| graph.commits.len() == 2)
            })
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.total_rows()),
            2,
            "the old repository's real page is visible before the switch"
        );
        let revision_before = state.read_with(cx, |state, _| state.graph_revision());

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        let b = requests
            .recv_timeout(Duration::from_secs(2))
            .expect("the switch must start a load for the new binding");
        assert_eq!(b.path, "repo-b");
        pump_until(cx, |cx| view.read_with(cx, |view, _| view.total_rows()) == 0);
        assert!(
            state.read_with(cx, |state, _| state.graph()).is_none(),
            "the new binding does not supply the old snapshot"
        );

        // The new binding fails. The old page must not be painted under its
        // revision, and the failure must replace the list.
        b.reply.send(Err("repo-b failed".into())).unwrap();
        pump_until(cx, |cx| {
            view.read_with(cx, |view, _| view.load_error().is_some())
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.load_error().map(str::to_string)),
            Some("repo-b failed".to_string())
        );
        assert_eq!(
            view.read_with(cx, |view, _| view.total_rows()),
            0,
            "no old rows may survive a failed repository switch"
        );
        assert!(view.read_with(cx, |view, _| view.rows().is_empty()));
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision_before + 1
        );
        drain_workers(cx, &jobs);
    }

    #[gpui::test]
    fn end_at_a_grown_list_height_keeps_the_last_row_visible(cx: &mut TestAppContext) {
        // 200 rows at 24px = 4800px. A short list starts near the old end;
        // growing it moves the maximum offset up, so a stale offset would start
        // beyond the last row and render an empty page.
        let total = 200usize;
        let hashes = (0..total)
            .map(|index| format!("{index:040x}"))
            .collect::<Vec<_>>();
        let rows = hashes
            .iter()
            .map(|hash| (hash.as_str(), "commit"))
            .collect::<Vec<_>>();
        let graph = fixture_graph("height", &rows);
        let state = cx.new(|cx| AppState::new("height".into(), Jobs::default(), cx));
        state.update(cx, |state, cx| {
            state.publish_graph(state.graph_revision(), Arc::new(graph), cx);
        });
        let short_height = ROW_HEIGHT * 10.0;
        let (view, cx) = cx.add_window_view(|window, cx| {
            GraphView::for_state(state.clone(), short_height, window, cx)
        });
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.total_rows()), total);

        cx.simulate_keystrokes("end");
        cx.run_until_parked();
        assert_eq!(view.read_with(cx, |view, _| view.selected()), total - 1);
        let short_offset = view.read_with(cx, |view, _| view.offset());
        assert!(
            (short_offset - (total as f32 * ROW_HEIGHT - short_height)).abs() < 0.5,
            "End must scroll the last row to the bottom: {short_offset}"
        );

        // Increase the available height while the offset is at the old end.
        // 40 rows stays under the painter's ROW_CAP, so the selected row must
        // be inside the painted span.
        let tall_height = ROW_HEIGHT * 40.0;
        view.update(cx, |view, _| {
            view.set_available_height(tall_height + HEADER_HEIGHT + FOOTER_HEIGHT)
        });
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let list_height = view.read_with(cx, |view, _| view.list_height());
        let report = view.read_with(cx, |view, _| view.last_render().clone());
        assert!(
            report.offset <= total as f32 * ROW_HEIGHT - list_height + 0.5,
            "the offset must be clamped to the new maximum: {}",
            report.offset
        );
        assert!(
            report.total_rows > 0 && report.rows > 0,
            "the grown list must still paint rows after End"
        );
        assert_eq!(
            report.selected,
            total - 1,
            "clamping must not change the selected row"
        );
        assert!(
            report.selected >= report.first && report.selected < report.last,
            "the selected last row must remain inside the painted span: selected={} first={} last={} offset={} rows={}",
            report.selected,
            report.first,
            report.last,
            report.offset,
            report.rows
        );
    }

    #[gpui::test]
    fn closing_during_load_cancels_the_git_group(cx: &mut TestAppContext) {
        struct Fixture(PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let dir = std::env::temp_dir().join(format!(
            "treering-close-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir(&dir).unwrap();
        let fixture = Fixture(dir);
        let git = fixture.0.join("git");
        let pid_file = fixture.0.join("git.pid");
        // Write the fixture through a short-lived child so this test process
        // never holds the executable's write descriptor; a concurrent fork
        // inheriting it would make execve fail with ETXTBSY (see #24, #30).
        write_executable_via_child(
            &git,
            b"#!/bin/sh\n/bin/sleep 8 &\nprintf '%s\\n' \"$!\" > \"$0.pid\"\nwait\n",
        );

        let jobs = Jobs::default();
        let state = cx.new(|cx| AppState::new(fixture.0.clone(), jobs.clone(), cx));
        let observed: Arc<Mutex<Option<CancelToken>>> = Arc::new(Mutex::new(None));
        let loader_observed = observed.clone();
        let loader: GraphLoader = Arc::new(move |_path, _query, cancel| {
            *loader_observed.lock().unwrap() = Some(cancel.clone());
            let read = {
                let dir = fixture.0.clone();
                move |cancel| {
                    let excluded = [
                        "/usr/bin/git",
                        "/opt/homebrew/bin/git",
                        "/usr/local/bin/git",
                    ]
                    .into_iter()
                    .filter_map(|path| fs::canonicalize(path).ok())
                    .collect();
                    let env = DiscoveryEnv {
                        path: Some(dir.clone().into_os_string()),
                        excluded,
                    };
                    read_repo(&dir, 1, &env, cancel)
                }
            };
            read(cancel)
        });
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let state = state.clone();
                let loader = loader.clone();
                cx.new(|cx| {
                    GraphView::for_state_with_loader(state, LIST_HEIGHT, window, cx, loader)
                })
            })
            .unwrap()
        });

        let deadline = Instant::now() + Duration::from_secs(2);
        let pid = loop {
            if let Ok(pid) = fs::read_to_string(&pid_file) {
                if let Ok(pid) = pid.trim().parse::<u32>() {
                    break pid.to_string();
                }
            }
            assert!(Instant::now() < deadline, "Git fixture did not start");
            std::thread::sleep(Duration::from_millis(5));
        };

        let token = observed
            .lock()
            .unwrap()
            .clone()
            .expect("loader token recorded");
        assert!(
            !jobs.is_finished(),
            "the Git worker must still be registered before close"
        );
        let before_close = Instant::now();
        window
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        assert!(
            before_close.elapsed() < Duration::from_millis(500),
            "close blocked on Git"
        );
        assert!(
            token.is_cancelled(),
            "window release must signal cancellation"
        );
        // The worker, not the later join, must stop the Git group. Joining would
        // otherwise mask a worker that only exits when the fixture sleeps out.
        let worker_deadline = before_close + Duration::from_secs(2);
        while !jobs.is_finished() {
            assert!(
                Instant::now() < worker_deadline,
                "graph worker did not stop within 2 s of window close"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        jobs.join_after_exit();
        let output = std::process::Command::new("/bin/ps")
            .args(["-o", "stat=", "-p", &pid])
            .output()
            .unwrap();
        let state_text = String::from_utf8_lossy(&output.stdout);
        assert!(
            state_text.trim().is_empty() || state_text.trim().starts_with('Z'),
            "descendant still running: {state_text}"
        );
    }

    // Write the fixture executable from a short-lived child: the test process
    // must not hold the executable's write descriptor, because a concurrent
    // fork (a product spawn or another test) inherits it until that child
    // execs, and execve then fails with ETXTBSY (see #24, #30). Mirrors the
    // TestRepo::executable / executable_mode pattern in the core test helpers.
    fn write_executable_via_child(path: &std::path::Path, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        use std::process::{Command, Stdio};

        // The child reads from a regular file, never a pipe: macOS creates
        // pipes with a non-atomic CLOEXEC fcntl, so a concurrent fork can
        // inherit the write end and keep `cat` waiting for EOF after its exec.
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
