//! Toolbar extension slots owned by the find toolbar.
//!
//! Later panels add one item each here instead of editing the find layout:
//!
//! - T12 adds the preferences (gear) entry.
//! - T14 adds the remote entry.
//! - T15 adds its own entry.
//!
//! Each entry only emits the shared typed panel request; it never holds
//! another feature's entity or opens its own overlay.

use gpui::{AnyElement, ClickEvent, Entity, IntoElement, div, prelude::*, px, rgb};

use crate::app_state::{AppState, PanelKind};

// Match the find bar's chip so the extension reads as part of the toolbar.
const CHIP_BG: u32 = 0x2a2f36;
const CHIP_HOVER: u32 = 0x363d46;
const TEXT: u32 = 0xe5e7eb;

/// Build the right-hand toolbar extension items. Each later task appends its
/// own element.
pub(super) fn items(state: Entity<AppState>) -> Vec<AnyElement> {
    vec![preferences_gear(state)]
}

/// The preferences gear. It emits `OpenPanel(PanelKind::Preferences)` through
/// the shared state, exactly like Cmd+,; the one mounted preferences overlay
/// owns the panel and its focus.
fn preferences_gear(state: Entity<AppState>) -> AnyElement {
    div()
        .id("find-preferences")
        .debug_selector(|| "find-preferences".to_string())
        .h(px(24.0))
        .px_2()
        .mr_1()
        .flex()
        .items_center()
        .rounded_sm()
        .bg(rgb(CHIP_BG))
        .text_color(rgb(TEXT))
        .text_xs()
        .cursor_pointer()
        .hover(|style| style.bg(rgb(CHIP_HOVER)))
        .child("⚙")
        .on_click(move |_: &ClickEvent, _window, cx| {
            state.update(cx, |state, cx| {
                state.open_panel(PanelKind::Preferences, cx);
            });
        })
        .into_any_element()
}
