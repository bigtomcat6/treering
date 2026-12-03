//! Read-only detail pane for one change target.
//!
//! The panel owns only feature state (load status, file tree/list choice,
//! closed folders, selected file and diff). The requested repository path and
//! selected target come from [`AppState`]; every core read runs on a `JobSlot`
//! worker and its result is accepted only for the live
//! `(repo_epoch, selection_epoch, graph_revision)` key captured before the
//! read. Rendered file rows carry that same key so an old frame's row cannot
//! start a read after a refresh with the same target.

mod direction;
mod model;
mod patch;
mod render;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{prelude::*, AnyView, App, Context, Entity, IntoElement, Render, Subscription, Window};

use crate::app_state::{AppEvent, AppState, RowTarget};
use crate::jobs::{JobError, JobSlot, Jobs};

use crate::session::CoreSession;
use model::{
    default_detail_loader, default_diff_loader, load_session_details, load_session_diff, short_oid,
    ChangeIdentity, DetailLoader, DetailTarget, DetailView, DiffData, DiffLoader, FileView,
};
use treering_core::types::{Action, ChangeStatus, CompareEnd, DetailsPatch, PreferencesPatch};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SelectionKey {
    repo_epoch: u64,
    selection_epoch: u64,
    graph_revision: u64,
    target: DetailTarget,
    repo_id: Option<String>,
    query_id: Option<String>,
    compare_swapped: bool,
}

pub(super) enum DetailState {
    Idle,
    /// A target is retained but its session-backed page has not been published
    /// for the current graph revision yet. No read may start from the previous
    /// query, because its reply would be relabelled under the newer revision.
    Waiting,
    Loading,
    Ready(Arc<DetailView>),
    Failed(String),
}

pub(super) enum DiffState {
    Idle,
    Loading,
    Ready(Arc<DiffData>),
    Failed(String),
}

/// One open file context menu. Only a commit-backed target can offer a file
/// reset because the core action needs its exact details/file identity.
#[derive(Clone)]
pub(super) struct FileMenu {
    oid: String,
    details_id: String,
    file_id: String,
    path: String,
    key: SelectionKey,
}

pub(super) struct DetailsPanel {
    state: Entity<AppState>,
    _state_observer: Subscription,
    _preferences_subscription: Subscription,
    jobs: Jobs,
    selection: Option<SelectionKey>,
    details_slot: JobSlot,
    diff_slot: JobSlot,
    preferences_slot: JobSlot,
    details: DetailState,
    diff: DiffState,
    file_view: FileView,
    compact_folders: bool,
    preferences_epoch: u64,
    closed_folders: BTreeSet<String>,
    selected_file: Option<usize>,
    compare_pair: Option<(RowTarget, RowTarget)>,
    compare_swapped: bool,
    file_menu: Option<FileMenu>,
    detail_loader: DetailLoader,
    diff_loader: DiffLoader,
    /// One queued sparse patch for the details fields. Clicks that arrive while
    /// a write is in flight merge here, so writes stay ordered and can never
    /// invert two changes to the same field.
    pending_preferences: DetailsPatch,
    preferences_busy: bool,
}

pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| DetailsPanel::new(state, default_detail_loader(), default_diff_loader(), cx))
        .into()
}

