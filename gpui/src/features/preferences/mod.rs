//! Preferences panel and About.
//!
//! The feature owns one overlay entity. It reads and writes the one confirmed
//! preferences handle through `CoreSession`; every write is a sparse patch on a
//! serialized `JobSlot` worker, and the foreground adopts the newest confirmed
//! values once through `AppState::adopt_session_preferences`. A failed write
//! reports the field and whether the file was replaced, and never retries or
//! publishes a captured snapshot back into the shared session.
//!
//! The production registration is the one overlay line in `mounts.rs`, below
//! the actions modal. The panel opens from `AppEvent::OpenPanel`
//! (`PanelKind::Preferences` / `PanelKind::About`), its Cmd+, key handler, or
//! the find toolbar's preferences gear, which emits the same typed request.

mod about;
mod model;
mod panel;
mod render;

// These names exist for the feature's test target, which includes this module
// directly; the production mount only needs `mount` below, and the panel
// modules import each other by path.
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use about::AboutLoader;
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use model::{
    AboutInfo, BoolField, ChoiceField, IntField, Section,
    defaults_for_section as section_defaults, format_for_date_display as date_formatter,
};
#[cfg(test)]
#[allow(unused_imports)]
pub(crate) use panel::{FailureDisposition, PreferencesPanel, SaveFn, WriteOutcome};

use gpui::{AnyView, App, AppContext as _, Entity, Window};
#[cfg(test)]
use gpui::Context;

use crate::app_state::AppState;

/// Build a panel with an injected About source. Tests use this seam to prove
/// the missing-Git presentation without mutating the process environment.
#[cfg(test)]
#[allow(dead_code)]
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
#[allow(dead_code)]
pub(crate) fn new_with_seams(
    state: Entity<AppState>,
    about: AboutLoader,
    writer: Option<SaveFn>,
    window: &mut Window,
    cx: &mut Context<PreferencesPanel>,
) -> PreferencesPanel {
    PreferencesPanel::new_with_seams(state, about, writer, window, cx)
}

#[allow(dead_code)] // The test target includes this module directly and never mounts it.
pub(crate) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| panel::PreferencesPanel::new(state, window, cx))
        .into()
}
