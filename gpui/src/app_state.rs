//! Shared per-window UI state for the independent GPUI mounts.
//!
//! [`AppState`] is the only cross-feature contract. It owns the window's
//! session identity (`repo_id`/`query_id`), selection target, graph request and
//! confirmed preferences. Panels read through getters and mutate only through
//! the commands below; every published core page is generation-checked before
//! it becomes visible.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{Context, EventEmitter, Point, Pixels, Task};
use treering_core::git::NativeRef;
use treering_core::notice::Notice;
use treering_core::service::PreparedProjectOpen;
use treering_core::types::{
    GraphOptions, GraphResult, GraphSelection, LoadGraphRequest, Preferences,
    PreferencesPatch, RepoViewResult, RepoViewSaveHandle, SavedBranchFilter, SavedFilterMode,
    SavedRepoView, UpdateRepoViewRequest, ViewColumnWidths, ViewStatePatch, Warning,
};

use crate::data::{
    GraphQuery, LoadedGraph, RepoGraph, append_graph_page, format_date_only,
    repo_graph_from_result,
};
use crate::jobs::{JobError, JobSlot, Jobs};
pub use crate::session::{CoreSession, RepoSession, StorageMode};

/// The quiet period that coalesces repository-watch notices into one refresh.
const REFRESH_DEBOUNCE: Duration = Duration::from_millis(300);
/// The core graph loader accepts at most this many rows in one request.
const CORE_GRAPH_MAX: usize = 100_000;
/// Prefix of the retained-page refresh failure shown in the status footer.
pub const REFRESH_FAILURE_PREFIX: &str = "Repository changed; refresh failed: ";
pub const STALE_WRITE_GUIDANCE: &str =
    "Writes are disabled until the graph is refreshed. If refresh fails, use Retry in the status line.";

/// Debug-only rendezvous for a first-read view restore worker. It lets a test
/// perform a concurrent edit while the store read is provably still running.
/// Every method is bounded, so a forgotten gate can never wedge a worker.
#[cfg(debug_assertions)]
#[derive(Default)]
pub struct ViewRestoreGate {
    state: std::sync::Mutex<(bool, bool)>,
    cv: std::sync::Condvar,
}

#[cfg(debug_assertions)]
impl ViewRestoreGate {
    /// Called on the restore worker before its store read.
    pub(crate) fn wait(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.0 = true;
        self.cv.notify_all();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !state.1 {
            let now = std::time::Instant::now();
            if now >= deadline {
                return;
            }
            let left = deadline - now;
            let (guard, timeout) = self
                .cv
                .wait_timeout(state, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if timeout.timed_out() {
                return;
            }
        }
    }

    /// Called on the test thread: blocks until the restore worker reached the
    /// gate, so the subsequent edit happens strictly after the store read
    /// started and strictly before it is delivered.
    pub fn wait_until_reached(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !state.0 {
            let now = std::time::Instant::now();
            assert!(now < deadline, "the view restore worker never reached the test gate");
            let left = deadline - now;
            let (guard, timeout) = self
                .cv
                .wait_timeout(state, left)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            assert!(!timeout.timed_out(), "the view restore worker never reached the test gate");
        }
    }

    /// Let the blocked restore worker continue. Later restores pass through.
    pub fn open(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.1 = true;
        self.cv.notify_all();
    }
}

enum RefreshRead {
    Graph(LoadedGraph),
    Reopen(PreparedProjectOpen),
}

/// One lightweight commit-row display configuration. The formatter is a plain
/// function, so switching it never touches core or starts a graph read.
#[derive(Clone, Copy, Debug)]
pub struct GraphDisplay {
    pub show_author: bool,
    pub show_date: bool,
    pub format_date: fn(i64) -> String,
}

impl Default for GraphDisplay {
    fn default() -> Self {
        Self {
            show_author: true,
            show_date: true,
            format_date: format_date_only,
        }
    }
}

/// One addressable row identity. Stash and uncommitted rows are defined here so
/// later waves share the same selection type, but T5 only renders commit rows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowTarget {
    Commit { oid: String },
    Stash { stash_id: String },
    Uncommitted,
}

impl RowTarget {
    pub fn commit_oid(&self) -> Option<&str> {
        match self {
            Self::Commit { oid } => Some(oid),
            Self::Stash { .. } | Self::Uncommitted => None,
        }
    }
}

/// A commit/ref context-menu request emitted by [`AppState`]. It carries the
/// exact row identity and optionally the exact raw ref bytes.
#[derive(Clone, Debug)]
pub struct ContextTarget {
    pub repo_epoch: u64,
    pub graph_revision: u64,
    pub target: RowTarget,
    pub raw_ref: Option<Vec<u8>>,
    pub position: Point<Pixels>,
}

impl ContextTarget {
    pub fn commit_oid(&self) -> Option<&str> {
        self.target.commit_oid()
    }
}

/// One graph request selection. `ref_ids` are retained query identities; `names`
/// and `globs` are resolved by core against the same immutable ref snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GraphSelectionRequest {
    All,
    Head,
    Branches {
        ref_ids: Vec<String>,
        names: Vec<String>,
        globs: Vec<String>,
    },
}

impl GraphSelectionRequest {
    pub fn to_core(&self) -> GraphSelection {
        match self {
            Self::All => GraphSelection::All,
            Self::Head => GraphSelection::Head,
            Self::Branches {
                ref_ids,
                names,
                globs,
            } => GraphSelection::Branches {
                ref_ids: ref_ids.clone(),
                names: names.clone(),
                globs: globs.clone(),
            },
        }
    }
}

/// The v2 graph request shared by the find toolbar and the graph view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRequest {
    pub selection: GraphSelectionRequest,
    pub options: GraphOptions,
}

impl Default for GraphRequest {
    fn default() -> Self {
        Self {
            selection: GraphSelectionRequest::All,
            options: treering_core::settings::graph_options(&Preferences::default(), None, None),
        }
    }
}