impl DetailsPanel {
    fn new(
        state: Entity<AppState>,
        detail_loader: DetailLoader,
        diff_loader: DiffLoader,
        cx: &mut Context<Self>,
    ) -> Self {
        let observer_state = state.clone();
        let _state_observer = cx.observe(&observer_state, |panel: &mut Self, state, cx| {
            panel.refresh_selection(&state, cx);
        });
        let preferences_state = state.clone();
        let _preferences_subscription = cx.subscribe(
            &preferences_state,
            |panel: &mut Self, _state, event: &AppEvent, cx| {
                if matches!(event, AppEvent::PreferencesChanged { .. }) {
                    panel.sync_details_preferences(cx);
                }
            },
        );
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let preferences = state.read_with(cx, |state, _| state.preferences());
        let preferences_epoch = state.read_with(cx, |state, _| state.preferences_epoch());
        let file_view = match preferences.details.file_view {
            treering_core::types::FileView::Tree => FileView::Tree,
            treering_core::types::FileView::List => FileView::List,
        };
        let mut panel = Self {
            state: state.clone(),
            _state_observer,
            _preferences_subscription,
            jobs,
            selection: None,
            details_slot: JobSlot::default(),
            diff_slot: JobSlot::default(),
            preferences_slot: JobSlot::default(),
            details: DetailState::Idle,
            diff: DiffState::Idle,
            file_view,
            compact_folders: preferences.details.compact_folders,
            preferences_epoch,
            closed_folders: BTreeSet::new(),
            selected_file: None,
            compare_pair: None,
            compare_swapped: false,
            file_menu: None,
            detail_loader,
            diff_loader,
            pending_preferences: DetailsPatch::default(),
            preferences_busy: false,
        };
        panel.refresh_selection(&state, cx);
        panel
    }

    fn live_key(&self, cx: &mut Context<Self>) -> Option<SelectionKey> {
        let compare_swapped = self.compare_swapped;
        selection_key(
            self.state
                .read_with(cx, |state, _| detail_key(state, compare_swapped)),
        )
    }

    fn refresh_selection(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        self.sync_details_preferences(cx);
        let stored_compare = state.read_with(cx, |state, _| state.compare().cloned());
        if stored_compare != self.compare_pair {
            self.compare_pair = stored_compare;
            self.compare_swapped = false;
        }
        let compare_swapped = self.compare_swapped;
        let key = state.read_with(cx, |state, _| detail_key(state, compare_swapped));
        if key == self.selection {
            return;
        }
        self.selection = key.clone();
        self.details_slot.invalidate();
        self.diff_slot.invalidate();
        self.details = DetailState::Idle;
        self.diff = DiffState::Idle;
        self.selected_file = None;
        self.file_menu = None;
        self.closed_folders.clear();
        if let Some(key) = key {
            let (path, session, repo) = state.read_with(cx, |state, _| {
                (
                    state.requested_path().to_path_buf(),
                    state.session(),
                    state.repo_session().cloned(),
                )
            });
            self.details = DetailState::Loading;
            self.start_details(key, path, session, repo, cx);
        }
        cx.notify();
    }

    fn start_details(
        &mut self,
        key: SelectionKey,
        path: PathBuf,
        session: Option<Arc<CoreSession>>,
        repo: Option<crate::session::RepoSession>,
        cx: &mut Context<Self>,
    ) {
        let jobs = self.jobs.clone();
        let loader = self.detail_loader.clone();
        let target = key.target.clone();
        let session_backed = session.is_some() && repo.is_some();
        if let (Some(session), Some(repo), Some(query_id)) = (session, repo, key.query_id.clone()) {
            let repo_id = repo.repo_id;
            self.details_slot.start(
                &jobs,
                cx,
                move |cancel| load_session_details(&session, &repo_id, &query_id, &target, cancel),
                move |panel, result, cx| panel.apply_details(key.clone(), result, cx),
            );
        } else if session_backed {
            // A session-backed target must read through the page that is
            // published for this graph revision. Reusing the previous query or
            // reopening the repository by OID here would publish data under a
            // revision it does not belong to.
            self.details = DetailState::Waiting;
        } else if let DetailTarget::Commit { oid } = &key.target {
            let oid = oid.clone();
            self.details_slot.start(
                &jobs,
                cx,
                move |cancel| loader(&path, &oid, cancel),
                move |panel, result, cx| panel.apply_details(key.clone(), result, cx),
            );
        } else {
            self.details = DetailState::Failed(
                "Stash, working-tree and comparison details need the core session.".into(),
            );
        }
        cx.notify();
    }

