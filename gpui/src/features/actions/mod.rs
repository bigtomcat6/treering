//! Local write actions: context menus, one-at-a-time dialogs, progress,
//! cancellation and trusted results. This feature owns only its directory plus
//! the single overlay registration line in `mounts.rs`.

mod controller;
mod copy;
mod engine;
mod menu;
mod text_field;

#[cfg(test)]
#[allow(dead_code)]
mod tests;

use gpui::{AnyView, App, Entity, Window};

use crate::app_state::AppState;

#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    controller::mount(state, window, cx)
}
