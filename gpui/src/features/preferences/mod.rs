//! Preferences panel and About.
//!
//! The feature owns one overlay entity. It reads and writes the one confirmed
//! preferences handle through `CoreSession`; every write is a sparse patch on a
//! serialized `JobSlot` worker, and the foreground adopts the newest confirmed
//! values once through `AppState::adopt_session_preferences`. A failed write
//! leaves the confirmed values untouched and reports the field that failed.
//!
//! The production registration is the one overlay line in `mounts.rs`, below
//! the actions modal. The panel opens from `AppEvent::OpenPanel`
//! (`PanelKind::Preferences` / `PanelKind::About`) or its Cmd+, key handler.
//! The toolbar gear is owned by T9 and is not wired here.

mod about;
mod model;
mod panel;
mod render;

pub(crate) use about::AboutLoader;
pub(crate) use model::{AboutInfo, BoolField, ChoiceField, IntField, Section};
pub(crate) use panel::{PreferencesPanel, SaveFn, WriteOutcome};
#[cfg(test)]
pub(crate) use model::{
    defaults_for_section as section_defaults, format_for_date_display as date_formatter,
};

use gpui::{AnyView, App, AppContext as _, Context, Entity, Window};

use crate::app_state::AppState;

/// Build a panel with an injected About source. Tests use this seam to prove
/// the missing-Git presentation without mutating the process environment.
#[cfg(test)]
pub(crate) fn new_with_about(
    state: Entity<AppState>,
    about: AboutLoader,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> PreferencesPanel {
    PreferencesPanel::new_with_about(state, about, window, cx)
}

/// Build a panel with both injectable seams: the About source and the settings
/// writer. Tests use this to emulate committed and uncommitted store failures.
#[cfg(test)]
pub(crate) fn new_with_seams(
    state: Entity<AppState>,
    about: AboutLoader,
    writer: Option<SaveFn>,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> PreferencesPanel {
    PreferencesPanel::new_with_seams(state, about, writer, window, cx)
}

pub(crate) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PreferencesPanel::new(state, window, cx)).into()
}
