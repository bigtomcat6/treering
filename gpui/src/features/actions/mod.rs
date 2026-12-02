//! Local write actions: context menus, one-at-a-time dialogs, progress,
//! cancellation and trusted results. This feature owns only its directory plus
//! the single overlay registration line in `mounts.rs`.

mod controller;
mod copy;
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

use gpui::{AnyView, App, Entity, Window};

use crate::app_state::AppState;

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    controller::mount(state, window, cx)
}