    fn apply_details(
        &mut self,
        key: SelectionKey,
        result: Result<Result<DetailView, String>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if self.selection.as_ref() != Some(&key) || self.live_key(cx).as_ref() != Some(&key) {
            return;
        }
        self.details = match result {
            Ok(Ok(view)) => DetailState::Ready(Arc::new(view)),
            Ok(Err(message)) => DetailState::Failed(message),
            Err(error) => DetailState::Failed(job_error(error)),
        };
        cx.notify();
    }

    fn select_file(
        &mut self,
        index: usize,
        identity: ChangeIdentity,
        action_key: SelectionKey,
        cx: &mut Context<Self>,
    ) {
        // The row belongs to the frame that rendered `action_key`. Refuse a
        // click whose repository, selection or graph revision is no longer
        // live, and then require the live change identity to match.
        if self.selection.as_ref() != Some(&action_key)
            || self.live_key(cx).as_ref() != Some(&action_key)
        {
            return;
        }
        let key = action_key;
        let (comparison, label, path, session, repo) = {
            let DetailState::Ready(view) = &self.details else {
                return;
            };
            let Some(change) = view.changes.get(index) else {
                return;
            };
            // The row belongs to the render that produced it. A stale click
            // after another details result must not start a mismatched read.
            if change.identity != identity {
                return;
            }
            let (path, session, repo) = self.state.read_with(cx, |state, _| {
                (
                    state.requested_path().to_path_buf(),
                    state.session(),
                    state.repo_session().cloned(),
                )
            });
            (
                view.comparison.clone(),
                view.comparison_label(),
                path,
                session,
                repo,
            )
        };
        self.selected_file = Some(index);
        self.diff = DiffState::Loading;
        let jobs = self.jobs.clone();
        let loader = self.diff_loader.clone();
        match (identity, session, repo, key.query_id.clone()) {
            (
                ChangeIdentity::Bound {
                    details_id,
                    file_id,
                },
                Some(session),
                Some(repo),
                Some(query_id),
            ) => {
                let repo_id = repo.repo_id;
                self.diff_slot.start(
                    &jobs,
                    cx,
                    move |cancel| {
                        load_session_diff(
                            &session,
                            &repo_id,
                            &query_id,
                            &details_id,
                            &file_id,
                            &comparison,
                            label,
                            cancel,
                        )
                    },
                    move |panel, result, cx| panel.apply_diff(key.clone(), index, result, cx),
                );
            }
            (ChangeIdentity::Native(raw), _, _, _) => {
                self.diff_slot.start(
                    &jobs,
                    cx,
                    move |cancel| loader(&path, &comparison, &raw, cancel),
                    move |panel, result, cx| panel.apply_diff(key.clone(), index, result, cx),
                );
            }
            (ChangeIdentity::Bound { .. }, _, _, _) => {
                self.diff = DiffState::Failed("Diff identity is no longer available.".into());
                return;
            }
        }
        cx.notify();
    }

    fn apply_diff(
        &mut self,
        key: SelectionKey,
        index: usize,
        result: Result<Result<DiffData, String>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if self.selection.as_ref() != Some(&key)
            || self.selected_file != Some(index)
            || self.live_key(cx).as_ref() != Some(&key)
        {
            return;
        }
        self.diff = match result {
            Ok(Ok(diff)) => DiffState::Ready(Arc::new(diff)),
            Ok(Err(message)) => DiffState::Failed(message),
            Err(error) => DiffState::Failed(job_error(error)),
        };
        cx.notify();
    }

    fn toggle_folder(&mut self, key: String, cx: &mut Context<Self>) {
        if !self.closed_folders.insert(key.clone()) {
            self.closed_folders.remove(&key);
        }
        cx.notify();
    }

    fn toggle_file_view(&mut self, cx: &mut Context<Self>) {
        self.file_view = match self.file_view {
            FileView::Tree => FileView::List,
            FileView::List => FileView::Tree,
        };
        self.queue_details_preferences(
            DetailsPatch {
                file_view: Some(match self.file_view {
                    FileView::Tree => treering_core::types::FileView::Tree,
                    FileView::List => treering_core::types::FileView::List,
                }),
                compact_folders: None,
            },
            cx,
        );
        cx.notify();
    }

