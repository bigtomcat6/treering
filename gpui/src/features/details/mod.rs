//! Read-only detail pane for the selected commit.
//!
//! The panel owns only feature state (load status, file tree/list choice,
//! closed folders, selected file and diff). The requested repository path and
//! selected OID come from [`AppState`]; every core read runs on a `JobSlot`
//! worker and its result is accepted only for the live
//! `(repo_epoch, selection_epoch, graph_revision)` key captured before the
//! read. Rendered file rows carry that same key so an old frame's row cannot
//! start a read after a refresh with the same OID.

mod model;
mod patch;
mod render;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AnyView, App, Context, Entity, IntoElement, Render, Subscription, Window, prelude::*};

use crate::app_state::AppState;
use crate::jobs::{JobError, JobSlot, Jobs};

use model::{
    ChangeIdentity, DetailLoader, DetailView, DiffData, DiffLoader, FileView, default_detail_loader,
    default_diff_loader, load_session_details, load_session_diff,
};
use crate::session::CoreSession;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SelectionKey {
    repo_epoch: u64,
    selection_epoch: u64,
    graph_revision: u64,
    oid: String,
    repo_id: Option<String>,
    query_id: Option<String>,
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
    closed_folders: BTreeSet<String>,
    selected_file: Option<usize>,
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
        let mut panel = Self {
            state: state.clone(),
            _state_observer,
            jobs,
            selection: None,
            details_slot: JobSlot::default(),
            diff_slot: JobSlot::default(),
            details: DetailState::Idle,
            diff: DiffState::Idle,
            file_view: FileView::Tree,
            closed_folders: BTreeSet::new(),
            selected_file: None,
            detail_loader,
            diff_loader,
        };
        panel.refresh_selection(&state, cx);
        panel
    }

    fn live_key(&self, cx: &mut Context<Self>) -> Option<SelectionKey> {
        selection_key(self.state.read_with(cx, |state, _| detail_key(state)))
    }

    fn refresh_selection(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        let key = state.read_with(cx, |state, _| detail_key(state));
        if key == self.selection {
            return;
        }
        self.selection = key.clone();
        self.details_slot.invalidate();
        self.diff_slot.invalidate();
        self.details = DetailState::Idle;
        self.diff = DiffState::Idle;
        self.selected_file = None;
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
        let oid = key.oid.clone();
        if let (Some(session), Some(repo), Some(query_id)) =
            (session, repo, key.query_id.clone())
        {
            let repo_id = repo.repo_id;
            self.details_slot.start(
                &jobs,
                cx,
                move |cancel| load_session_details(&session, &repo_id, &query_id, &oid, cancel),
                move |panel, result, cx| panel.apply_details(key.clone(), result, cx),
            );
        } else {
            self.details_slot.start(
                &jobs,
                cx,
                move |cancel| loader(&path, &oid, cancel),
                move |panel, result, cx| panel.apply_details(key.clone(), result, cx),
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
        let (comparison, path, session, repo) = {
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
            (view.comparison.clone(), path, session, repo)
        };
        self.selected_file = Some(index);
        self.diff = DiffState::Loading;
        let jobs = self.jobs.clone();
        let loader = self.diff_loader.clone();
        match (identity, session, repo, key.query_id.clone()) {
            (
                ChangeIdentity::Bound { details_id, file_id },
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
        cx.notify();
    }
}

fn detail_key(state: &AppState) -> Option<SelectionKey> {
    state.selected_oid().map(|oid| SelectionKey {
        repo_epoch: state.repo_epoch(),
        selection_epoch: state.selection_epoch(),
        graph_revision: state.graph_revision(),
        oid: oid.to_string(),
        repo_id: state.repo_session().map(|repo| repo.repo_id.clone()),
        query_id: state.repo_session().and_then(|repo| repo.query_id.clone()),
    })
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
