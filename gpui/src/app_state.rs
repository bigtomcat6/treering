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
use treering_core::types::{
    GraphOptions, GraphResult, GraphSelection, LoadGraphRequest, Preferences,
    PreferencesPatch,
};

use crate::data::{
    GraphQuery, LoadedGraph, RepoGraph, append_graph_page, format_date_only,
    repo_graph_from_result,
};
use crate::jobs::{JobSlot, Jobs};
pub use crate::session::{CoreSession, RepoSession, StorageMode};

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
    graph_query: GraphQuery,
    graph_request: GraphRequest,
    requested_raw_refs: Vec<Vec<u8>>,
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
        let mut graph_request = GraphRequest {
            selection: GraphSelectionRequest::All,
            options: preferences.graph_options(),
        };
        if session.is_some() {
            force_session_graph_limits(&mut graph_request.options);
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
            graph_query,
            graph_request,
            requested_raw_refs: Vec::new(),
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

    pub(crate) fn requested_raw_refs(&self) -> &[Vec<u8>] {
        &self.requested_raw_refs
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

    pub fn graph_stale(&self) -> bool {
        self.graph_stale
    }

    pub fn status(&self) -> Option<&StatusMessage> {
        self.status.as_ref()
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
        self.graph_request.selection = GraphSelectionRequest::All;
        self.requested_raw_refs.clear();
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.graph_stale = false;
        self.compare = None;
        self.more_slot.invalidate();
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
        self.graph_request.selection = GraphSelectionRequest::All;
        self.requested_raw_refs.clear();
        self.graph = None;
        self.core_graph = None;
        self.native_refs.clear();
        self.more_available = false;
        self.limit_reached = false;
        self.loading_more = false;
        self.graph_stale = false;
        self.compare = None;
        self.more_slot.invalidate();
        self.set_selected_target(None);
        cx.notify();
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
        cx.notify();
    }

    /// Refresh now. The refresh policy is a placeholder in this wave; callers
    /// that already know the graph is stale use this explicit command.
    pub fn refresh_now(&mut self, cx: &mut Context<Self>) {
        self.graph_stale = false;
        self.refresh_graph(cx);
    }

    /// Replace the request and reload. Like a refresh, the previous target is
    /// kept until publication.
    pub fn set_graph_query(&mut self, query: GraphQuery, cx: &mut Context<Self>) -> bool {
        if !self.has_repo {
            return false;
        }
        if query == self.graph_query { return true; }
        let raw = query.branches.clone().unwrap_or_default();
        let selection = if self.repo_session.is_some() && query.branches.is_some() {
            let ids = self.core_graph.as_ref().and_then(|graph| exact_ref_ids(graph, &self.native_refs, &raw));
            let Some(ref_ids) = ids.filter(|ids| !ids.is_empty()) else {
                self.post_status("The selected reference is no longer in this graph.", StatusTone::Error, cx);
                return false;
            };
            GraphSelectionRequest::Branches { ref_ids, names: vec![], globs: vec![] }
        } else {
            GraphSelectionRequest::All
        };
        let mut options = query.options.clone();
        if self.session.is_some() {
            force_session_graph_limits(&mut options);
        }
        self.graph_query = GraphQuery {
            options: options.clone(),
            branches: query.branches.clone(),
        };
        self.graph_request = GraphRequest { selection, options };
        self.requested_raw_refs = raw;
        self.invalidate_request(cx);
        true
    }

    /// Replace the v2 request and reload.
    pub fn set_graph_request(&mut self, request: GraphRequest, cx: &mut Context<Self>) {
        if !self.has_repo || request == self.graph_request {
            return;
        }
        let mut request = request;
        if self.session.is_some() {
            force_session_graph_limits(&mut request.options);
        }
        let mut raw = Vec::new();
        if let GraphSelectionRequest::Branches { ref_ids, .. } = &request.selection {
            for id in ref_ids {
                let retained = self.core_graph.as_ref().and_then(|graph| {
                    graph.refs.iter().zip(&self.native_refs).find(|(reference, _)| &reference.ref_id == id)
                });
                let Some((_, reference)) = retained else {
                    self.post_status("The selected reference is no longer in this graph.", StatusTone::Error, cx);
                    return;
                };
                raw.push(reference.raw_name.clone());
            }
        }
        self.requested_raw_refs = raw;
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

    /// Select one v2 target from a rendered snapshot. Only commit rows are
    /// renderable in this wave; stash and uncommitted targets stay reserved.
    pub fn select_target(
        &mut self,
        graph_revision: u64,
        target: RowTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        if graph_revision != self.graph_revision {
            return false;
        }
        let Some(graph) = &self.graph else {
            return false;
        };
        match &target {
            RowTarget::Commit { oid } if !graph.commits.iter().any(|commit| &commit.hash == oid) => {
                return false;
            }
            RowTarget::Stash { .. } | RowTarget::Uncommitted => return false,
            RowTarget::Commit { .. } => {}
        }
        let changed = self.set_selected_target(Some(target));
        if changed {
            cx.notify();
        }
        true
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
        if graph_revision != self.graph_revision {
            return false;
        }
        self.resolve_selection(&graph);
        self.more_available = graph.more_commits_available;
        self.graph = Some(graph);
        self.graph_stale = false;
        cx.notify();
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
        if graph_revision != self.graph_revision {
            return false;
        }
        if !self.requested_raw_refs.is_empty()
            && let GraphSelectionRequest::Branches { ref_ids, .. } = &mut self.graph_request.selection
        {
            let Some(ids) = exact_ref_ids(&loaded.result, &loaded.native_refs, &self.requested_raw_refs) else {
                self.post_status("The loaded graph does not contain the requested references.", StatusTone::Error, cx);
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
        self.publish_graph(graph_revision, Arc::new(loaded.view), cx)
    }

    /// Load one more page through the session. Returns false when no more page
    /// can start (no session, no retained query, or already loading).
    pub fn request_more(&mut self, cx: &mut Context<Self>) -> bool {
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
                let result = session.load_graph(request, cancel.clone()).map_err(|e| e.message)?;
                if cancel.is_cancelled() { return Err("Graph paging cancelled".to_string()); }
                let refs = session.retained_native_refs(&repo_id, &result.query_id).map_err(|e| e.message)?;
                let (view, replaced) = match append_graph_page(&current, &result, &refs, first_parent)? {
                    Some(appended) => (appended, false),
                    None => (repo_graph_from_result(&result, &refs, &current.path, first_parent)?, true),
                };
                if cancel.is_cancelled() { return Err("Graph paging cancelled".to_string()); }
                Ok((LoadedGraph { view, result: Arc::new(result), native_refs: refs }, replaced))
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
                self.post_status(format!("Unable to load more commits: {error}"), StatusTone::Error, cx);
                return;
            }
            Err(error) => {
                self.post_status(format!("Unable to load more commits: {error:?}"), StatusTone::Error, cx);
                return;
            }
        };
        if replaced {
            // Invalidate every target captured against a changed prefix.
            self.graph_revision = self.graph_revision.wrapping_add(1);
        }
        self.publish_session_graph(self.graph_revision, loaded, cx);
    }

    fn resolve_selection(&mut self, graph: &RepoGraph) {
        let resolved = match self.selected_target.as_ref() {
            Some(RowTarget::Commit { oid }) => graph
                .commits
                .iter()
                .any(|commit| &commit.hash == oid)
                .then(|| RowTarget::Commit { oid: oid.clone() }),
            Some(RowTarget::Stash { .. } | RowTarget::Uncommitted) => None,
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
        let before_options = self.preferences.graph_options();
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
        let reload_graph = self.preferences.graph_options() != before_options;
        if reload_graph {
            self.graph_request.options = self.preferences.graph_options();
            if self.session.is_some() {
                force_session_graph_limits(&mut self.graph_request.options);
            }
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
        let before_options = self.preferences.graph_options();
        self.preferences = session.preferences();
        let reload_graph = self.preferences.graph_options() != before_options;
        if reload_graph {
            self.graph_request.options = self.preferences.graph_options();
            if self.session.is_some() {
                force_session_graph_limits(&mut self.graph_request.options);
            }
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
        if self.action_running {
            self.post_status("Another action is already running.", StatusTone::Info, cx);
            return false;
        }
        if !self.action_target_is_current(&intent) {
            self.post_status("The action target is no longer in the displayed graph.", StatusTone::Error, cx);
            return false;
        }
        cx.emit(AppEvent::ActionRequested(intent));
        true
    }

    /// Whether the exact repo epoch, graph revision and target commit still
    /// match the displayed snapshot. This only reads state and never notifies.
    pub fn action_target_is_current(&self, intent: &ActionIntent) -> bool {
        self.repo_epoch == intent.repo_epoch && self.graph_revision == intent.graph_revision
            && self.core_graph.as_ref().is_some_and(|graph| {
                intent.target.commit_oid().is_some_and(|oid| graph.commits.iter().any(|c| c.hash == oid))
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

    pub fn open_panel(&mut self, kind: PanelKind, cx: &mut Context<Self>) {
        cx.emit(AppEvent::OpenPanel(kind));
    }

    pub fn set_compare(&mut self, from: RowTarget, to: RowTarget, cx: &mut Context<Self>) -> bool {
        let Some(graph) = &self.graph else {
            return false;
        };
        for target in [&from, &to] {
            if let RowTarget::Commit { oid } = target {
                if !graph.commits.iter().any(|commit| &commit.hash == oid) {
                    return false;
                }
            } else {
                return false;
            }
        }
        self.compare = Some((from, to));
        cx.notify();
        true
    }

    pub fn clear_compare(&mut self, cx: &mut Context<Self>) {
        self.compare = None;
        cx.notify();
    }

    /// Emit one context target if `graph_revision` and the commit/ref identity
    /// still match the live snapshot. This never changes selection or notifies.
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

    fn on_core_notice(&mut self, notice: Notice, cx: &mut Context<Self>) {
        match notice {
            Notice::RepoChanged(_) => {
                self.graph_stale = true;
                cx.emit(AppEvent::RepoChanged {
                    generation: self.repo_session.as_ref().map_or(0, |repo| repo.generation),
                });
            }
            Notice::PromptPending(generation) => {
                cx.emit(AppEvent::PromptPending { generation });
            }
            Notice::AvatarsReady(_) => {}
        }
    }
}

fn force_session_graph_limits(options: &mut GraphOptions) {
    // T5 renders commit rows only; T7 turns these back on with the synthetic
    // rows and their target identities.
    options.show_stashes = false;
    options.show_uncommitted = false;
    options.show_untracked = false;
}

fn exact_ref_ids(graph: &GraphResult, native: &[NativeRef], raw: &[Vec<u8>]) -> Option<Vec<String>> {
    // Core projects GraphResult::refs from this same retained native catalog, in order.
    raw.iter().map(|raw| {
        graph.refs.iter().zip(native).find(|(_, reference)| &reference.raw_name == raw)
            .map(|(reference, _)| reference.ref_id.clone())
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{CommitRow, GraphLayout, GraphQuery, RefLabel};
    use crate::jobs::Jobs;
    use gpui::{AppContext as _, Entity, TestAppContext};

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

    #[gpui::test]
    fn publish_refresh_retains_oid_until_the_new_snapshot(cx: &mut TestAppContext) {
        let state = new_state(cx, "repo-a");
        let publish = |cx: &mut TestAppContext, revision: u64, snapshot: RepoGraph| {
            state.update(cx, |state, cx| {
                state.publish_graph(revision, Arc::new(snapshot), cx);
            });
        };
        publish(cx, 1, graph("repo-a", &["a", "b"]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));
        let first_epoch = state.read_with(cx, |state, _| state.selection_epoch());

        state.update(cx, |state, cx| state.refresh_graph(cx));
        assert_eq!(state.read_with(cx, |state, _| state.graph_revision()), 2);
        assert!(state.read_with(cx, |state, _| state.graph().is_none()));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));

        // `a` moved from row 0 to row 1; the OID survives the refresh.
        publish(cx, 2, graph("repo-a", &["b", "a"]));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("a".to_string()));
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch);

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
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch);
        assert!(state.update(cx, |state, cx| state.select_row(1, 1, cx)));
        assert_eq!(state.read_with(cx, |state, _| state.selected_oid().map(str::to_string)), Some("b".to_string()));
        assert_eq!(state.read_with(cx, |state, _| state.selection_epoch()), first_epoch + 1);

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