    fn toggle_compact_folders(&mut self, cx: &mut Context<Self>) {
        self.compact_folders = !self.compact_folders;
        self.queue_details_preferences(
            DetailsPatch {
                file_view: None,
                compact_folders: Some(self.compact_folders),
            },
            cx,
        );
        cx.notify();
    }

    /// Queue one confirmed details preference change. The local value already
    /// changed; one worker write at a time keeps click order and never blocks
    /// the UI callback on the settings store.
    fn queue_details_preferences(&mut self, patch: DetailsPatch, cx: &mut Context<Self>) {
        merge_details_patch(&mut self.pending_preferences, patch);
        self.start_preferences_write(cx);
    }

    fn start_preferences_write(&mut self, cx: &mut Context<Self>) {
        if self.preferences_busy || details_patch_is_empty(&self.pending_preferences) {
            return;
        }
        let patch = std::mem::take(&mut self.pending_preferences);
        let preferences_patch = PreferencesPatch {
            details: Some(patch),
            ..PreferencesPatch::default()
        };
        let session = self.state.read_with(cx, |state, _| state.session());
        let Some(session) = session else {
            // A path-only fixture window has no session; its preferences are
            // in-memory only, so this stays a local state update.
            if let Err(message) = self.state.update(cx, |state, cx| {
                state.update_preferences(preferences_patch, cx)
            }) {
                self.post_preferences_error(message, cx);
            }
            self.sync_details_preferences(cx);
            return;
        };
        self.preferences_busy = true;
        let jobs = self.jobs.clone();
        self.preferences_slot.start(
            &jobs,
            cx,
            move |_| session.update_preferences(preferences_patch),
            |panel: &mut DetailsPanel, result, cx| panel.finish_preferences_write(result, cx),
        );
    }

    fn finish_preferences_write(
        &mut self,
        result: Result<
            Result<
                (treering_core::types::Preferences, Option<String>),
                crate::session::SessionError,
            >,
            JobError,
        >,
        cx: &mut Context<Self>,
    ) {
        self.preferences_busy = false;
        match result {
            Ok(Ok((_preferences, warning))) => {
                self.state.update(cx, |state, cx| {
                    state.adopt_session_preferences(cx);
                    if let Some(warning) = warning {
                        state.post_status(warning, crate::app_state::StatusTone::Info, cx);
                    }
                });
            }
            Ok(Err(error)) => {
                self.post_preferences_error(error.message().to_string(), cx);
            }
            Err(JobError::Shutdown) => {}
            Err(error) => self.post_preferences_error(format!("{error:?}"), cx),
        }
        if details_patch_is_empty(&self.pending_preferences) {
            // No newer click is waiting: adopt the confirmed values, including
            // any patch another panel wrote meanwhile.
            self.sync_details_preferences(cx);
        } else {
            // A newer click arrived during the write. Keep its optimistic
            // value; write it now so the store sees clicks in order.
            self.start_preferences_write(cx);
        }
        cx.notify();
    }

    /// Adopt the shared details presentation preferences when this panel is not
    /// mid-write. `PreferencesChanged` and every state notification both call
    /// this, so an external patch reaches a mounted panel.
    fn sync_details_preferences(&mut self, cx: &mut Context<Self>) {
        if self.preferences_busy || !details_patch_is_empty(&self.pending_preferences) {
            return;
        }
        let (epoch, details_preferences) = self.state.read_with(cx, |state, _| {
            (state.preferences_epoch(), state.preferences().details)
        });
        if epoch == self.preferences_epoch {
            return;
        }
        self.preferences_epoch = epoch;
        let file_view = match details_preferences.file_view {
            treering_core::types::FileView::Tree => FileView::Tree,
            treering_core::types::FileView::List => FileView::List,
        };
        if file_view != self.file_view
            || details_preferences.compact_folders != self.compact_folders
        {
            self.file_view = file_view;
            self.compact_folders = details_preferences.compact_folders;
            cx.notify();
        }
    }