pub use crate::session::ActionIntent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelKind {
    Preferences,
    RepositorySettings,
    About,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusMessage {
    pub text: String,
    pub tone: StatusTone,
    pub epoch: u64,
}

/// Typed window events. `ContextTarget` stays a separate event so existing
/// panels keep their narrow subscription.
#[derive(Clone, Debug)]
pub enum AppEvent {
    PreferencesChanged {
        epoch: u64,
        reload_graph: bool,
    },
    RepoChanged {
        generation: u64,
    },
    PromptPending {
        generation: u64,
    },
    ActionRequested(ActionIntent),
    OpenPanel(PanelKind),
    ActionRunningChanged(bool),
    StatusChanged,
}

/// One window's shared state. The graph entity and every mounted panel observe
/// this entity; no panel holds another panel's entity.
pub struct AppState {
    path: PathBuf,
    has_repo: bool,
    startup_path: Option<PathBuf>,
    startup_error: Option<String>,
    auto_load_projects: bool,
    repo_epoch: u64,
    selected_oid: Option<String>,
    selected_target: Option<RowTarget>,
    selection_epoch: u64,
    graph: Option<Arc<RepoGraph>>,
    core_graph: Option<Arc<GraphResult>>,
    native_refs: Vec<NativeRef>,
    graph_revision: u64,
    published_graph_revision: Option<u64>,
    graph_query: GraphQuery,
    graph_request: GraphRequest,
    requested_raw_refs: Vec<Vec<u8>>,
    /// The current raw refs came from a saved view and have not yet resolved
    /// against a live catalog in this binding. The next read must use the
    /// saved-identity path, because no retained query exists to validate them.
    requested_saved_refs: bool,
    display: GraphDisplay,
    display_epoch: u64,
    jobs: Jobs,
    session: Option<Arc<CoreSession>>,
    session_unavailable: bool,
    repo_session: Option<RepoSession>,
    preferences: Preferences,
    preferences_epoch: u64,
    compare: Option<(RowTarget, RowTarget)>,
    more_available: bool,
    limit_reached: bool,
    loading_more: bool,
    graph_stale: bool,
    refresh_failure: Option<String>,
    notice_revision: u64,
    refresh_dirty: bool,
    refresh_debounce: u64,
    refresh_in_flight: bool,
    repo_switch_pending: bool,
    graph_load_claim: Option<u64>,
    refresh_slot: JobSlot,
    refresh_task: Option<Task<()>>,
    /// T16 per-repository view persistence. The slot map and its per-repo
    /// debounce survive repository switches; only the active binding resets.
    view_state: crate::view_state::ViewStateController,
    /// The one serialized view save worker. A pending save for A can finish
    /// through its captured handle after the page switches to B.
    view_save_slot: JobSlot,
    view_save_in_flight: Option<crate::view_state::ViewSaveJob>,
    #[cfg(debug_assertions)]
    refresh_reads: u64,
    #[cfg(debug_assertions)]
    view_restores: u64,
    #[cfg(debug_assertions)]
    view_saves: u64,
    #[cfg(debug_assertions)]
    graph_loads: u64,
    /// Debug-only seam: holds one restore worker at a known point so a test
    /// can perform a concurrent edit deterministically. Production builds
    /// compile both the gate and its check out.
    #[cfg(debug_assertions)]
    view_restore_gate: Option<std::sync::Arc<ViewRestoreGate>>,
    status: Option<StatusMessage>,
    status_epoch: u64,
    action_running: bool,
    more_slot: JobSlot,
    _notice_task: Option<Task<()>>,
}

impl EventEmitter<ContextTarget> for AppState {}
impl EventEmitter<AppEvent> for AppState {}

impl AppState {
    /// Open a window around a repository that is already known.
    pub fn new(path: PathBuf, jobs: Jobs, cx: &mut Context<Self>) -> Self {
        Self::with_startup(path, true, None, true, None, jobs, cx)
    }

    /// Window construction with an explicit project-autoload policy. Production
    /// windows load the saved list; graph/feature test windows do not open the
    /// user's application-data directory.
    pub(crate) fn new_window(
        path: PathBuf,
        auto_load_projects: bool,
        jobs: Jobs,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_startup(path, true, None, auto_load_projects, None, jobs, cx)
    }

    /// Open a window before a repository is selected. `startup` is an optional
    /// command-line project folder for the sidebar to register; the graph stays
    /// in its empty-selection state until a repository is opened.
    pub fn new_launch(startup: Option<PathBuf>, jobs: Jobs, cx: &mut Context<Self>) -> Self {
        Self::with_startup(PathBuf::new(), false, startup, true, None, jobs, cx)
    }

    /// Production launch carries the one application session.
    pub fn new_launch_with_session(
        startup: Option<PathBuf>,
        session: Arc<CoreSession>,
        jobs: Jobs,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_startup(PathBuf::new(), false, startup, true, Some(session), jobs, cx)
    }

    #[allow(clippy::too_many_arguments)]
    fn with_startup(
        path: PathBuf,
        has_repo: bool,
        startup_path: Option<PathBuf>,
        auto_load_projects: bool,
        session: Option<Arc<CoreSession>>,
        jobs: Jobs,
        cx: &mut Context<Self>,
    ) -> Self {
        let preferences = session
            .as_ref()
            .map(|session| session.preferences())
            .unwrap_or_default();
        let graph_request = GraphRequest {
            selection: GraphSelectionRequest::All,
            options: preferences.graph_options(),
        };
        if session.is_some() {
            // T7: do not force session graph limits; let the session graph reflect
            // the user's graph options (stashes, uncommitted, untracked). The
            // core graph_options function already applies repository-level
            // overrides, so the flags are wired correctly for initial load,
            // refresh, and More paths.
        }
        let graph_query = GraphQuery {
            options: graph_request.options.clone(),
            branches: None,
        };
        let display = GraphDisplay {
            show_author: preferences.rows.show_author,
            show_date: preferences.rows.show_date,
            format_date: format_date_only,
        };
        let notice_task = session.as_ref().and_then(|session| {
            let receiver = session.take_notice_receiver()?;
            let jobs = jobs.clone();
            Some(cx.spawn(async move |this, cx| {
                loop {
                    if jobs.is_shutdown() {
                        return;
                    }
                    match receiver.try_recv() {
                        Ok(notice) => {
                            let _ = this.update(cx, |state, cx| state.on_core_notice(notice, cx));
                        }
                        Err(std::sync::mpsc::TryRecvError::Empty) => {}
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                    }
                    cx.background_executor()
                        .timer(Duration::from_millis(20))
                        .await;
                }
            }))
        });
        Self {
            path,
            has_repo,
            startup_path,
            startup_error: None,
            auto_load_projects,
            repo_epoch: 1,
            selected_oid: None,
            selected_target: None,
            selection_epoch: 0,
            graph: None,
            core_graph: None,
            native_refs: Vec::new(),
            graph_revision: 1,
            published_graph_revision: None,
            graph_query,
            graph_request,
            requested_raw_refs: Vec::new(),
            requested_saved_refs: false,
            display,
            display_epoch: 0,
            jobs,
            session,
            session_unavailable: false,
            repo_session: None,
            preferences,
            preferences_epoch: 0,
            compare: None,
            more_available: false,
            limit_reached: false,
            loading_more: false,
            graph_stale: false,
            refresh_failure: None,
            notice_revision: 0,
            refresh_dirty: false,
            refresh_debounce: 0,
            refresh_in_flight: false,
            repo_switch_pending: false,
            graph_load_claim: None,
            refresh_slot: JobSlot::default(),
            refresh_task: None,
            view_state: crate::view_state::ViewStateController::default(),
            view_save_slot: JobSlot::default(),
            view_save_in_flight: None,
            #[cfg(debug_assertions)]
            refresh_reads: 0,
            #[cfg(debug_assertions)]
            view_restores: 0,
            #[cfg(debug_assertions)]
            view_saves: 0,
            #[cfg(debug_assertions)]
            graph_loads: 0,
            #[cfg(debug_assertions)]
            view_restore_gate: None,
            status: None,
            status_epoch: 0,
            action_running: false,
            more_slot: JobSlot::default(),
            _notice_task: notice_task,
        }
    }

    pub fn requested_path(&self) -> &Path {
        &self.path
    }

    pub fn has_repo(&self) -> bool {
        self.has_repo
    }

    /// Whether production windows load the saved project list as soon as they
    /// mount. Narrow feature and graph tests construct the state without that
    /// owner.
    pub fn should_auto_load_projects(&self) -> bool {
        self.auto_load_projects
    }

    /// The effective T16 view for the current repository. Before the first
    /// restore it is the defaults, never stale state from the previous repo.
    pub fn repository_view(&self) -> SavedRepoView {
        self.view_state.view()
    }

    pub fn view_epoch(&self) -> u64 {
        self.view_state.view_epoch()
    }

    pub fn view_columns(&self) -> ViewColumnWidths {
        self.view_state.columns()
    }

    /// A saved repository view has been adopted for the current binding.
    pub fn has_restored_view(&self) -> bool {
        self.view_state.is_restored()
    }

    /// Global preferences plus the current repository's restored overrides.
    pub fn effective_graph_options(&self) -> GraphOptions {
        if self.view_state.is_restored() {
            self.view_state.view().graph_options(&self.preferences)
        } else {
            self.preferences.graph_options()
        }
    }

    /// Per-repository file view wins over the global default; `Default` means
    /// this repository has no override yet.
    pub fn effective_file_view(&self) -> treering_core::types::FileViewType {
        match self.view_state.file_view() {
            treering_core::types::FileViewType::Default => match self.preferences.details.file_view {
                treering_core::types::FileView::Tree => treering_core::types::FileViewType::Tree,
                treering_core::types::FileView::List => treering_core::types::FileViewType::List,
            },
            value => value,
        }
    }

    /// Whether the first read for this binding still must restore the saved
    /// view. Only the graph view calls this, once per repository epoch.
    pub(crate) fn begin_view_restore(&mut self) -> Option<ViewStatePatch> {
        let patch = self.view_state.begin_restore(self.repo_epoch)?;
        #[cfg(debug_assertions)]
        {
            self.view_restores = self.view_restores.wrapping_add(1);
        }
        Some(patch)
    }

    /// A restore is claimed for this binding but has not completed. The graph
    /// view must hold its claimed read instead of reading the pre-restore
    /// request while the store read is still in flight.
    pub(crate) fn view_restore_pending(&self) -> bool {
        self.view_state.restore_pending()
    }

    /// Debug-only: install a gate that holds the next restore worker until the
    /// test has performed its concurrent edit. Every later restore passes it.
    #[cfg(debug_assertions)]
    pub fn install_view_restore_gate(&mut self) -> std::sync::Arc<ViewRestoreGate> {
        let gate = std::sync::Arc::new(ViewRestoreGate::default());
        self.view_restore_gate = Some(gate.clone());
        gate
    }

    #[cfg(debug_assertions)]
    pub(crate) fn view_restore_gate(&self) -> Option<std::sync::Arc<ViewRestoreGate>> {
        self.view_restore_gate.clone()
    }

    /// Publish one restored repository view. The caller starts the page read
    /// from the now-effective request after this returns, so an edit that
    /// arrived while the restore was in flight is preserved and not replaced
    /// by the older values captured when the restore began.
    pub(crate) fn adopt_restored_view(
        &mut self,
        epoch: u64,
        view: SavedRepoView,
        handle: Option<RepoViewSaveHandle>,
        warnings: Vec<Warning>,
        cx: &mut Context<Self>,
    ) -> bool {
        if epoch != self.repo_epoch {
            return false;
        }
        let path = self.path.clone();
        let label = self.repository_label();
        let Some(adopted) = self.view_state.adopt_restore(epoch, path, view, handle, label) else {
            return false;
        };
        let filter = adopted.branch_filter.clone();
        let options = adopted.graph_options(&self.preferences);
        let selection = match filter.mode {
            SavedFilterMode::All => GraphSelectionRequest::All,
            SavedFilterMode::Head => GraphSelectionRequest::Head,
            SavedFilterMode::Branches if filter.refs.is_empty() && filter.globs.is_empty() => {
                // A malformed record can carry a branch mode with no criteria.
                // Never send that empty request to core.
                GraphSelectionRequest::All
            }
            SavedFilterMode::Branches => GraphSelectionRequest::Branches {
                ref_ids: Vec::new(),
                names: Vec::new(),
                globs: filter.globs.clone(),
            },
        };
        let saved_refs = matches!(selection, GraphSelectionRequest::Branches { .. });
        if self.graph_query.branches.is_none() {
            self.requested_raw_refs = if saved_refs { filter.refs.clone() } else { Vec::new() };
            self.requested_saved_refs = saved_refs && !self.requested_raw_refs.is_empty();
            self.graph_request = GraphRequest { selection, options: options.clone() };
            self.graph_query.options = options;
            self.graph_query.branches = None;
        } else {
            // A raw query set explicitly while the restore was in flight is
            // newer than the saved view. Keep its selection, raw identities and
            // options; only the repository's in-memory view and save handle are
            // adopted, so the next read still obeys the user's request.
            self.requested_saved_refs = false;
        }
        if !warnings.is_empty() {
            let mut message = String::from("Saved repository view: ");
            let mut first = true;
            for warning in &warnings {
                if !first {
                    message.push(' ');
                }
                first = false;
                message.push_str(&warning.message);
            }
            self.post_status(message, StatusTone::Info, cx);
        }
        // A pre-existing unsaved edit overlays the restore and still needs its
        // one debounce; a clean restore never schedules a save.
        if let Some((path, token)) = self.view_state.arm_active() {
            self.schedule_view_debounce(path, token, cx);
        }
        cx.notify();
        true
    }

    /// After the restored first read resolved the saved filter, replace the
    /// request with the effective surviving criteria in the same revision/epoch
    /// that publishes the page. The page stays gated by the caller.
    pub(crate) fn apply_restored_filter(
        &mut self,
        epoch: u64,
        revision: u64,
        filter: SavedBranchFilter,
        warnings: Vec<Warning>,
        cx: &mut Context<Self>,
    ) {
        if epoch != self.repo_epoch || revision != self.graph_revision {
            return;
        }
        let selection = match filter.mode {
            SavedFilterMode::All => GraphSelectionRequest::All,
            SavedFilterMode::Head => GraphSelectionRequest::Head,
            SavedFilterMode::Branches => GraphSelectionRequest::Branches {
                ref_ids: Vec::new(),
                names: Vec::new(),
                globs: filter.globs.clone(),
            },
        };
        if matches!(selection, GraphSelectionRequest::Branches { .. }) {
            self.requested_raw_refs = filter.refs.clone();
        } else {
            self.requested_raw_refs.clear();
        }
        if let Some((path, token)) = self
            .view_state
            .set_effective_filter(filter, !warnings.is_empty())
        {
            self.schedule_view_debounce(path, token, cx);
        }
        self.graph_request.selection = selection;
        if !warnings.is_empty() {
            let mut message = String::from("Saved repository filter: ");
            for warning in warnings {
                message.push_str(&warning.message);
                message.push(' ');
            }
            self.post_status(message.trim_end().to_string(), StatusTone::Info, cx);
        }
    }

    /// Release a read claim when a restore or read must not start its page.
    pub(crate) fn release_graph_load_claim(&mut self, graph_revision: u64) {
        if graph_revision == self.graph_revision {
            self.graph_load_claim = None;
        }
    }

    /// The first restore failed before any view was adopted. The one attempt is
    /// still consumed for this binding, and the warning is attributed to it.
    pub(crate) fn report_view_restore_failure(&mut self, epoch: u64, message: String, cx: &mut Context<Self>) {
        if epoch != self.repo_epoch {
            return;
        }
        self.post_status(
            format!("Saved repository view could not be read: {message}. Using defaults."),
            StatusTone::Info,
            cx,
        );
    }

    pub(crate) fn abandon_view_restore(&mut self, epoch: u64) {
        self.view_state.abandon_restore(epoch);
    }

    /// A restore landed after the page moved away. Only the save capability
    /// is retained with its own slot; no request, page or visible view changes.
    pub(crate) fn capture_stale_view_restore(
        &mut self,
        _epoch: u64,
        path: PathBuf,
        _view: SavedRepoView,
        handle: Option<RepoViewSaveHandle>,
    ) {
        self.view_state.capture_stale(path, handle);
    }

    /// Record one accepted branch filter change for the current repository.
    pub fn note_view_filter(&mut self, filter: SavedBranchFilter, cx: &mut Context<Self>) {
        self.note_view_patch(ViewStatePatch { branch_filter: Some(filter), ..ViewStatePatch::default() }, cx);
    }

    /// Record one accepted graph option field change and reload with the
    /// effective options. The controller overlays the patch on the restored
    /// view so a repository override is not lost to a global preference.
    pub fn note_view_options(&mut self, patch: ViewStatePatch, cx: &mut Context<Self>) {
        self.record_view_patch(patch, cx);
        let options = self.effective_graph_options();
        if options != self.graph_request.options {
            self.graph_request.options = options.clone();
            self.graph_query.options = options;
            self.invalidate_request(cx);
        } else {
            cx.notify();
        }
    }

    fn record_view_patch(&mut self, patch: ViewStatePatch, cx: &mut Context<Self>) -> bool {
        if patch.is_empty() {
            return false;
        }
        let path = self.path.clone();
        let label = self.repository_label();
        let Some((token, has_handle)) =
            self.view_state.note_edit(self.repo_epoch, path.clone(), label, patch)
        else {
            return false;
        };
        if has_handle {
            self.schedule_view_debounce(path, token, cx);
        } else {
            // Read-only windows keep the in-memory value and never touch disk.
            cx.notify();
        }
        true
    }

    /// Record one user column adjustment. `epoch` is captured by the graph
    /// frame so a stale drag callback is refused before it can enqueue.
    pub fn note_view_columns(&mut self, epoch: u64, columns: ViewColumnWidths, cx: &mut Context<Self>) -> bool {
        if epoch != self.repo_epoch {
            return false;
        }
        self.note_view_patch(ViewStatePatch { columns: Some(columns), ..ViewStatePatch::default() }, cx);
        true
    }

    /// Record one user file-view change for the repository that rendered it.
    pub fn note_view_file_view(&mut self, epoch: u64, file_view: treering_core::types::FileViewType, cx: &mut Context<Self>) -> bool {
        if epoch != self.repo_epoch {
            return false;
        }
        self.note_view_patch(ViewStatePatch { file_view: Some(file_view), ..ViewStatePatch::default() }, cx);
        true
    }

    fn note_view_patch(&mut self, patch: ViewStatePatch, cx: &mut Context<Self>) {
        if patch.is_empty() {
            return;
        }
        self.record_view_patch(patch, cx);
    }

    fn schedule_view_debounce(&mut self, path: PathBuf, token: u64, cx: &mut Context<Self>) {
        let timer_path = path.clone();
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(crate::view_state::VIEW_SAVE_DEBOUNCE)
                .await;
            let _ = this.update(cx, |state, cx| {
                state.view_debounce_fired(timer_path, token, cx)
            });
        });
        self.view_state.set_timer_task(&path, task);
    }

    fn view_debounce_fired(&mut self, path: PathBuf, token: u64, cx: &mut Context<Self>) {
        let fired = self.app_fired_token_matches(&path, token);
        if !fired {
            return;
        }
        let Some(job) = self.view_state.mark_timer_fired(path, token) else {
            return;
        };
        if self.view_save_in_flight.is_some() {
            self.view_state.queue_job(job);
        } else {
            self.start_view_save(job, cx);
        }
    }

    fn app_fired_token_matches(&self, path: &Path, token: u64) -> bool {
        // The controller is the source of truth: a timer whose token was
        // replaced while it was waiting must not enqueue an older revision.
        self.view_state.token_matches(path, token)
    }

    fn start_view_save(&mut self, job: crate::view_state::ViewSaveJob, cx: &mut Context<Self>) {
        if self.view_save_in_flight.is_some() {
            self.view_state.queue_job(job);
            return;
        }
        let Some(session) = self.session.clone() else {
            self.view_state.save_failed(&job);
            return;
        };
        let service = session.service().clone();
        let delivered = job.clone();
        let request = UpdateRepoViewRequest {
            request_id: "view-save".into(),
            handle: job.handle.clone(),
            patch: job.patch.clone(),
        };
        #[cfg(debug_assertions)]
        {
            self.view_saves = self.view_saves.wrapping_add(1);
        }
        self.view_save_in_flight = Some(job);
        self.view_save_slot.start(
            &self.jobs,
            cx,
            move |_| service.save_repo_view(request).map_err(|error| error.message),
            move |state, result, cx| state.finish_view_save(delivered, result, cx),
        );
    }

    fn finish_view_save(
        &mut self,
        job: crate::view_state::ViewSaveJob,
        result: Result<Result<RepoViewResult, String>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if self.view_save_in_flight.as_ref() != Some(&job) {
            return;
        }
        self.view_save_in_flight = None;
        match result {
            Ok(Ok(saved)) => self.view_state.save_succeeded(&job, saved.view),
            Ok(Err(message)) => {
                self.view_state.save_failed(&job);
                self.post_status(
                    format!("View state for {} was not saved: {message}", job.label),
                    StatusTone::Error,
                    cx,
                );
            }
            Err(JobError::Shutdown) => {}
            Err(error) => {
                let message = match error {
                    JobError::Spawn(message) => message,
                    JobError::Disconnected => "the background view worker disconnected".into(),
                    JobError::Shutdown => unreachable!(),
                };
                self.view_state.save_failed(&job);
                self.post_status(
                    format!("View state for {} was not saved: {message}", job.label),
                    StatusTone::Error,
                    cx,
                );
            }
        }
        if let Some(next) = self.view_state.next_job() {
            self.start_view_save(next, cx);
        }
        cx.notify();
    }

    fn repository_label(&self) -> String {
        self.path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// The optional command-line project folder. The sidebar consumes it once.
    pub fn startup_path(&self) -> Option<&Path> {
        self.startup_path.as_deref()
    }

    /// Why the command-line project folder could not be registered. The graph
    /// area shows this while no repository is selected.
    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    pub fn report_startup_error(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.startup_error = Some(message.into());
        cx.notify();
    }

    pub fn jobs(&self) -> Jobs {
        self.jobs.clone()
    }

    /// The one application session. Feature tests without an installed session
    /// return `None` and keep the historical fixture path loaders.
    pub fn session(&self) -> Option<Arc<CoreSession>> {
        self.session.clone()
    }

    /// A production launch tried to bind the one session and failed. Feature
    /// mounts must not silently replace it with a second private service.
    pub fn session_unavailable(&self) -> bool {
        self.session_unavailable
    }

    pub fn mark_session_unavailable(&mut self, message: impl Into<String>, cx: &mut Context<Self>) {
        self.session_unavailable = true;
        self.startup_error = Some(message.into());
        cx.notify();
    }

    pub fn storage_mode(&self) -> StorageMode {
        if self.session_unavailable {
            return StorageMode::ReadOnly;
        }
        self.session
            .as_ref()
            .map(|session| session.storage_mode())
            .unwrap_or(StorageMode::Writable)
    }

    pub fn storage_error(&self) -> Option<&str> {
        self.session
            .as_ref()
            .and_then(|session| session.storage_error())
    }

    pub fn repo_epoch(&self) -> u64 {
        self.repo_epoch
    }

    pub fn repo_session(&self) -> Option<&RepoSession> {
        self.repo_session.as_ref()
    }

    pub fn graph_revision(&self) -> u64 {
        self.graph_revision
    }

    pub fn graph_query(&self) -> &GraphQuery {
        &self.graph_query
    }

    pub fn graph_request(&self) -> &GraphRequest {
        &self.graph_request
    }

    pub fn requested_raw_refs(&self) -> &[Vec<u8>] {
        &self.requested_raw_refs
    }

    pub(crate) fn requested_saved_refs(&self) -> bool {
        self.requested_saved_refs
    }

    pub fn selected_oid(&self) -> Option<&str> {
        self.selected_oid.as_deref()
    }

    pub fn selection(&self) -> Option<&RowTarget> {
        self.selected_target.as_ref()
    }

    pub fn selection_epoch(&self) -> u64 {
        self.selection_epoch
    }

    pub fn graph(&self) -> Option<Arc<RepoGraph>> {
        self.graph.clone()
    }

    /// The immutable captured core page that produced the displayed graph. It
    /// carries the query identity and the exact ref ids actions use.
    pub fn core_graph(&self) -> Option<Arc<GraphResult>> {
        self.core_graph.clone()
    }

    /// Query authority for new details reads. A visible retained page is not
    /// necessarily the page for the live graph revision.
    #[cfg_attr(test, allow(dead_code))] // unit tests substitute the production details mount
    pub(crate) fn current_details_page(&self) -> Option<(u64, &str, &str)> {
        let revision = self.published_graph_revision?;
        if revision != self.graph_revision || self.graph_stale {
            return None;
        }
        self.graph.as_ref()?;
        let page = self.core_graph.as_ref()?;
        let repo = self.repo_session.as_ref()?;
        (repo.query_id.as_deref() == Some(page.query_id.as_str()))
            .then_some((revision, repo.repo_id.as_str(), page.query_id.as_str()))
    }

    /// Exact native ref identities captured with the displayed graph.
    pub fn native_refs(&self) -> &[NativeRef] {
        &self.native_refs
    }

    pub fn display(&self) -> GraphDisplay {
        self.display
    }

    pub fn display_epoch(&self) -> u64 {
        self.display_epoch
    }

    pub fn preferences(&self) -> Preferences {
        self.preferences.clone()
    }

    pub fn preferences_epoch(&self) -> u64 {
        self.preferences_epoch
    }

    pub fn compare(&self) -> Option<&(RowTarget, RowTarget)> {
        self.compare.as_ref()
    }

    pub fn more_available(&self) -> bool {
        self.more_available
    }

    pub fn limit_reached(&self) -> bool {
        self.limit_reached
    }

    pub fn loading_more(&self) -> bool {
        self.loading_more
    }

    pub fn action_running(&self) -> bool {
        self.action_running
    }

    /// Whether the graph is stale because a core notice or an accepted write
    /// invalidated it. While this is true the actions panel refuses new writes
    /// and the status line points at Retry or the next automatic refresh.
    pub fn graph_stale(&self) -> bool {
        self.graph_stale
    }

    /// The retained-page refresh error, if the last refresh failed. While this
    /// is set the footer shows the exact message and a Retry action, and a
    /// successful publication clears it.
    pub fn refresh_failure(&self) -> Option<&str> {
        self.refresh_failure.as_deref()
    }

    /// Whether a notice or an action-end request is still waiting to refresh.
    /// This is the pending half of the policy; it is not a published result.
    pub fn refresh_pending(&self) -> bool {
        self.refresh_dirty
    }

    /// Test witness that exactly one read was claimed for coalesced notices.
    #[cfg(debug_assertions)]
    pub fn refresh_read_count(&self) -> u64 {
        self.refresh_reads
    }

    /// Test witness: claimed graph page reads for this window.
    #[cfg(debug_assertions)]
    pub fn graph_read_count(&self) -> u64 {
        self.graph_loads
    }

    /// Test witness: first-read repository view restores.
    #[cfg(debug_assertions)]
    pub fn view_restore_count(&self) -> u64 {
        self.view_restores
    }

    /// Test witness: debounced view saves started.
    #[cfg(debug_assertions)]
    pub fn view_save_count(&self) -> u64 {
        self.view_saves
    }

    pub fn status(&self) -> Option<&StatusMessage> {
        self.status.as_ref()
    }

    /// Claim one graph page read for `graph_revision`. The first caller receives
    /// the count the read must use; a second caller is refused until the read
    /// publishes or fails. A more-page read is also active, so it blocks a
    /// concurrent refresh.
    ///
    /// A refresh preserves the number of loaded commits, capped at the core
    /// maximum. An empty or first page uses the initial-count preference.
    pub fn begin_graph_load(&mut self, graph_revision: u64) -> Option<usize> {
        if !self.has_repo || graph_revision != self.graph_revision || self.graph_read_active() {
            return None;
        }
        self.graph_load_claim = Some(graph_revision);
        #[cfg(debug_assertions)]
        {
            self.graph_loads = self.graph_loads.wrapping_add(1);
        }
        Some(self.load_count())
    }

    fn load_count(&self) -> usize {
        self.core_graph
            .as_ref()
            .map(|graph| graph.commits.len())
            .filter(|&count| count != 0)
            .map(|count| count.min(CORE_GRAPH_MAX))
            .unwrap_or_else(|| {
                self.preferences
                    .paging
                    .initial_count
                    .clamp(1, CORE_GRAPH_MAX)
            })
    }

    fn graph_read_active(&self) -> bool {
        self.refresh_in_flight || self.graph_load_claim.is_some() || self.loading_more
    }

    /// Switch to a repository opened through the project registry.
    pub fn open_session_repo(
        &mut self,
        path: PathBuf,
        repo_id: String,
        query_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.path = path;
        self.has_repo = true;
        self.startup_error = None;
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        self.repo_session = Some(RepoSession {
            repo_id,
            query_id,
            generation: self.repo_epoch,
        });
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph_query.branches = None;
        // A new repository starts from its own saved view; never carry the
        // previous repository's filter, overrides or raw refs while loading.
        self.graph_request = GraphRequest {
            selection: GraphSelectionRequest::All,
            options: self.preferences.graph_options(),
        };
        self.graph_query.options = self.graph_request.options.clone();
        self.requested_raw_refs.clear();
        self.requested_saved_refs = false;
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.compare = None;
        self.more_slot.invalidate();
        self.reset_refresh_policy();
        let path = self.path.clone();
        let epoch = self.repo_epoch;
        self.view_state.begin_repo(path, epoch);
        self.set_selected_target(None);
        cx.notify();
    }

    /// Switch repositories without a core session. Used by headless fixtures and
    /// the T1 path-only fallback.
    pub fn open_repo(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if self.has_repo && path == self.path {
            return;
        }
        self.path = path;
        self.has_repo = true;
        self.startup_error = None;
        self.repo_session = None;
        self.repo_epoch = self.repo_epoch.wrapping_add(1);
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph_query.branches = None;
        self.graph_request = GraphRequest {
            selection: GraphSelectionRequest::All,
            options: self.preferences.graph_options(),
        };
        self.graph_query.options = self.graph_request.options.clone();
        self.requested_raw_refs.clear();
        self.requested_saved_refs = false;
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.compare = None;
        self.more_slot.invalidate();
        self.reset_refresh_policy();
        let path = self.path.clone();
        let epoch = self.repo_epoch;
        self.view_state.begin_repo(path, epoch);
        self.set_selected_target(None);
        cx.notify();
    }

    /// Drop every refresh wait owned by the previous repository binding: the
    /// debounce timer, a pending dirty flag, a claimed read and an in-flight
    /// retained-page refresh. A delayed notice for that binding was already
    /// rejected by the policy, so nothing from it may start a read here.
    fn reset_refresh_policy(&mut self) {
        self.graph_stale = false;
        self.refresh_failure = None;
        self.notice_revision = 0;
        self.refresh_dirty = false;
        self.refresh_debounce = 0;
        self.refresh_in_flight = false;
        self.repo_switch_pending = false;
        self.graph_load_claim = None;
        self.refresh_slot.invalidate();
        self.refresh_task = None;
    }

    /// Reload the current request. The previous snapshot is invalidated, but the
    /// selected target is retained until publication resolves it.
    pub fn refresh_graph(&mut self, cx: &mut Context<Self>) {
        if !self.has_repo {
            return;
        }
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.more_slot.invalidate();
        self.refresh_failure = None;
        self.graph_load_claim = None;
        self.cancel_refresh_wait();
        // The replacement has not retained either compare endpoint yet.
        self.ensure_compare_retained(cx);
        cx.notify();
    }

    /// Cancel a debounce or retained-page read that an explicit request
    /// replacement has made redundant. The new page load reads the same live
    /// repository, so a notice that arrived before it needs no second read.
    fn cancel_refresh_wait(&mut self) {
        self.refresh_dirty = false;
        self.refresh_debounce = 0;
        self.refresh_task = None;
        self.refresh_in_flight = false;
        self.refresh_slot.invalidate();
    }

    /// Refresh now. A failed retained-page refresh keeps its visible page and
    /// error until a retry succeeds; callers that already know the graph is
    /// stale use this explicit command, which still defers while an action or
    /// graph read owns the window.
    pub fn refresh_now(&mut self, cx: &mut Context<Self>) {
        if !self.has_repo {
            return;
        }
        if self.action_running || self.graph_read_active() {
            self.refresh_dirty = true;
            cx.notify();
            return;
        }
        self.start_refresh(cx);
    }

    pub fn set_repo_switch_pending(&mut self, pending: bool, cx: &mut Context<Self>) {
        self.repo_switch_pending = pending;
        if !pending {
            self.drain_pending_refresh(cx);
        }
    }

    /// Start one retained-page refresh on a worker. The displayed page stays
    /// visible while the read runs; the revision advances so an older in-flight
    /// page cannot publish after it, and publication replaces the page
    /// atomically. A failure only adds the footer message.
    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        let (Some(session), Some(repo)) = (self.session.clone(), self.repo_session.clone()) else {
            // Fixture/path-only state has no core read to start. Leave any
            // previous failure visible and do not pretend the refresh ran.
            self.refresh_dirty = false;
            self.post_status(
                format!("{REFRESH_FAILURE_PREFIX}no core session is available"),
                StatusTone::Error,
                cx,
            );
            return;
        };
        if self.action_running || self.repo_switch_pending {
            self.refresh_dirty = true;
            cx.notify();
            return;
        }
        if self.graph.is_none() || self.core_graph.is_none() {
            // Nothing is visible to preserve, so this is an ordinary first
            // read (preference count, graph-view loader) rather than a
            // retained-page refresh.
            self.refresh_dirty = false;
            self.refresh_graph(cx);
            return;
        }
        let revision = self.graph_revision.wrapping_add(1);
        self.graph_revision = revision;
        let count = self.load_count();
        let request = self.graph_request.clone();
        let raw_refs = self.requested_raw_refs.clone();
        let first_parent = self.graph_request.options.first_parent;
        let path_label = self.path.display().to_string();
        let repo_id = repo.repo_id.clone();
        let generation = repo.generation;
        let restart_watcher = repo.query_id.is_none();
        self.graph_stale = true;
        self.refresh_dirty = false;
        self.refresh_debounce = 0;
        self.refresh_in_flight = true;
        // A retry keeps the previous footer failure and stale flag visible
        // until this read publishes; only success clears them.
        #[cfg(debug_assertions)]
        {
            self.refresh_reads = self.refresh_reads.wrapping_add(1);
        }
        cx.notify();
        self.refresh_slot.start(
            &self.jobs,
            cx,
            move |cancel| {
                if restart_watcher {
                    session.service().restart_watcher(&repo_id);
                }
                if let Some(open) = session.service()
                    .prepare_project_reopen(&repo_id, cancel.clone())
                    .map_err(|error| error.message)?
                {
                    return Ok(RefreshRead::Reopen(open));
                }
                // A reopened binding has no query-scoped ref IDs. Seed a
                // live catalog before resolving the exact retained raw refs.
                if restart_watcher && !raw_refs.is_empty() {
                    session.load_graph(
                        LoadGraphRequest::Load {
                            request_id: "graph-refresh-catalog".into(),
                            repo_id: repo_id.clone(),
                            selection: GraphSelection::All,
                            options: request.options.clone(),
                            count: 1,
                        },
                        cancel.clone(),
                    ).map_err(|error| error.message)?;
                }
                let mut selection = request.selection.to_core();
                if !raw_refs.is_empty()
                    && let treering_core::types::GraphSelection::Branches { ref_ids, .. } =
                        &mut selection
                {
                    ref_ids.clear();
                }
                let result = session
                    .service()
                    .load_graph_for_retained_refs(
                        LoadGraphRequest::Load {
                            request_id: "graph-refresh".into(),
                            repo_id: repo_id.clone(),
                            selection,
                            options: request.options,
                            count,
                        },
                        &raw_refs,
                        cancel.clone(),
                    )
                    .map_err(|error| error.message)?;
                if cancel.is_cancelled() {
                    return Err("Graph refresh cancelled".to_string());
                }
                let refs = session
                    .retained_native_refs(&repo_id, &result.query_id)
                    .map_err(|error| error.message)?;
                let view = repo_graph_from_result(&result, &refs, &path_label, first_parent)?;
                Ok(RefreshRead::Graph(LoadedGraph {
                    view,
                    result: Arc::new(result),
                    native_refs: refs,
                }))
            },
            move |state, result, cx| state.apply_refresh(revision, generation, result, cx),
        );
    }

    fn apply_refresh(
        &mut self,
        revision: u64,
        generation: u64,
        result: Result<Result<RefreshRead, String>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if revision != self.graph_revision
            || self.repo_session.as_ref().map(|repo| repo.generation) != Some(generation)
            || !self.refresh_in_flight
        {
            return;
        }
        match result {
            Ok(Ok(RefreshRead::Reopen(open))) => {
                self.refresh_in_flight = false;
                if self.repo_switch_pending {
                    self.refresh_dirty = true;
                    return;
                }
                let session = self.session.as_ref().expect("retained refresh session");
                match session.service().publish_project_open(open) {
                    Ok(opened) => {
                        let repo = self.repo_session.as_mut().expect("retained refresh binding");
                        repo.repo_id = opened.repo.repo_id;
                        repo.query_id = None;
                        self.notice_revision = 0;
                        self.start_refresh(cx);
                        return;
                    }
                    Err(error) => self.fail_refresh(error.message, cx),
                }
            }
            Ok(Ok(RefreshRead::Graph(loaded))) => {
                // Publish under a new revision so the graph view adopts the
                // replacement page while the old page stayed visible during
                // the read. A row click from that old frame is rejected.
                let next = self.graph_revision.wrapping_add(1);
                self.graph_revision = next;
                if !self.publish_session_graph(next, loaded, cx) {
                    self.refresh_in_flight = false;
                    self.graph_stale = true;
                }
            }
            Ok(Err(reason)) => self.fail_refresh(reason, cx),
            Err(JobError::Shutdown) => {
                self.refresh_in_flight = false;
                self.refresh_dirty = false;
                return;
            }
            Err(error) => {
                let reason = match error {
                    JobError::Spawn(error) => error,
                    JobError::Disconnected => "the background graph worker disconnected".into(),
                    JobError::Shutdown => unreachable!(),
                };
                self.fail_refresh(reason, cx);
            }
        }
        self.drain_pending_refresh(cx);
    }

    /// Start the one deferred refresh if nothing owns the window. A pending
    /// debounce is left to fire on its own so five notices still coalesce, and
    /// an unpublished initial page waits for its own read to land first.
    fn drain_pending_refresh(&mut self, cx: &mut Context<Self>) {
        if self.refresh_dirty
            && !self.action_running
            && !self.repo_switch_pending
            && !self.graph_read_active()
            && self.refresh_debounce == 0
            && self.repo_session.is_some()
            && self.graph.is_some()
        {
            self.start_refresh(cx);
        }
    }

    /// Retained-page refresh failure. The old page remains readable; the stale
    /// flag, footer message and Retry action describe the next step, and a
    /// pending newer notice stays pending for the retry.
    fn fail_refresh(&mut self, reason: impl Into<String>, cx: &mut Context<Self>) {
        self.refresh_in_flight = false;
        let message = format!("{REFRESH_FAILURE_PREFIX}{}", reason.into());
        self.refresh_failure = Some(message.clone());
        self.graph_stale = true;
        self.post_status(message, StatusTone::Error, cx);
        cx.notify();
    }

    /// Retry action owned by the footer. A retry keeps the visible page and the
    /// stale flag until a read succeeds; it never clears the failure before
    /// publication.
    pub fn retry_refresh(&mut self, cx: &mut Context<Self>) {
        self.refresh_now(cx);
    }

    /// Whether the footer should paint the Retry button next to the failure.
    pub fn can_retry_refresh(&self) -> bool {
        self.refresh_failure.is_some() && self.has_repo
    }

    /// Graph page failure for the revision. A current failure is surfaced as a
    /// retained-page failure; any other page failure keeps the historical
    /// status-line error and leaves the visible page alone.
    pub fn fail_graph_load(
        &mut self,
        graph_revision: u64,
        reason: impl Into<String>,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        self.graph_load_claim = None;
        if self.refresh_in_flight && self.core_graph.is_some() {
            self.fail_refresh(reason, cx);
        } else {
            let message = format!("Unable to load the repository: {}", reason.into());
            self.post_status(message, StatusTone::Error, cx);
        }
        // A notice that arrived while this read was in flight stays pending and
        // starts now that the read has settled.
        self.drain_pending_refresh(cx);
        true
    }

    /// Action completion hook. This is the one owner of the post-action refresh
    /// request: it releases the action flag and starts exactly one refresh when
    /// the action asked for one, the repository is unchanged, and no read or
    /// debounce is already pending. It returns whether a read is now running;
    /// a coalesced request leaves `refresh_pending()` true.
    pub fn finish_action(
        &mut self,
        repo_epoch: u64,
        refresh_needed: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        self.set_action_running(false, cx);
        if refresh_needed && repo_epoch == self.repo_epoch {
            self.request_refresh_after_action(cx);
        } else {
            self.drain_pending_refresh(cx);
        }
        self.refresh_in_flight
    }

    /// Mark the graph dirty because an accepted write completed. The next refresh
    /// is deferred until a running debounce or read settles; only one request is
    /// ever pending.
    fn request_refresh_after_action(&mut self, cx: &mut Context<Self>) {
        if !self.has_repo {
            return;
        }
        if self.repo_session.is_none() {
            self.refresh_graph(cx);
            return;
        }
        self.graph_stale = true;
        if self.action_running || self.graph_read_active() || self.refresh_debounce != 0 {
            self.refresh_dirty = true;
            cx.notify();
            return;
        }
        self.start_refresh(cx);
    }

    /// Replace the request and reload. Like a refresh, the previous target is
    /// kept until publication.
    pub fn set_graph_query(&mut self, query: GraphQuery, cx: &mut Context<Self>) -> bool {
        if !self.has_repo {
            return false;
        }
        if query == self.graph_query {
            return true;
        }
        let raw = query.branches.clone().unwrap_or_default();
        let selection = if self.repo_session.is_some() && query.branches.is_some() {
            let ids = self
                .core_graph
                .as_ref()
                .and_then(|graph| exact_ref_ids(graph, &self.native_refs, &raw));
            let Some(ref_ids) = ids.filter(|ids| !ids.is_empty()) else {
                self.post_status(
                    "The selected reference is no longer in this graph.",
                    StatusTone::Error,
                    cx,
                );
                return false;
            };
            GraphSelectionRequest::Branches {
                ref_ids,
                names: vec![],
                globs: vec![],
            }
        } else {
            GraphSelectionRequest::All
        };
        let options = query.options.clone();
        self.graph_query = GraphQuery {
            options: options.clone(),
            branches: query.branches.clone(),
        };
        self.graph_request = GraphRequest { selection, options };
        self.requested_raw_refs = raw;
        self.requested_saved_refs = false;
        self.invalidate_request(cx);
        true
    }

    /// Replace the v2 request and reload.
    pub fn set_graph_request(&mut self, request: GraphRequest, cx: &mut Context<Self>) {
        if !self.has_repo || request == self.graph_request {
            return;
        }
        let mut raw = Vec::new();
        if let GraphSelectionRequest::Branches { ref_ids, .. } = &request.selection {
            for id in ref_ids {
                let retained = self.core_graph.as_ref().and_then(|graph| {
                    graph
                        .refs
                        .iter()
                        .zip(&self.native_refs)
                        .find(|(reference, _)| &reference.ref_id == id)
                });
                let Some((_, reference)) = retained else {
                    self.post_status(
                        "The selected reference is no longer in this graph.",
                        StatusTone::Error,
                        cx,
                    );
                    return;
                };
                raw.push(reference.raw_name.clone());
            }
        }
        self.requested_raw_refs = raw;
        self.requested_saved_refs = false;
        self.graph_query = GraphQuery {
            options: request.options.clone(),
            branches: None,
        };
        self.graph_request = request;
        self.invalidate_request(cx);
    }

    fn invalidate_request(&mut self, cx: &mut Context<Self>) {
        self.graph_revision = self.graph_revision.wrapping_add(1);
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.more_slot.invalidate();
        self.refresh_failure = None;
        self.graph_load_claim = None;
        self.cancel_refresh_wait();
        // The replacement page is not yet retained, so neither comparison
        // highlight can remain truthful.
        self.compare = None;
        cx.notify();
    }

    /// Select a row from a rendered snapshot. Stale revisions and out-of-range
    /// rows are rejected.
    pub fn select_row(&mut self, graph_revision: u64, row: usize, cx: &mut Context<Self>) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let Some(graph) = &self.graph else {
            return false;
        };
        let Some(commit) = graph.commits.get(row) else {
            return false;
        };
        let target = RowTarget::Commit {
            oid: commit.hash.clone(),
        };
        let changed = self.set_selected_target(Some(target));
        if changed {
            cx.notify();
        }
        true
    }

    /// Select one v2 target from a rendered snapshot. The target must be an
    /// exact member of the retained page: a commit OID, a retained stash id, or
    /// the retained uncommitted summary. A target from an older revision or a
    /// stale synthetic id is refused rather than written to shared state.
    pub fn select_target(
        &mut self,
        graph_revision: u64,
        target: RowTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        if !self.target_is_retained(&target) {
            return false;
        }
        let changed = self.set_selected_target(Some(target));
        if changed {
            cx.notify();
        }
        true
    }

    /// Exact membership of a row target in the retained page: the commit must
    /// still be loaded, a stash id must belong to a loaded commit's stash
    /// summary, and the uncommitted target must be the retained summary. This
    /// is the one membership rule selection and context targeting share.
    pub fn target_is_retained(&self, target: &RowTarget) -> bool {
        let Some(graph) = &self.graph else {
            return false;
        };
        match target {
            RowTarget::Commit { oid } => graph.commits.iter().any(|commit| &commit.hash == oid),
            RowTarget::Stash { stash_id } => self
                .core_graph
                .as_ref()
                .is_some_and(|core| {
                    core.commits.iter().any(|commit| {
                        commit
                            .stash
                            .as_ref()
                            .is_some_and(|stash| &stash.stash_id == stash_id)
                    })
                }),
            RowTarget::Uncommitted => self
                .core_graph
                .as_ref()
                .and_then(|core| core.uncommitted.as_ref())
                .is_some_and(|summary| summary.change_count != Some(0)),
        }
    }

    /// Publish a graph produced for `graph_revision`, resolving the selection
    /// atomically: keep the previous target when it still exists, otherwise
    /// select the first row (or nothing for an empty graph).
    pub fn publish_graph(
        &mut self,
        graph_revision: u64,
        graph: Arc<RepoGraph>,
        cx: &mut Context<Self>,
    ) -> bool {
        self.publish_page(graph_revision, graph, true, cx)
    }

    fn publish_page(
        &mut self,
        graph_revision: u64,
        graph: Arc<RepoGraph>,
        live: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        self.resolve_selection(&graph);
        self.more_available = graph.more_commits_available;
        self.graph = Some(graph);
        // A comparison survives only while both endpoint identities remain in
        // the newly retained page. Dropping both highlights together avoids a
        // half-painted pair after an append or a repository switch.
        self.ensure_compare_retained(cx);
        if live {
            self.graph_load_claim = None;
            self.refresh_in_flight = false;
            if !self.refresh_dirty && self.refresh_debounce == 0 {
                self.graph_stale = false;
                self.refresh_failure = None;
                if self.status.as_ref().is_some_and(|status| status.text.starts_with(REFRESH_FAILURE_PREFIX)) {
                    self.status = None;
                    cx.emit(AppEvent::StatusChanged);
                }
            }
        }
        cx.notify();
        self.drain_pending_refresh(cx);
        true
    }

    /// Publish one session-backed page together with its captured core result
    /// and exact native refs. Publication is atomic and revision-gated.
    pub fn publish_session_graph(
        &mut self,
        graph_revision: u64,
        loaded: LoadedGraph,
        cx: &mut Context<Self>,
    ) -> bool {
        self.publish_session_page(graph_revision, loaded, true, cx)
    }

    fn publish_session_page(
        &mut self,
        graph_revision: u64,
        loaded: LoadedGraph,
        live: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        if !self.requested_raw_refs.is_empty()
            && let GraphSelectionRequest::Branches { ref_ids, .. } =
                &mut self.graph_request.selection
        {
            let Some(ids) = exact_ref_ids(
                &loaded.result,
                &loaded.native_refs,
                &self.requested_raw_refs,
            ) else {
                let reason =
                    "The loaded graph does not contain the requested references.".to_string();
                if self.refresh_in_flight {
                    self.fail_refresh(reason, cx);
                } else {
                    self.post_status(reason, StatusTone::Error, cx);
                }
                return false;
            };
            *ref_ids = ids;
        }
        if let Some(repo) = self.repo_session.as_mut() {
            repo.query_id = Some(loaded.result.query_id.clone());
        }
        self.more_available = loaded.result.more_commits_available;
        self.limit_reached = loaded.result.limit_reached;
        self.loading_more = false;
        self.native_refs = loaded.native_refs;
        self.core_graph = Some(loaded.result);
        self.published_graph_revision = Some(graph_revision);
        // The published page resolved the request's raw identities from a
        // fresh catalog; a later retry may rebind them through that query.
        self.requested_saved_refs = false;
        self.publish_page(graph_revision, Arc::new(loaded.view), live, cx)
    }

    /// Load one more page through the session. Returns false when no more page
    /// can start (no session, no retained query, or already loading).
    pub fn request_more(&mut self, cx: &mut Context<Self>) -> bool {
        if self.graph_read_active() || self.refresh_failure.is_some() {
            return false;
        }
        let (Some(session), Some(repo), Some(query_id), true) = (
            self.session.clone(),
            self.repo_session.clone(),
            self.repo_session
                .as_ref()
                .and_then(|repo| repo.query_id.clone()),
            self.more_available && !self.loading_more && self.has_repo,
        ) else {
            return false;
        };
        let count = self.preferences.paging.more_count.max(1);
        let revision = self.graph_revision;
        let generation = repo.generation;
        let repo_id = repo.repo_id.clone();
        let Some(current) = self.graph.clone() else { return false; };
        let first_parent = self.graph_request.options.first_parent;
        self.loading_more = true;
        cx.notify();
        self.more_slot.start(
            &self.jobs,
            cx,
            move |cancel| {
                let request = LoadGraphRequest::More {
                    request_id: "graph-more".into(),
                    repo_id: repo_id.clone(),
                    query_id: query_id.clone(),
                    count,
                };
                let result = session
                    .load_graph(request, cancel.clone())
                    .map_err(|e| e.message)?;
                if cancel.is_cancelled() {
                    return Err("Graph paging cancelled".to_string());
                }
                let refs = session
                    .retained_native_refs(&repo_id, &result.query_id)
                    .map_err(|e| e.message)?;
                let (view, replaced) =
                    match append_graph_page(&current, &result, &refs, first_parent)? {
                    Some(appended) => (appended, false),
                        None => (
                            repo_graph_from_result(&result, &refs, &current.path, first_parent)?,
                            true,
                        ),
                };
                if cancel.is_cancelled() {
                    return Err("Graph paging cancelled".to_string());
                }
                Ok((
                    LoadedGraph {
                        view,
                        result: Arc::new(result),
                        native_refs: refs,
                    },
                    replaced,
                ))
            },
            move |state, result, cx| state.apply_more(revision, generation, result, cx),
        );
        true
    }

    fn apply_more(
        &mut self,
        revision: u64,
        generation: u64,
        result: Result<Result<(LoadedGraph, bool), String>, crate::jobs::JobError>,
        cx: &mut Context<Self>,
    ) {
        if revision != self.graph_revision
            || self.repo_session.as_ref().map(|repo| repo.generation) != Some(generation)
        {
            return;
        }
        self.loading_more = false;
        let (loaded, replaced) = match result {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                self.post_status(
                    format!("Unable to load more commits: {error}"),
                    StatusTone::Error,
                    cx,
                );
                self.drain_pending_refresh(cx);
                return;
            }
            Err(error) => {
                self.post_status(
                    format!("Unable to load more commits: {error:?}"),
                    StatusTone::Error,
                    cx,
                );
                self.drain_pending_refresh(cx);
                return;
            }
        };
        let target_revision = if replaced {
            // Invalidate every target captured against a changed prefix.
            self.graph_revision = self.graph_revision.wrapping_add(1);
            self.graph_revision
        } else {
            revision
        };
        // More uses frozen refs even if admitted after the notice.
        self.publish_session_page(target_revision, loaded, false, cx);
        self.drain_pending_refresh(cx);
    }

    fn resolve_selection(&mut self, graph: &RepoGraph) {
        // A stash or uncommitted row is reselected only when its exact identity
        // is still unambiguous in the retained page: a stash id that belongs to
        // exactly one loaded stash summary, or the retained uncommitted summary.
        // Anything else falls back to the ordinary commit resolution below.
        let resolved = match self.selected_target.as_ref() {
            Some(RowTarget::Commit { oid }) => graph
                .commits
                .iter()
                .any(|commit| &commit.hash == oid)
                .then(|| RowTarget::Commit { oid: oid.clone() }),
            Some(RowTarget::Stash { stash_id }) => {
                let matches = self
                    .core_graph
                    .as_ref()
                    .map(|core| {
                        core.commits
                            .iter()
                            .filter(|commit| {
                                commit
                                    .stash
                                    .as_ref()
                                    .is_some_and(|stash| &stash.stash_id == stash_id)
                            })
                            .count()
                    })
                    .unwrap_or(0);
                (matches == 1).then(|| RowTarget::Stash {
                    stash_id: stash_id.clone(),
                })
            }
            Some(RowTarget::Uncommitted) => self
                .core_graph
                .as_ref()
                .and_then(|core| core.uncommitted.as_ref())
                .filter(|summary| summary.change_count != Some(0))
                .map(|_| RowTarget::Uncommitted),
            None => None,
        }
        .or_else(|| {
            graph
                .commits
                .first()
                .map(|commit| RowTarget::Commit {
                    oid: commit.hash.clone(),
                })
        });
        self.set_selected_target(resolved);
    }

    /// Update row display options without a core reload.
    pub fn set_graph_display(&mut self, display: GraphDisplay, cx: &mut Context<Self>) {
        self.display = display;
        self.display_epoch = self.display_epoch.wrapping_add(1);
        cx.notify();
    }

    /// Apply one confirmed preferences patch through the session handle. The
    /// patch can arrive from the find toolbar or the sidebar depth control.
    pub fn update_preferences(
        &mut self,
        patch: PreferencesPatch,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let before_options = self.effective_graph_options();
        let before_preferences = self.preferences.clone();
        let before_display = (
            self.preferences.rows.show_author,
            self.preferences.rows.show_date,
            self.preferences.timeline.date_display,
        );
        if let Some(session) = self.session.clone() {
            match session.update_preferences(patch) {
                Ok((preferences, warning)) => {
                    self.preferences = preferences;
                    if let Some(warning) = warning {
                        self.post_status(warning, StatusTone::Info, cx);
                    }
                }
                Err(error) => {
                    self.post_status(error.message().to_string(), StatusTone::Error, cx);
                    return Err(error.message().to_string());
                }
            }
        } else {
            self.preferences.apply_patch(&patch);
        }
        if self.view_state.is_restored() {
            let view_patch = preference_view_patch(&before_preferences, &self.preferences);
            self.record_view_patch(view_patch, cx);
        }
        let reload_graph = self.effective_graph_options() != before_options;
        if reload_graph {
            self.graph_request.options = self.effective_graph_options();
            self.graph_query.options = self.graph_request.options.clone();
            self.preferences_epoch = self.preferences_epoch.wrapping_add(1);
            self.refresh_graph(cx);
            cx.emit(AppEvent::PreferencesChanged {
                epoch: self.preferences_epoch,
                reload_graph: true,
            });
            return Ok(());
        }
        let now_display = (
            self.preferences.rows.show_author,
            self.preferences.rows.show_date,
            self.preferences.timeline.date_display,
        );
        if now_display != before_display {
            let mut display = self.display;
            display.show_author = self.preferences.rows.show_author;
            display.show_date = self.preferences.rows.show_date;
            self.set_graph_display(display, cx);
        }
        self.preferences_epoch = self.preferences_epoch.wrapping_add(1);
        cx.emit(AppEvent::PreferencesChanged {
            epoch: self.preferences_epoch,
            reload_graph: false,
        });
        Ok(())
    }

    /// Adopt preferences written by another panel through the shared session
    /// handle (for example the sidebar depth control) and notify observers.
    pub fn adopt_session_preferences(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let before_options = self.effective_graph_options();
        let before_preferences = self.preferences.clone();
        self.preferences = session.preferences();
        if self.view_state.is_restored() {
            let view_patch = preference_view_patch(&before_preferences, &self.preferences);
            self.record_view_patch(view_patch, cx);
        }
        let reload_graph = self.effective_graph_options() != before_options;
        if reload_graph {
            self.graph_request.options = self.effective_graph_options();
            self.graph_query.options = self.graph_request.options.clone();
            self.refresh_graph(cx);
        }
        self.preferences_epoch = self.preferences_epoch.wrapping_add(1);
        let mut display = self.display;
        display.show_author = self.preferences.rows.show_author;
        display.show_date = self.preferences.rows.show_date;
        self.set_graph_display(display, cx);
        cx.emit(AppEvent::PreferencesChanged {
            epoch: self.preferences_epoch,
            reload_graph,
        });
        cx.notify();
    }

    /// Publish one line to the window status footer.
    pub fn post_status(
        &mut self,
        text: impl Into<String>,
        tone: StatusTone,
        cx: &mut Context<Self>,
    ) {
        self.status_epoch = self.status_epoch.wrapping_add(1);
        self.status = Some(StatusMessage {
            text: text.into(),
            tone,
            epoch: self.status_epoch,
        });
        cx.emit(AppEvent::StatusChanged);
        cx.notify();
    }

    pub fn request_action(&mut self, intent: ActionIntent, cx: &mut Context<Self>) -> bool {
        if self.storage_mode() == StorageMode::ReadOnly {
            self.post_status(
                "Actions are disabled while another instance owns the application data directory.",
                StatusTone::Info,
                cx,
            );
            return false;
        }
        if self.graph_stale {
            self.post_status(
                format!(
                    "{}{STALE_WRITE_GUIDANCE}",
                    self.refresh_failure
                        .as_deref()
                        .map(|message| format!("{message}. "))
                        .unwrap_or_default()
                ),
                StatusTone::Info,
                cx,
            );
            return false;
        }
        if self.action_running {
            self.post_status("Another action is already running.", StatusTone::Info, cx);
            return false;
        }
        if !self.action_target_is_current(&intent) {
            self.post_status(
                "The action target is no longer in the displayed graph.",
                StatusTone::Error,
                cx,
            );
            return false;
        }
        cx.emit(AppEvent::ActionRequested(intent));
        true
    }

    /// Whether the exact repo epoch, graph revision and target identity still
    /// match the displayed snapshot. A synthetic row has no action authority:
    /// only a retained commit OID can authorize an action. This only reads
    /// state and never notifies.
    pub fn action_target_is_current(&self, intent: &ActionIntent) -> bool {
        self.repo_epoch == intent.repo_epoch
            && self.graph_revision == intent.graph_revision
            && intent.target.commit_oid().is_some_and(|oid| {
                self.graph
                    .as_ref()
                    .is_some_and(|graph| graph.commits.iter().any(|c| &c.hash == oid))
            })
    }

    pub fn set_action_running(&mut self, running: bool, cx: &mut Context<Self>) {
        if self.action_running == running {
            return;
        }
        self.action_running = running;
        cx.emit(AppEvent::ActionRunningChanged(running));
        cx.notify();
    }

    /// Visible footer retry for a failed retained-page refresh. The graph view
    /// owns the actual button; this command is what that click calls.
    pub fn retry_refresh_action(&mut self, cx: &mut Context<Self>) {
        self.retry_refresh(cx);
    }

    pub fn open_panel(&mut self, kind: PanelKind, cx: &mut Context<Self>) {
        cx.emit(AppEvent::OpenPanel(kind));
    }

    /// Set the two-row comparison. Core's compare contract supports a commit
    /// endpoint and an uncommitted endpoint; two uncommitted rows or a stash
    /// endpoint are not comparable. Both identities must be exact members of
    /// the retained page.
    pub fn set_compare(&mut self, from: RowTarget, to: RowTarget, cx: &mut Context<Self>) -> bool {
        if from == to {
            return false;
        }
        let endpoints = [&from, &to];
        if !endpoints
            .iter()
            .all(|target| self.target_is_retained(target))
        {
            return false;
        }
        // Core supports commit↔commit and commit↔uncommitted. A stash endpoint
        // and two uncommitted endpoints are outside that contract.
        if endpoints
            .iter()
            .any(|target| matches!(target, RowTarget::Stash { .. }))
        {
            return false;
        }
        let uncommitted = endpoints
            .iter()
            .filter(|target| matches!(target, RowTarget::Uncommitted))
            .count();
        if uncommitted > 1 {
            return false;
        }
        // Both endpoint orders describe the same pair, but core's compare
        // payload names the retained commit first and the uncommitted flag only;
        // normalize so a commit↔uncommitted pair always keeps that shape.
        let ordered = match (&from, &to) {
            (RowTarget::Uncommitted, RowTarget::Commit { .. }) => (to, from),
            _ => (from, to),
        };
        self.compare = Some(ordered);
        cx.notify();
        true
    }

    /// Drop the comparison when either endpoint is no longer an exact member
    /// of the retained page. Clearing the whole pair keeps both highlights in
    /// lockstep after an append, refresh or repository switch.
    fn ensure_compare_retained(&mut self, cx: &mut Context<Self>) {
        let retained = self.compare.as_ref().is_some_and(|(from, to)| {
            self.target_is_retained(from) && self.target_is_retained(to)
        });
        if self.compare.is_some() && !retained {
            self.clear_compare(cx);
        }
    }

    pub fn clear_compare(&mut self, cx: &mut Context<Self>) {
        self.compare = None;
        cx.notify();
    }

    /// Emit one context target if `graph_revision` and the commit/ref identity
    /// still match the live snapshot. This never changes selection or notifies.
    /// Raw ref badges are commit-only: a synthetic row cannot supply one.
    pub fn emit_context_target(
        &mut self,
        graph_revision: u64,
        commit_oid: &str,
        raw_ref: Option<Vec<u8>>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let Some(graph) = &self.graph else {
            return false;
        };
        if !graph.commits.iter().any(|commit| commit.hash == commit_oid) {
            return false;
        }
        if let Some(raw) = &raw_ref {
            let known = graph.refs.iter().any(|reference| {
                &reference.raw_name == raw && reference.commit_oid.as_deref() == Some(commit_oid)
            });
            if !known {
                return false;
            }
        }
        let target = ContextTarget {
            repo_epoch: self.repo_epoch,
            graph_revision: self.graph_revision,
            target: RowTarget::Commit {
                oid: commit_oid.to_string(),
            },
            raw_ref,
            position,
        };
        cx.emit(target);
        true
    }

    /// Emit one row context target for a commit, stash or uncommitted row. The
    /// row identity must be an exact member of the retained page at
    /// `graph_revision`; a stale synthetic id fails closed and the target is
    /// never substituted with a different row. Raw refs remain commit-only.
    pub fn emit_row_context(
        &mut self,
        graph_revision: u64,
        target: RowTarget,
        raw_ref: Option<Vec<u8>>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        if raw_ref.is_some() && !matches!(target, RowTarget::Commit { .. }) {
            return false;
        }
        if !self.target_is_retained(&target) {
            return false;
        }
        if let Some(raw) = &raw_ref {
            let Some(graph) = &self.graph else {
                return false;
            };
            let oid = target.commit_oid();
            let known = graph.refs.iter().any(|reference| {
                &reference.raw_name == raw && reference.commit_oid.as_deref() == oid
            });
            if !known {
                return false;
            }
        }
        let emitted = ContextTarget {
            repo_epoch: self.repo_epoch,
            graph_revision: self.graph_revision,
            target,
            raw_ref,
            position,
        };
        cx.emit(emitted);
        true
    }

    fn set_selected_target(&mut self, target: Option<RowTarget>) -> bool {
        let oid = target.as_ref().and_then(|target| target.commit_oid()).map(str::to_string);
        if self.selected_target != target || self.selected_oid != oid {
            self.selected_target = target;
            self.selected_oid = oid;
            self.selection_epoch = self.selection_epoch.wrapping_add(1);
            true
        } else {
            false
        }
    }

    /// Apply one core notice on the UI thread. A repository change is bound to
    /// the exact `repo_id` and its monotonic watch revision: a delayed notice for
    /// another binding, or one whose revision does not advance, is dropped
    /// before it can mark the visible graph stale.
    ///
    /// `AppState` owns one notice policy: debounce, deferral, coalescing and the
    /// one post-action refresh. This function is that policy's only entry.
    pub(crate) fn on_core_notice(&mut self, notice: Notice, cx: &mut Context<Self>) {
        match notice {
            Notice::RepoChanged { repo_id, revision } => {
                if self.repo_session.as_ref().map(|repo| repo.repo_id.as_str())
                    != Some(repo_id.as_str())
                    || revision <= self.notice_revision
                {
                    return;
                }
                self.notice_revision = revision;
                self.graph_stale = true;
                cx.emit(AppEvent::RepoChanged {
                    generation: self.repo_session.as_ref().map_or(0, |repo| repo.generation),
                });
                self.schedule_notice_refresh(repo_id, cx);
                cx.notify();
            }
            Notice::PromptPending(generation) => {
                cx.emit(AppEvent::PromptPending { generation });
            }
            Notice::AvatarsReady(_) => {}
        }
    }

    /// Test seam for deterministic notice delivery. Production notices enter
    /// through the session receiver; this exercises the same policy entry point
    /// without a watcher or wall-clock wait.
    #[cfg(debug_assertions)]
    pub fn deliver_notice_for_test(&mut self, notice: Notice, cx: &mut Context<Self>) {
        self.on_core_notice(notice, cx);
    }

    /// Start the one 300 ms debounce for the current repository epoch. A second
    /// notice inside the window replaces the timer, so five notices still start
    /// one read. The token and repo epoch make a stale timer a no-op after a
    /// switch.
    fn schedule_notice_refresh(&mut self, repo_id: String, cx: &mut Context<Self>) {
        if !self.has_repo || self.repo_session.is_none() {
            return;
        }
        self.refresh_debounce = self.refresh_debounce.wrapping_add(1);
        let token = self.refresh_debounce;
        let repo_epoch = self.repo_epoch;
        self.refresh_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REFRESH_DEBOUNCE).await;
            let _ = this.update(cx, |state, cx| {
                if state.refresh_debounce != token || state.repo_epoch != repo_epoch {
                    return;
                }
                state.refresh_debounce = 0;
                if state.repo_session.as_ref().map(|repo| repo.repo_id.as_str())
                    != Some(repo_id.as_str())
                {
                    // A switch already reset the policy, but the binding is
                    // rechecked here so no late timer can read another repo.
                    return;
                }
                if state.action_running
                    || state.graph_read_active()
                    || state.graph.is_none()
                    || state.core_graph.is_none()
                {
                    // The pending dirty flag already covers this wait; the
                    // action/graph completion drains it exactly once.
                    state.refresh_dirty = true;
                    cx.notify();
                    return;
                }
                state.start_refresh(cx);
            });
        }));
    }
}

