//! T15 repository-settings slice: session-backed remote reads and exact
//! remote-configuration intents.
//!
//! This module is registered in `lib.rs` only for debug/test builds so the
//! integration target can compile and exercise the real code. It is not
//! mounted: T14 owns the production action-owner adapter and the eventual
//! `mounts.rs` registration.

mod model;
mod panel;
mod read;

pub use model::{
    ActionOwner, ConfirmState, FormState, IntentError, PanelPhase, PanelState, RedactedUrl,
    RemoteInfo, SubmitError, UrlIntent, action_failure_message, build_add_remote_intent,
    build_delete_remote_intent, build_edit_remote_intent, build_prune_remote_intent, mask_url,
    submit,
};
pub use read::{read_error_message, read_remotes};
#[cfg(debug_assertions)]
pub use panel::RepoSettingsPanel;

use gpui::{AnyView, App, Entity, Window};

use crate::app_state::AppState;

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    panel::mount(state, window, cx)
}