    fn post_preferences_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.post_status(
                format!("Details preference not saved: {message}"),
                crate::app_state::StatusTone::Info,
                cx,
            );
        });
    }

    pub(super) fn view_token(&self) -> String {
        self.selection
            .as_ref()
            .map(|key| {
                let base = format!(
                    "{}-{}-{}",
                    key.repo_epoch, key.selection_epoch, key.graph_revision
                );
                match target_token(&key.target) {
                    Some(target) => format!("{base}-{target}"),
                    None => base,
                }
            })
            .unwrap_or_else(|| "none".to_string())
    }

    pub(super) fn header_title(&self) -> String {
        match self.selection.as_ref().map(|key| &key.target) {
            Some(DetailTarget::Compare { from, to }) => format!(
                "Comparing {} → {}",
                compare_end_label(from),
                compare_end_label(to)
            ),
            Some(DetailTarget::Stash { .. }) => "Stash details".to_string(),
            Some(DetailTarget::Uncommitted) => "Uncommitted changes".to_string(),
            _ => "Commit details".to_string(),
        }
    }

    /// Invert the effective comparison direction. The retained pair itself is
    /// never rewritten: orientation is panel-local, so each click alternates and
    /// a genuinely new pair starts from the graph's old-to-new order again.
    pub(super) fn swap_compare(&mut self, cx: &mut Context<Self>) {
        let Some((from, to)) = self
            .state
            .read_with(cx, |state, _| state.compare().cloned())
        else {
            return;
        };
        if matches!(from, RowTarget::Uncommitted) || matches!(to, RowTarget::Uncommitted) {
            self.state.update(cx, |state, cx| {
                state.post_status(
                    "A working-tree comparison is always read from the commit to the working tree; reversing it needs core support that is not available.",
                    crate::app_state::StatusTone::Info,
                    cx,
                );
            });
            return;
        }
        if matches!(from, RowTarget::Stash { .. }) || matches!(to, RowTarget::Stash { .. }) {
            return;
        }
        if !matches!(from, RowTarget::Commit { .. }) || !matches!(to, RowTarget::Commit { .. }) {
            return;
        }
        self.compare_swapped = !self.compare_swapped;
        // Force one fresh read for the new direction instead of accepting the
        // current frame's rows.
        self.selection = None;
        let state = self.state.clone();
        self.refresh_selection(&state, cx);
    }

    pub(super) fn clear_compare(&mut self, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| state.clear_compare(cx));
        self.compare_pair = None;
        self.compare_swapped = false;
        self.selection = None;
        let state = self.state.clone();
        self.refresh_selection(&state, cx);
    }

    pub(super) fn open_file_menu(
        &mut self,
        oid: String,
        details_id: String,
        file_id: String,
        path: String,
        key: SelectionKey,
        cx: &mut Context<Self>,
    ) {
        if self.selection.as_ref() != Some(&key) || self.live_key(cx).as_ref() != Some(&key) {
            return;
        }
        self.file_menu = Some(FileMenu {
            oid,
            details_id,
            file_id,
            path,
            key,
        });
        cx.notify();
    }

    pub(super) fn close_file_menu(&mut self, cx: &mut Context<Self>) {
        if self.file_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Emit the reset-file intent. The actions panel confirms and executes it;
    /// this panel never calls a core write. The intent is stamped with the
    /// rendered selection key, and `request_action` revalidates it.
    pub(super) fn request_file_reset(&mut self, cx: &mut Context<Self>) {
        let Some(menu) = self.file_menu.take() else {
            return;
        };
        if self.selection.as_ref() != Some(&menu.key)
            || self.live_key(cx).as_ref() != Some(&menu.key)
        {
            cx.notify();
            return;
        }
        let key = menu.key.clone();
        if !matches!(key.target, DetailTarget::Commit { .. }) {
            self.state.update(cx, |state, cx| {
                state.post_status(
                    "Only a commit target can reset a file to its revision.",
                    crate::app_state::StatusTone::Info,
                    cx,
                );
            });
            return;
        }
        // The menu captures a row; accept it only while the current details
        // still contain that exact core details/file identity, and only when
        // the file has a destination revision to reset to.
        let current = match &self.details {
            DetailState::Ready(view) => view.changes.iter().any(|change| {
                change.status != ChangeStatus::D
                    && change.to.is_some()
                    && matches!(
                        &change.identity,
                        ChangeIdentity::Bound {
                            details_id,
                            file_id,
                        } if details_id == &menu.details_id && file_id == &menu.file_id
                    )
            }),
            _ => false,
        };
        if !current {
            self.state.update(cx, |state, cx| {
                state.post_status(
                    "The file reset target is no longer current.",
                    crate::app_state::StatusTone::Error,
                    cx,
                );
            });
            return;
        }
        let intent = crate::session::ActionIntent {
            repo_epoch: key.repo_epoch,
            graph_revision: key.graph_revision,
            action: Action::ResetFileToRevision {
                details_id: menu.details_id.clone(),
                file_id: menu.file_id.clone(),
            },
            target: RowTarget::Commit {
                oid: menu.oid.clone(),
            },
            description: format!("Reset {} to this revision", menu.path),
            needs_dialog: true,
        };
        self.state.update(cx, |state, cx| {
            if !state.request_action(intent, cx) {
                state.post_status(
                    "The file reset target is no longer current.",
                    crate::app_state::StatusTone::Error,
                    cx,
                );
            }
        });
        cx.notify();
    }
}