/// Translate the T16-owned preference fields that changed into one repository
/// override patch. Only changed fields are included, so the latest stored
/// record keeps every untouched owner's value.
fn preference_view_patch(before: &Preferences, after: &Preferences) -> ViewStatePatch {
    let mut patch = ViewStatePatch::default();
    if before.timeline.commit_order != after.timeline.commit_order {
        patch.commit_ordering = Some(match after.timeline.commit_order {
            treering_core::types::CommitOrder::Date => treering_core::types::RepoCommitOrdering::Date,
            treering_core::types::CommitOrder::AuthorDate => treering_core::types::RepoCommitOrdering::AuthorDate,
            treering_core::types::CommitOrder::Topo => treering_core::types::RepoCommitOrdering::Topo,
        });
    }
    let override_value = |enabled: bool| {
        if enabled { treering_core::types::Override::Enabled } else { treering_core::types::Override::Disabled }
    };
    if before.rows.show_remote_branches != after.rows.show_remote_branches {
        patch.show_remote_branches = Some(override_value(after.rows.show_remote_branches));
    }
    if before.rows.show_tags != after.rows.show_tags {
        patch.show_tags = Some(override_value(after.rows.show_tags));
    }
    if before.rows.first_parent_only != after.rows.first_parent_only {
        patch.only_follow_first_parent = Some(override_value(after.rows.first_parent_only));
    }
    if before.graph.show_stashes != after.graph.show_stashes {
        patch.show_stashes = Some(override_value(after.graph.show_stashes));
    }
    patch
}

