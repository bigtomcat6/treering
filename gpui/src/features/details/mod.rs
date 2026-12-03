//! Read-only detail pane for one change target.
//!
//! The panel owns only feature state (load status, file tree/list choice,
//! closed folders, selected file and diff). The requested repository path and
//! selected target come from [`AppState`]; every core read runs on a `JobSlot`
//! worker and its result is accepted only for the live
//! `(repo_epoch, selection_epoch, graph_revision)` key captured before the
//! read. Rendered file rows carry that same key so an old frame's row cannot
//! start a read after a refresh with the same target.

mod model;
mod patch;
mod render;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{prelude::*, AnyView, App, Context, Entity, IntoElement, Render, Subscription, Window};

use crate::app_state::{AppState, RowTarget};
use crate::jobs::{JobError, JobSlot, Jobs};

use crate::session::CoreSession;
use model::{
    default_detail_loader, default_diff_loader, load_session_details, load_session_diff, short_oid,
    ChangeIdentity, DetailLoader, DetailTarget, DetailView, DiffData, DiffLoader, FileView,
};
use treering_core::types::{Action, CompareEnd, DetailsPatch, PreferencesPatch};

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
    jobs: Jobs,
    selection: Option<SelectionKey>,
    details_slot: JobSlot,
    diff_slot: JobSlot,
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
            jobs,
            selection: None,
            details_slot: JobSlot::default(),
            diff_slot: JobSlot::default(),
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
        let (preferences_epoch, details_preferences) = state.read_with(cx, |state, _| {
            (state.preferences_epoch(), state.preferences().details)
        });
        let mut preferences_changed = false;
        if preferences_epoch != self.preferences_epoch {
            self.preferences_epoch = preferences_epoch;
            let file_view = match details_preferences.file_view {
                treering_core::types::FileView::Tree => FileView::Tree,
                treering_core::types::FileView::List => FileView::List,
            };
            if file_view != self.file_view
                || details_preferences.compact_folders != self.compact_folders
            {
                self.file_view = file_view;
                self.compact_folders = details_preferences.compact_folders;
                preferences_changed = true;
            }
        }
        let stored_compare = state.read_with(cx, |state, _| state.compare().cloned());
        if stored_compare != self.compare_pair {
            self.compare_pair = stored_compare;
            self.compare_swapped = false;
        }
        let compare_swapped = self.compare_swapped;
        let key = state.read_with(cx, |state, _| detail_key(state, compare_swapped));
        if key == self.selection {
            if preferences_changed {
                cx.notify();
            }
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
        if let (Some(session), Some(repo), Some(query_id)) = (session, repo, key.query_id.clone()) {
            let repo_id = repo.repo_id;
            self.details_slot.start(
                &jobs,
                cx,
                move |cancel| load_session_details(&session, &repo_id, &query_id, &target, cancel),
                move |panel, result, cx| panel.apply_details(key.clone(), result, cx),
            );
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
        self.persist_details_preferences(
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
        self.persist_details_preferences(
            DetailsPatch {
                file_view: None,
                compact_folders: Some(self.compact_folders),
            },
            cx,
        );
        cx.notify();
    }

    /// Write one confirmed details preference through the shared session. The
    /// local value already changed, so a write failure still keeps this window
    /// usable and reports why the choice will not persist.
    fn persist_details_preferences(&mut self, details: DetailsPatch, cx: &mut Context<Self>) {
        let patch = PreferencesPatch {
            details: Some(details),
            ..PreferencesPatch::default()
        };
        if let Err(message) = self
            .state
            .update(cx, |state, cx| state.update_preferences(patch, cx))
        {
            self.state.update(cx, |state, cx| {
                state.post_status(
                    format!("Details preference not saved: {message}"),
                    crate::app_state::StatusTone::Info,
                    cx,
                );
            });
        }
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
                    "A working-tree comparison cannot be reversed; the working tree is always the new side.",
                    crate::app_state::StatusTone::Info,
                    cx,
                );
            });
            return;
        }
        if self
            .state
            .update(cx, |state, cx| state.set_compare(to, from, cx))
        {
            // Keep the explicit swapped direction after the stored pair is
            // exchanged; the next observer pass sees the new pair as current.
            self.compare_pair = self
                .state
                .read_with(cx, |state, _| state.compare().cloned());
            self.compare_swapped = true;
            self.selection = None;
            let state = self.state.clone();
            self.refresh_selection(&state, cx);
        }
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
/// wins over a single row selection, and its direction is exactly the stored
/// `(from, to)` order (old to new by default). A comparison whose commit
/// endpoint is no longer in the displayed graph falls back to the row
/// selection so a filtered reload cannot keep a stale range alive.
fn detail_key(state: &AppState, compare_swapped: bool) -> Option<SelectionKey> {
    let compare = state
        .compare()
        .filter(|(from, to)| compare_endpoints_current(state, from, to));
    let (target, selection_epoch) = if let Some((from, to)) = compare {
        let (mut from, mut to) = (
            row_target_to_compare_end(from)?,
            row_target_to_compare_end(to)?,
        );
        if let (CompareEnd::Commit { oid: from_oid }, CompareEnd::Commit { oid: to_oid }) =
            (&from, &to)
        {
            if let Some(graph) = state.graph() {
                // The lower row in the graph is older. Default direction is old
                // to new; the panel-local swap flips it after the pair was set.
                let from_index = graph
                    .commits
                    .iter()
                    .position(|commit| &commit.hash == from_oid);
                let to_index = graph
                    .commits
                    .iter()
                    .position(|commit| &commit.hash == to_oid);
                if let (Some(from_index), Some(to_index)) = (from_index, to_index) {
                    if from_index < to_index {
                        std::mem::swap(&mut from, &mut to);
                    }
                }
            }
        }
        let (from, to) = if compare_swapped {
            (to, from)
        } else {
            (from, to)
        };
        (DetailTarget::Compare { from, to }, state.selection_epoch())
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
        repo_id: state.repo_session().map(|repo| repo.repo_id.clone()),
        query_id: state.repo_session().and_then(|repo| repo.query_id.clone()),
        compare_swapped: state.compare().is_some() && compare_swapped,
    })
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

fn row_target_to_compare_end(target: &RowTarget) -> Option<CompareEnd> {
    match target {
        RowTarget::Commit { oid } => Some(CompareEnd::Commit { oid: oid.clone() }),
        RowTarget::Stash { .. } => None,
        RowTarget::Uncommitted => Some(CompareEnd::Uncommitted),
    }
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