fn target_token(target: &DetailTarget) -> Option<String> {
    match target {
        DetailTarget::Commit { .. } => None,
        DetailTarget::Stash { stash_id } => Some(format!("stash-{stash_id}")),
        DetailTarget::Uncommitted => Some("worktree".to_string()),
        DetailTarget::Compare { from, to } => Some(format!(
            "compare-{}-{}",
            compare_end_label(from),
            compare_end_label(to)
        )),
    }
}

fn compare_end_label(end: &CompareEnd) -> String {
    match end {
        CompareEnd::Commit { oid } => short_oid(oid).to_string(),
        CompareEnd::Uncommitted => "Working tree".to_string(),
    }
}

/// Resolve the live details target from the shared state. A retained comparison
/// wins over a single row selection. A comparison whose commit endpoint is no
/// longer in the displayed graph falls back to the row selection so a filtered
/// reload cannot keep a stale range alive.
///
/// The session identities come from the page that is published together with
/// the displayed graph, never from an older retained query. During a refresh
/// they are `None`, so the panel waits instead of reading the previous query
/// under the new graph revision.
fn detail_key(state: &AppState, compare_swapped: bool) -> Option<SelectionKey> {
    let (repo_id, query_id) = match published_page(state) {
        Some((repo_id, query_id)) => (Some(repo_id), Some(query_id)),
        None => (None, None),
    };
    let compare = state
        .compare()
        .filter(|(from, to)| compare_endpoints_current(state, from, to));
    let (target, selection_epoch) = if let Some((from, to)) = compare {
        let graph = state.graph();
        let position = |oid: &str| {
            graph
                .as_ref()
                .and_then(|graph| graph.commits.iter().position(|commit| commit.hash == oid))
        };
        // A comparison exists but no core-readable direction does (for example
        // the same commit twice). Showing a single commit under the comparison
        // title would relabel unrelated data, so the panel stays idle.
        let target = ordered_compare_target(from, to, compare_swapped, position)?;
        (target, state.selection_epoch())
    } else {
        match state.selection()? {
            RowTarget::Commit { oid } => (
                DetailTarget::Commit { oid: oid.clone() },
                state.selection_epoch(),
            ),
            RowTarget::Stash { stash_id } => (
                DetailTarget::Stash {
                    stash_id: stash_id.clone(),
                },
                state.selection_epoch(),
            ),
            RowTarget::Uncommitted => (DetailTarget::Uncommitted, state.selection_epoch()),
        }
    };
    Some(SelectionKey {
        repo_epoch: state.repo_epoch(),
        selection_epoch,
        graph_revision: state.graph_revision(),
        target,
        repo_id,
        query_id,
        compare_swapped: state.compare().is_some() && compare_swapped,
    })
}