fn exact_ref_ids(
    graph: &GraphResult,
    native: &[NativeRef],
    raw: &[Vec<u8>],
) -> Option<Vec<String>> {
    // Core projects GraphResult::refs from this same retained native catalog, in order.
    raw.iter()
        .map(|raw| {
            graph
                .refs
                .iter()
                .zip(native)
                .find(|(_, reference)| &reference.raw_name == raw)
            .map(|(reference, _)| reference.ref_id.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{CommitRow, GraphLayout, GraphQuery, LoadedGraph, RefLabel};
    use crate::jobs::Jobs;
    use gpui::{AppContext as _, Entity, TestAppContext};
    use treering_core::types::{
        EffectiveSelection, GraphCommit, HeadKind, HeadState, HistoryState, UncommittedSummary,
    };

    fn graph(label: &str, rows: &[&str]) -> RepoGraph {
        let hashes: Vec<String> = rows.iter().map(|row| (*row).to_string()).collect();
        let layout = GraphLayout::from_commits(
            hashes
                .iter()
                .enumerate()
                .map(|(index, hash)| {
                    (
                        hash.clone(),
                        hashes.get(index + 1).cloned().into_iter().collect(),
                    )
                }),
            false,
        )
        .unwrap();
        RepoGraph {
            repo_label: label.to_string(),
            path: label.to_string(),
            head: hashes.first().cloned(),
            commits: hashes
                .into_iter()
                .enumerate()
                .map(|(index, hash)| CommitRow {
                    hash,
                    parents: Vec::new(),
                    subject: format!("row {index}"),
                    author: "Fixture".to_string(),
                    date: 1_700_000_000 + index as i64,
                    refs: Vec::<RefLabel>::new(),
                })
                .collect(),
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        }
    }

    fn new_state(cx: &mut TestAppContext, path: &str) -> Entity<AppState> {
        let jobs = Jobs::default();
        cx.new(|cx| AppState::new(path.into(), jobs, cx))
    }

    fn core_page(hashes: &[&str], uncommitted: bool) -> GraphResult {
        let hashes = hashes
            .iter()
            .map(|hash| (*hash).to_string())
            .collect::<Vec<_>>();
        let commits = hashes
            .iter()
            .enumerate()
            .map(|(index, hash)| GraphCommit {
                hash: hash.clone(),
                parents: hashes.get(index + 1).cloned().into_iter().collect(),
                author: "Fixture".into(),
                email: "fixture@example.invalid".into(),
                date: 1_700_000_000 + index as i64,
                message: format!("row {index}"),
                subject_utf8: Some(format!("row {index}")),
                labels: Vec::new(),
                stash: None,
            })
            .collect();
        GraphResult {
            query_id: "query".into(),
            head: HeadState {
                kind: HeadKind::Attached,
                oid: hashes.first().cloned(),
                branch_name: Some("main".into()),
            },
            refs: Vec::new(),
            branch_options: Vec::new(),
            remotes: Vec::new(),
            selection: EffectiveSelection::All,
            commits,
            uncommitted: uncommitted.then(|| UncommittedSummary {
                parent_oid: hashes.first().cloned().unwrap_or_default(),
                change_count: Some(1),
            }),
            requested_count: hashes.len(),
            more_commits_available: false,
            limit_reached: false,
            warnings: Vec::new(),
            state: HistoryState::Ready,
        }
    }

    fn publish_core(
        cx: &mut TestAppContext,
        state: &Entity<AppState>,
        revision: u64,
        result: GraphResult,
    ) {
        let view =
            repo_graph_from_result(&result, &[], "repo-a", false).expect("core page projection");
        state.update(cx, |state, cx| {
            assert!(state.publish_session_graph(
                revision,
                LoadedGraph {
                    view,
                    result: Arc::new(result),
                    native_refs: Vec::new(),
                },
                cx,
            ));
        });
    }

    #[gpui::test]
    fn compare_normalizes_and_drops_when_an_endpoint_leaves(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        publish_core(cx, &state, 1, core_page(&["a", "b"], true));

        // Reverse order from the UI still stores the core contract's
        // commit -> uncommitted pair.
        assert!(state.update(cx, |state, cx| {
            state.set_compare(
                RowTarget::Uncommitted,
                RowTarget::Commit {
                    oid: "a".into(),
                },
                cx,
            )
        }));
        assert_eq!(
            state.read_with(cx, |state, _| state.compare().cloned()),
            Some((
                RowTarget::Commit {
                    oid: "a".into()
                },
                RowTarget::Uncommitted
            ))
        );

        // A valid commit/commit pair survives a replacement that still retains
        // both identities.
        assert!(state.update(cx, |state, cx| {
            state.set_compare(
                RowTarget::Commit {
                    oid: "a".into(),
                },
                RowTarget::Commit {
                    oid: "b".into(),
                },
                cx,
            )
        }));
        publish_core(cx, &state, 1, core_page(&["a", "b"], true));
        assert_eq!(
            state.read_with(cx, |state, _| state.compare().cloned()),
            Some((
                RowTarget::Commit {
                    oid: "a".into()
                },
                RowTarget::Commit {
                    oid: "b".into()
                }
            )),
            "both retained commit endpoints keep the comparison"
        );

        // Dropping either endpoint clears the whole pair, not just that
        // highlight: `b` is no longer in the retained page.
        publish_core(cx, &state, 1, core_page(&["a"], true));
        assert_eq!(
            state.read_with(cx, |state, _| state.compare().cloned()),
            None,
            "one missing endpoint clears both highlights"
        );

        // A retained commit -> uncommitted pair is cleared when the worktree
        // summary disappears, even though the commit endpoint remains.
        assert!(state.update(cx, |state, cx| {
            state.set_compare(
                RowTarget::Commit {
                    oid: "a".into(),
                },
                RowTarget::Uncommitted,
                cx,
            )
        }));
        publish_core(cx, &state, 1, core_page(&["a"], false));
        assert_eq!(
            state.read_with(cx, |state, _| state.compare().cloned()),
            None,
            "a vanished uncommitted endpoint clears both highlights"
        );
    }

    #[gpui::test]
    fn publish_refresh_retains_oid_until_the_new_snapshot(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        let publish = |cx: &mut TestAppContext, revision: u64, snapshot: RepoGraph| {
            state.update(cx, |state, cx| {
                state.publish_graph(revision, Arc::new(snapshot), cx);
            });
        };
        publish(cx, 1, graph("repo-a", &["a", "b"]));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );
        let first_epoch = state.read_with(cx, |state, _| state.selection_epoch());

        state.update(cx, |state, cx| state.refresh_graph(cx));
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 2);
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );

        // `a` moved from row 0 to row 1; the OID survives the refresh.
        publish(cx, 2, graph("repo-a", &["b", "a"]));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("a".to_string())
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selection_epoch()),
            first_epoch
        );

        // A stale publication cannot replace the current snapshot.
        state.update(cx, |state, cx| state.refresh_graph(cx));
        publish(cx, 2, graph("repo-stale", &["stale"]));
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));

        // Empty graphs have no selected row.
        publish(cx, 3, graph("repo-a", &[]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), None);
    }

    #[gpui::test]
    fn selection_and_context_targets_are_stamped_and_stale_safe(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        let raw = b"refs/heads/main".to_vec();
        let mut snapshot = graph("repo-a", &["a", "b"]);
        snapshot
            .refs
            .push(treering_core::git::NativeRef {
                raw_name: raw.clone(),
                name: "main".to_string(),
                kind: treering_core::types::RefType::Head,
                object_oid: "a".to_string(),
                commit_oid: Some("a".to_string()),
                symbolic_target: None,
                annotated: false,
            });
        state.update(cx, |state, cx| {
            state.publish_graph(1, Arc::new(snapshot), cx);
        });
        let first_epoch = state.read_with(cx, |state, _| state.selection_epoch());
        assert!(!state.update(cx, |state, cx| state.select_row(1, 7, cx)));
        assert!(state.update(cx, |state, cx| state.select_row(1, 0, cx)));
        assert_eq!(
            state.read_with(cx, |state, _| state.selection_epoch()),
            first_epoch
        );
        assert!(state.update(cx, |state, cx| state.select_row(1, 1, cx)));
        assert_eq!(
            state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)),
            Some("b".to_string())
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.selection_epoch()),
            first_epoch + 1
        );

        state.update(cx, |state, cx| {
            let position = gpui::point(gpui::px(1.0), gpui::px(2.0));
            assert!(state.emit_context_target(1, "a", Some(raw.clone()), position, cx));
            assert!(!state.emit_context_target(0, "a", None, position, cx));
            assert!(!state.emit_context_target(1, "missing", None, position, cx));
            assert!(!state.emit_context_target(
                1,
                "a",
                Some(b"refs/heads/missing".to_vec()),
                position,
                cx
            ));
        });

        let revision_before_display = state.read_with(cx, |state, _| state.graph_revision());
        let epoch_before_display = state.read_with(cx, |state, _| state.display_epoch());
        let mut display = state.read_with(cx, |state, _| state.display());
        display.show_author = false;
        state.update(cx, |state, cx| state.set_graph_display(display, cx));
        assert!(!state.read_with(cx, |state, _| state.display().show_author));
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision_before_display,
            "display changes must not request a core reload"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.display_epoch()),
            epoch_before_display + 1
        );

        // A query change is a graph revision change without a core reload here.
        let mut query = GraphQuery::default();
        query.branches = Some(vec![b"refs/heads/main".to_vec()]);
        state.update(cx, |state, cx| state.set_graph_query(query, cx));
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 2);
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));

        state.update(cx, |state, cx| state.open_repo("repo-b".into(), cx));
        assert_eq!(state.read_with(cx, |state, _| state.repo_epoch()), 2);
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 3);
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), None);
    }
}
