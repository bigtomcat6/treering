//! Local write actions: context menus, one-at-a-time dialogs, progress,
//! cancellation and trusted results. This feature owns only its directory plus
//! the single overlay registration line in `mounts.rs`.

mod controller;
pub(crate) mod copy;
mod engine;
mod menu;

// The shared text field moved to `crate::widgets::TextInput`. It keeps its old
// actions-local name so every actions call site continues to compile unchanged.
mod text_field {
    pub(super) use crate::widgets::TextInput as TextField;
}

#[cfg(test)]
#[allow(dead_code)]
mod tests;

/// Narrow in-crate test surface for the T10 integration test file. It exposes
/// only the action engine/controller types the tests drive directly; no
/// production path changes.
#[cfg(test)]
pub(crate) mod testing {
    pub(crate) use super::controller::{ActionsController, DialogField, Phase};
    pub(crate) use super::engine::{
        ActionEngine, ActionEnvironment, LocalAction, LocalTarget, PreparedAction,
    };
    pub(crate) use super::menu::{CopyKind, MenuCommand, MenuItem};
}

use gpui::{AnyView, App, Entity, Window};

use crate::app_state::AppState;

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    controller::mount(state, window, cx)
}