/// The session identities of the currently published page: the displayed graph
/// and the retained core result must both exist and the retained query id must
/// still match the repo session. Anything else means a refresh or replacement
/// is in progress.
fn published_page(state: &AppState) -> Option<(String, String)> {
    let core_graph = state.core_graph()?;
    state.graph()?;
    let repo = state.repo_session()?;
    if repo.query_id.as_deref() != Some(core_graph.query_id.as_str()) {
        return None;
    }
    Some((repo.repo_id.clone(), core_graph.query_id.clone()))
}

/// Resolve one comparison into the read direction the model may request.
///
/// Core reads a range as `commit → commit` or `commit → working tree`; it
/// rejects a working-tree endpoint as the old side. A commit-to-commit pair
/// defaults to the graph's old-to-new order and flips with `swapped`. A mixed
/// pair is always shown in the one supported direction, so the title, the file
/// sides/status and the diff cannot disagree. Stash endpoints and two working
/// trees have no core-readable range at all.
fn ordered_compare_target(
    from: &RowTarget,
    to: &RowTarget,
    swapped: bool,
    position: impl Fn(&str) -> Option<usize>,
) -> Option<DetailTarget> {
    let from_end = row_target_end(from);
    let to_end = row_target_end(to);
    match direction::resolve(&from_end, &to_end, swapped, position)? {
        direction::Direction::Commits { from, to } => Some(DetailTarget::Compare {
            from: CompareEnd::Commit { oid: from },
            to: CompareEnd::Commit { oid: to },
        }),
        direction::Direction::CommitToWorktree { commit } => Some(DetailTarget::Compare {
            from: CompareEnd::Commit { oid: commit },
            to: CompareEnd::Uncommitted,
        }),
    }
}

fn row_target_end(target: &RowTarget) -> direction::End {
    match target {
        RowTarget::Commit { oid } => direction::End::Commit(oid.clone()),
        RowTarget::Uncommitted => direction::End::Uncommitted,
        RowTarget::Stash { .. } => direction::End::Unsupported,
    }
}

/// Whether one stored comparison can be reversed in the UI. Core cannot read a
/// working-tree endpoint as the old side, so the swap control is only offered
/// for two commits.
fn compare_can_reverse(target: &DetailTarget) -> bool {
    matches!(
        target,
        DetailTarget::Compare {
            from: CompareEnd::Commit { .. },
            to: CompareEnd::Commit { .. },
        }
    )
}

fn merge_details_patch(target: &mut DetailsPatch, patch: DetailsPatch) {
    if patch.file_view.is_some() {
        target.file_view = patch.file_view;
    }
    if patch.compact_folders.is_some() {
        target.compact_folders = patch.compact_folders;
    }
}

fn details_patch_is_empty(patch: &DetailsPatch) -> bool {
    patch.file_view.is_none() && patch.compact_folders.is_none()
}

fn compare_endpoints_current(state: &AppState, from: &RowTarget, to: &RowTarget) -> bool {
    let commit_displayed = |target: &RowTarget| match target {
        RowTarget::Commit { oid } => state
            .graph()
            .is_some_and(|graph| graph.commits.iter().any(|commit| &commit.hash == oid)),
        RowTarget::Stash { .. } => false,
        RowTarget::Uncommitted => true,
    };
    commit_displayed(from) && commit_displayed(to)
}

fn selection_key(key: Option<SelectionKey>) -> Option<SelectionKey> {
    key
}

fn job_error(error: JobError) -> String {
    match error {
        JobError::Spawn(message) => format!("Detail worker did not start: {message}"),
        JobError::Disconnected => "Detail worker stopped without a result".to_string(),
        JobError::Shutdown => "Detail loading stopped during shutdown".to_string(),
    }
}

impl Render for DetailsPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        render::render_panel(self, cx)
    }
}
