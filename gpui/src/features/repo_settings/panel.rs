//! Repository settings panel: a session-backed remote list.
//!
//! The panel is deliberately unmounted until T14 supplies the production
//! action owner. It reads through `JobSlot` (never the UI thread), checks the
//! repository epoch and `repo_id` before publishing a result, and renders only
//! redacted URLs. Add/edit/delete/prune require T14's action-owner adapter; the
//! typed intent builders in [`super::model`] are ready for that adapter.

use gpui::{AnyView, App, Context, Entity, IntoElement, Render, Window, div, prelude::*};
use std::sync::Arc;

use crate::app_state::AppState;
use crate::jobs::{JobSlot, Jobs};
use crate::session::CoreSession;

use super::model::{PanelPhase, PanelState, RemoteInfo};
use super::read;

pub struct RepoSettingsPanel {
    state: Entity<AppState>,
    jobs: Jobs,
    load_slot: JobSlot,
    panel: PanelState,
    repo_epoch_at_load: u64,
    repo_id_at_load: Option<String>,
}

impl RepoSettingsPanel {
    fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let mut this = Self {
            state,
            jobs,
            load_slot: JobSlot::default(),
            panel: PanelState::loading(),
            repo_epoch_at_load: 0,
            repo_id_at_load: None,
        };
        this.reload(cx);
        this
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let (session, repo_id, epoch) = self.state.read_with(cx, |state, _| {
            (
                state.session(),
                state.repo_session().map(|repo| repo.repo_id.clone()),
                state.repo_epoch(),
            )
        });
        self.repo_epoch_at_load = epoch;
        self.repo_id_at_load = repo_id.clone();

        let (Some(session), Some(repo_id)) = (session, repo_id) else {
            self.panel = PanelState::no_repository();
            cx.notify();
            return;
        };

        self.panel = PanelState::loading();
        cx.notify();
        self.load_slot.start(
            &self.jobs,
            cx,
            move |_cancel| read_remotes_for_ui(&session, &repo_id),
            move |this, result, cx| this.on_load(result, epoch, cx),
        );
    }

    fn on_load(
        &mut self,
        result: Result<Result<Vec<RemoteInfo>, String>, crate::jobs::JobError>,
        expected_epoch: u64,
        cx: &mut Context<Self>,
    ) {
        let result = match result {
            Ok(result) => result,
            Err(crate::jobs::JobError::Shutdown) => return,
            Err(crate::jobs::JobError::Spawn(error)) => {
                Err(format!("Remote settings worker could not start: {error}"))
            }
            Err(crate::jobs::JobError::Disconnected) => {
                Err("Remote settings worker stopped unexpectedly.".to_string())
            }
        };
        let live = self.state.read_with(cx, |state, _| {
            (
                state.repo_epoch(),
                state.repo_session().map(|repo| repo.repo_id.clone()),
            )
        });
        if live.0 != expected_epoch || live.1.as_deref() != self.repo_id_at_load.as_deref() {
            return; // stale result from another repository or snapshot
        }
        match result {
            Ok(remotes) => self.panel = PanelState::ready(remotes),
            Err(message) => self.panel = PanelState::error(message),
        }
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn panel_state(&self) -> &PanelState {
        &self.panel
    }
}

fn read_remotes_for_ui(
    session: &Arc<CoreSession>,
    repo_id: &str,
) -> Result<Vec<RemoteInfo>, String> {
    read::read_remotes(session.as_ref(), repo_id)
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
