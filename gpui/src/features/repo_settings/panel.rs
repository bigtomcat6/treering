//! Repository settings panel: a session-backed remote list.
//!
//! The panel is deliberately unmounted until T14 supplies the production
//! action owner. It reads through `JobSlot` (never the UI thread), checks the
//! repository epoch and `repo_id` before publishing a result, and renders only
//! redacted URLs. Add/edit/delete/prune require T14's action-owner adapter; the
//! typed intent builders in [`super::model`] are ready for that adapter.

use gpui::{AnyView, App, Context, Entity, IntoElement, Render, Subscription, Window, div, prelude::*};

use crate::app_state::AppState;
use crate::jobs::{JobError, JobSlot, Jobs};

use super::model::{PanelPhase, PanelState, RemoteInfo};
use super::read;

pub struct RepoSettingsPanel {
    state: Entity<AppState>,
    jobs: Jobs,
    load_slot: JobSlot,
    panel: PanelState,
    repo: Option<RepoKey>,
    _state_observer: Subscription,
}

// A config read depends on the repository binding, not the graph query or row.
#[derive(Clone, PartialEq, Eq)]
struct RepoKey {
    epoch: u64,
    id: String,
}

impl RepoKey {
    fn current(state: &AppState) -> Option<Self> {
        Some(Self {
            epoch: state.repo_epoch(),
            id: state.repo_session()?.repo_id.clone(),
        })
    }
}

impl RepoSettingsPanel {
    pub fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let observer = cx.observe(&state, |this, _, cx| this.sync_repo(cx));
        let mut this = Self {
            state,
            jobs,
            load_slot: JobSlot::default(),
            panel: PanelState::no_repository(),
            repo: None,
            _state_observer: observer,
        };
        this.sync_repo(cx);
        this
    }

    fn sync_repo(&mut self, cx: &mut Context<Self>) {
        let (repo, session) = self
            .state
            .read_with(cx, |state, _| (RepoKey::current(state), state.session()));
        if self.repo == repo {
            return;
        }
        self.repo = repo.clone();

        let (Some(repo), Some(session)) = (repo, session) else {
            self.load_slot.invalidate();
            self.panel = PanelState::no_repository();
            cx.notify();
            return;
        };

        self.panel = PanelState::loading();
        cx.notify();
        let repo_id = repo.id.clone();
        self.load_slot.start(
            &self.jobs,
            cx,
            move |cancel| {
                if cancel.is_cancelled() {
                    return Err("Remote settings read was cancelled.".into());
                }
                read::read_remotes(&session, &repo_id)
            },
            move |this, result, cx| this.on_load(result, repo, cx),
        );
    }

    fn on_load(
        &mut self,
        result: Result<Result<Vec<RemoteInfo>, String>, JobError>,
        expected_repo: RepoKey,
        cx: &mut Context<Self>,
    ) {
        let live_repo = self.state.read_with(cx, |state, _| RepoKey::current(state));
        if live_repo.as_ref() != Some(&expected_repo) {
            return;
        }
        let result = match result {
            Ok(result) => result,
            Err(JobError::Shutdown) => return,
            Err(JobError::Spawn(error)) => {
                Err(format!("Remote settings worker could not start: {error}"))
            }
            Err(JobError::Disconnected) => {
                Err("Remote settings worker stopped unexpectedly.".to_string())
            }
        };
        match result {
            Ok(remotes) => self.panel = PanelState::ready(remotes),
            Err(message) => self.panel = PanelState::error(message),
        }
        cx.notify();
    }

    #[cfg(debug_assertions)]
    pub fn panel_state(&self) -> &PanelState {
        &self.panel
    }
}

impl Render for RepoSettingsPanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("repo-settings-panel")
            .child(match &self.panel.phase {
                PanelPhase::Loading => div()
                    .id("repo-settings-loading")
                    .child("Loading remotes..."),
                PanelPhase::NoRepository => div()
                    .id("repo-settings-no-repository")
                    .child("Open a repository to edit its remotes."),
                PanelPhase::Ready => {
                    if self.panel.remotes.is_empty() {
                        div()
                            .id("repo-settings-zero-state")
                            .child("No remotes configured. Add one to fetch and push.")
                    } else {
                        div()
                            .id("repo-settings-remotes")
                            .children(self.panel.remotes.iter().enumerate().map(
                                |(index, remote)| {
                                    div()
                                        .id(("remote-row", index as u64))
                                        .child(format!(
                                            "{}: {}",
                                            remote.name,
                                            remote
                                                .fetch_display()
                                                .unwrap_or_else(|| "(URL hidden)".into())
                                        ))
                                },
                            ))
                    }
                }
                PanelPhase::Error(message) => div()
                    .id("repo-settings-error")
                    .child(format!("Could not read remotes: {}", message)),
            })
    }
}

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| RepoSettingsPanel::new(state, cx)).into()
}
