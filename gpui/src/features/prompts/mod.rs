//! Credential prompt overlay.
//!
//! Core's askpass broker announces one pending prompt at a time through the
//! window's `PromptPending` event. This feature fetches that prompt on a
//! `JobSlot` worker, shows the Git-provided text as inert display text, and
//! answers through the same live session. Only one prompt is visible at a
//! time; the next prompt is fetched after the previous answer settles.
//!
//! Secrets never enter this feature's state: a masked answer is taken out of
//! [`SecretInput`] (which zeroes its buffer), moved directly to the answer
//! worker, and never formatted, logged or retained. Prompt text is untrusted
//! display data: control and bidi-control characters become replacement
//! characters and the rendered text is truncated.

mod controller;

use gpui::{AnyView, App, AppContext as _, Entity, Window};

use crate::app_state::AppState;

pub(crate) use controller::{MAX_PROMPT_CHARS, PromptController, prompt_display_text};

/// Overlay mount entry point. The coordinated ordered-overlay collection owns
/// the integration line; this function is the single feature-owned mount.
#[allow(dead_code)]
pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PromptController::new(state, cx)).into()
}
