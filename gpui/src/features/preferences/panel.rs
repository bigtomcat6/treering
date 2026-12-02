//! Preferences panel state: one serialized settings-write worker and the
//! confirmed core snapshot every control is reconciled against.
//!
//! The panel owns only its widgets and queue. It writes one sparse patch at a
//! time through [`CoreSession::update_preferences`]; on the foreground it adopts
//! the newest confirmed values once through [`AppState::adopt_session_preferences`].
//! A failed write never advances the confirmed snapshot: the affected control
//! returns to the last confirmed value and the panel shows the field error.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AnyWindowHandle, Context, Entity, FocusHandle, IntoElement, Render, Subscription,
    Window, div, prelude::*,
};
use treering_core::types::{Preferences, PreferencesPatch};

use crate::app_state::{AppEvent, AppState, PanelKind};
use crate::jobs::{JobError, JobSlot, Jobs};
use crate::session::{CoreSession, StorageMode};
use crate::widgets::{Checkbox, ConfirmDialog, Select, SelectOption, Stepper};

use super::about::{self, AboutLoader};
use super::model::{
    AboutInfo, BoolField, ChoiceField, FieldKey, IntField, Section, section_defaults,
};
use super::render;

#[derive(Clone)]
pub(crate) struct AboutState {
    pub(crate) loading: bool,
    pub(crate) info: AboutInfo,
}

impl AboutState {
    fn loading() -> Self {
        Self {
            loading: true,
            info: AboutInfo::unknown(),
        }
    }
}

pub(crate) struct Controls {
    pub(crate) bools: Vec<(BoolField, Entity<Checkbox>)>,
    pub(crate) choices: Vec<(ChoiceField, Entity<Select>)>,
    pub(crate) ints: Vec<(IntField, Entity<Stepper>)>,
    pub(crate) nav: Vec<(Section, FocusHandle)>,
    pub(crate) restore: Vec<(Section, FocusHandle)>,
    pub(crate) close: FocusHandle,
    pub(crate) confirm: Option<Entity<ConfirmDialog>>,
}

struct QueuedSave {
    patch: PreferencesPatch,
    field: FieldKey,
}

pub(crate) struct FieldError {
    pub(crate) field: FieldKey,
    pub(crate) message: String,
}

pub(crate) struct PreferencesPanel {
    app: Entity<AppState>,
    about_loader: AboutLoader,
    pub(crate) about: AboutState,
    pub(crate) confirmed: Preferences,
    pub(crate) section: Section,
    pub(crate) visible: bool,
    pub(crate) error: Option<FieldError>,
    pending_restore: Option<Section>,
    pub(crate) controls: Controls,
    syncing: Rc<Cell<bool>>,
    focus: FocusHandle,
    focus_pending: bool,
    return_focus: Option<FocusHandle>,
    _window_handle: AnyWindowHandle,
    pub(crate) read_only: Option<String>,
    saving: bool,
    generation: u64,
    queue: VecDeque<QueuedSave>,
    slot: JobSlot,
    about_slot: JobSlot,
    _state_subscription: Option<Subscription>,
    _shortcut_subscription: Option<Subscription>,
}

impl PreferencesPanel {
    pub(crate) fn new(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let loader = about::session_loader(state.read_with(cx, |state, _| state.session()));
        Self::new_with_about(state, loader, window, cx)
    }

    /// Test seam: inject the About source so the missing-Git presentation can
    /// be exercised without changing this process's PATH or bootstrap state.
    pub(crate) fn new_with_about(
        state: Entity<AppState>,
        about_loader: AboutLoader,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let confirmed = state.read_with(cx, |state, _| state.preferences());
        let read_only = state.read_with(cx, |state, _| read_only_reason(state));
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let focus = cx.focus_handle();
        let window_handle = window.window_handle();
        let syncing = Rc::new(Cell::new(false));
        let controls = Controls::build(&confirmed, &syncing, cx);

        let observer_state = state.clone();
        let state_subscription = cx.subscribe(
            &observer_state,
            |panel: &mut Self, state, event: &AppEvent, cx| match event {
                AppEvent::OpenPanel(PanelKind::Preferences) => {
                    panel.open(Section::Timeline, cx);
                }
                AppEvent::OpenPanel(PanelKind::About) => {
                    panel.open(Section::About, cx);
                }
                AppEvent::PreferencesChanged { .. } => {
                    panel.confirmed = state.read(cx).preferences();
                    panel.read_only = read_only_reason(&*state.read(cx));
                    if !panel.saving && panel.queue.is_empty() {
                        panel.sync_widgets(cx);
                    }
                    cx.notify();
                }
                _ => {}
            },
        );

        let weak = cx.weak_entity();
        let owner_window = window_handle;
        let shortcut_subscription = cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle() != owner_window {
                return;
            }
            let modal_owner = event.context_stack.iter().any(|context| {
                context.contains("TextField")
                    || context.contains("ActionModal")
                    || context.contains("ConfirmDialog")
            });
            let keystroke = &event.keystroke;
            let secondary = keystroke.modifiers.platform || keystroke.modifiers.control;
            if !modal_owner
                && secondary
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.function
                && keystroke.key == ","
            {
                let _ = weak.update(app, |panel, cx| panel.open(Section::Timeline, cx));
                app.stop_propagation();
                return;
            }
            if keystroke.key == "escape" && !keystroke.modifiers.modified() {
                let handled = weak
                    .update(app, |panel, cx| panel.handle_escape(window, cx))
                    .unwrap_or(false);
                if handled {
                    app.stop_propagation();
                }
            }
        });

        let mut panel = Self {
            app: state.clone(),
            about_loader,
            about: AboutState::loading(),
            confirmed,
            section: Section::Timeline,
            visible: false,
            error: None,
            pending_restore: None,
            controls,
            syncing,
            focus,
            focus_pending: false,
            return_focus: None,
            _window_handle: window_handle,
            read_only,
            saving: false,
            generation: 0,
            queue: VecDeque::new(),
            slot: JobSlot::default(),
            about_slot: JobSlot::default(),
            _state_subscription: Some(state_subscription),
            _shortcut_subscription: Some(shortcut_subscription),
        };
        panel.sync_widgets(cx);
        panel.start_about(jobs, cx);
        panel
    }

    fn start_about(&mut self, jobs: Jobs, cx: &mut Context<Self>) {
        let loader = self.about_loader.clone();
        self.about_slot.start(
            &jobs,
            cx,
            move |_| loader(),
            |panel, result, cx| {
                panel.about.loading = false;
                panel.about.info = match result {
                    Ok(info) => info,
                    Err(JobError::Spawn(message)) => {
                        AboutInfo::failed(format!("About worker did not start: {message}"))
                    }
                    Err(JobError::Disconnected) => {
                        AboutInfo::failed("About worker stopped without a result.".into())
                    }
                    Err(JobError::Shutdown) => AboutInfo::unknown(),
                };
                cx.notify();
            },
        );
    }

    pub(crate) fn open(&mut self, section: Section, cx: &mut Context<Self>) {
        self.section = section;
        self.focus_pending = true;
        self.visible = true;
        self.confirmed = self.app.read_with(cx, |state, _| state.preferences());
        self.read_only = self.app.read_with(cx, |state, _| read_only_reason(state));
        self.sync_widgets(cx);
        cx.notify();
    }

    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        if let Some(confirm) = &self.controls.confirm {
            confirm.update(cx, |confirm, cx| confirm.hide(window, cx));
        }
        self.visible = false;
        self.focus_pending = false;
        if let Some(return_focus) = self.return_focus.take() {
            window.focus(&return_focus);
        }
        cx.notify();
    }

    fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let confirm_open = self
            .controls
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.read(cx).is_open());
        if !self.visible || confirm_open {
            return false;
        }
        self.close(window, cx);
        true
    }

    pub(crate) fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            cx.notify();
        }
    }

    fn submit(&mut self, patch: PreferencesPatch, field: FieldKey, cx: &mut Context<Self>) {
        if !self.writable(cx) || !patch_changes(&self.confirmed, &patch) {
            // Read-only and no-op changes must not create a write. Restore the
            // optimistic widget state from the confirmed snapshot.
            self.sync_field(field, cx);
            return;
        }
        self.queue.push_back(QueuedSave { patch, field });
        self.start_next(cx);
    }

    fn writable(&self, cx: &mut Context<Self>) -> bool {
        self.read_only.is_none()
            && self.app.read_with(cx, |state, _| state.session().is_some())
            && self
                .app
                .read_with(cx, |state, _| state.storage_mode() == StorageMode::Writable)
    }

    fn start_next(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        let Some(queued) = self.queue.pop_front() else {
            return;
        };
        if !self.writable(cx) {
            return;
        }
        let Some(session) = self.app.read_with(cx, |state, _| state.session()) else {
            return;
        };
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let field = queued.field;
        self.saving = true;
        self.error = None;
        let patch = queued.patch;
        self.slot.start(
            &jobs,
            cx,
            move |_| save(&session, patch),
            move |panel, result, cx| panel.on_saved(generation, field, result, cx),
        );
        cx.notify();
    }

    fn on_saved(
        &mut self,
        generation: u64,
        field: FieldKey,
        result: Result<Result<Preferences, String>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.saving = false;
        match result {
            Ok(Ok(preferences)) => {
                // Adopt the newest confirmed core values exactly once on the
                // foreground. The worker already wrote the patch; adoption only
                // refreshes AppState, display and (if graph options changed)
                // invalidates the graph.
                if self.app.read_with(cx, |state, _| state.session().is_some()) {
                    self.app
                        .update(cx, |state, cx| state.adopt_session_preferences(cx));
                    self.confirmed = self.app.read_with(cx, |state, _| state.preferences());
                } else {
                    self.confirmed = preferences;
                }
                self.error = None;
                self.apply_display(cx);
                if self.queue.is_empty() {
                    self.sync_widgets(cx);
                }
                self.start_next(cx);
            }
            Ok(Err(message)) => {
                self.error = Some(FieldError { field, message });
                self.sync_field(field, cx);
                self.start_next(cx);
            }
            Err(error) => {
                let message = match error {
                    JobError::Spawn(message) => {
                        format!("Settings worker did not start: {message}")
                    }
                    JobError::Disconnected => "Settings worker stopped without a result.".into(),
                    JobError::Shutdown => "Settings saving stopped during shutdown.".into(),
                };
                self.error = Some(FieldError { field, message });
                self.sync_field(field, cx);
                self.start_next(cx);
            }
        }
        cx.notify();
    }

    fn sync_widgets(&mut self, cx: &mut Context<Self>) {
        self.syncing.set(true);
        for (field, checkbox) in &self.controls.bools {
            let value = field.value(&self.confirmed);
            checkbox.update(cx, |checkbox, cx| checkbox.set_checked(value, cx));
        }
        for (field, select) in &self.controls.choices {
            let value = field.value(&self.confirmed);
            select.update(cx, |select, cx| select.set_selected(&value, cx));
        }
        for (field, stepper) in &self.controls.ints {
            let value = field.value(&self.confirmed);
            stepper.update(cx, |stepper, cx| stepper.set_value(value, cx));
        }
        self.syncing.set(false);
    }

    fn sync_field(&mut self, key: FieldKey, cx: &mut Context<Self>) {
        self.syncing.set(true);
        match key {
            FieldKey::Bool(field) => {
                let value = field.value(&self.confirmed);
                if let Some((_, checkbox)) = self
                    .controls
                    .bools
                    .iter()
                    .find(|(candidate, _)| *candidate == field)
                {
                    checkbox.update(cx, |checkbox, cx| checkbox.set_checked(value, cx));
                }
            }
            FieldKey::Choice(field) => {
                let value = field.value(&self.confirmed);
                if let Some((_, select)) = self
                    .controls
                    .choices
                    .iter()
                    .find(|(candidate, _)| *candidate == field)
                {
                    select.update(cx, |select, cx| select.set_selected(&value, cx));
                }
            }
            FieldKey::Int(field) => {
                let value = field.value(&self.confirmed);
                if let Some((_, stepper)) = self
                    .controls
                    .ints
                    .iter()
                    .find(|(candidate, _)| *candidate == field)
                {
                    stepper.update(cx, |stepper, cx| stepper.set_value(value, cx));
                }
            }
            FieldKey::Section(section) => self.sync_section(section, cx),
        }
        self.syncing.set(false);
        cx.notify();
    }

    fn sync_section(&mut self, section: Section, cx: &mut Context<Self>) {
        for (field, checkbox) in &self.controls.bools {
            if field.section() == section {
                let value = field.value(&self.confirmed);
                checkbox.update(cx, |checkbox, cx| checkbox.set_checked(value, cx));
            }
        }
        for (field, select) in &self.controls.choices {
            if field.section() == section {
                let value = field.value(&self.confirmed);
                select.update(cx, |select, cx| select.set_selected(&value, cx));
            }
        }
        for (field, stepper) in &self.controls.ints {
            if field.section() == section {
                let value = field.value(&self.confirmed);
                stepper.update(cx, |stepper, cx| stepper.set_value(value, cx));
            }
        }
    }

    fn on_bool(&mut self, field: BoolField, value: bool, cx: &mut Context<Self>) {
        self.submit(field.patch(value), FieldKey::Bool(field), cx);
    }

    fn on_choice(&mut self, field: ChoiceField, value: &str, cx: &mut Context<Self>) {
        let Some(patch) = field.patch(value) else {
            self.error = Some(FieldError {
                field: FieldKey::Choice(field),
                message: format!("Invalid value for {}", field.key()),
            });
            self.sync_field(FieldKey::Choice(field), cx);
            return;
        };
        self.submit(patch, FieldKey::Choice(field), cx);
    }

    fn on_int(&mut self, field: IntField, value: i64, cx: &mut Context<Self>) {
        self.submit(field.patch(value), FieldKey::Int(field), cx);
    }

    pub(crate) fn request_restore(&mut self, section: Section, cx: &mut Context<Self>) {
        if !self.writable(cx) || !section.has_defaults() {
            return;
        }
        self.pending_restore = Some(section);
        cx.notify();
    }

    fn open_pending_restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(section) = self.pending_restore.take() else {
            return;
        };
        let dialog = cx.new(|cx| {
            ConfirmDialog::new(
                "preferences-restore-dialog",
                "Restore defaults",
                format!(
                    "Restore the {} defaults? The change is saved immediately and cannot be undone here.",
                    section.label()
                ),
                "Restore",
                "Cancel",
                cx,
            )
        });
        let weak = cx.weak_entity();
        dialog.update(cx, |dialog, _| {
            dialog.set_on_confirm(move |_, _, app| {
                let _ = weak.update(app, |panel, cx| {
                    panel.submit(section_defaults(section), FieldKey::Section(section), cx);
                });
            });
        });
        dialog.update(cx, |dialog, cx| {
            dialog.open_at_with_return_focus(self.focus.clone(), window, cx)
        });
        self.controls.confirm = Some(dialog);
        cx.notify();
    }

    fn apply_display(&mut self, cx: &mut Context<Self>) {
        let preferences = self.confirmed.clone();
        let display = crate::app_state::GraphDisplay {
            show_author: preferences.rows.show_author,
            show_date: preferences.rows.show_date,
            format_date: super::model::date_formatter(preferences.timeline.date_display),
        };
        self.app
            .update(cx, |state, cx| state.set_graph_display(display, cx));
    }

    pub(crate) fn read_only_reason(&self) -> Option<&str> {
        self.read_only.as_deref()
    }

    pub(crate) fn about_info(&self) -> &AboutInfo {
        &self.about.info
    }

    pub(crate) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub(crate) fn is_open(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub(crate) fn saving(&self) -> bool {
        self.saving
    }

    /// Test entry points that exercise the same submit path as a widget
    /// listener, without nesting an entity update inside another.
    #[cfg(test)]
    pub(crate) fn set_bool_for_test(
        &mut self,
        field: BoolField,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        self.on_bool(field, value, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_choice_for_test(
        &mut self,
        field: ChoiceField,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        self.on_choice(field, value, cx);
    }

    #[cfg(test)]
    pub(crate) fn set_int_for_test(&mut self, field: IntField, value: i64, cx: &mut Context<Self>) {
        self.on_int(field, value, cx);
    }

    #[cfg(test)]
    pub(crate) fn hide_for_test(&mut self, cx: &mut Context<Self>) {
        self.visible = false;
        self.focus_pending = false;
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn restore_is_open(&self, cx: &gpui::App) -> bool {
        self.controls
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.read(cx).is_open())
    }

    fn render_open(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.open_pending_restore(window, cx);
        if self.focus_pending {
            if self.return_focus.is_none() {
                self.return_focus = window.focused(cx);
            }
            window.focus(&self.focus);
            self.focus_pending = false;
        }
        render::render_panel(self, cx)
    }
}

impl Render for PreferencesPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.visible {
            return div().into_any_element();
        }
        self.render_open(window, cx).into()
    }
}

fn read_only_reason(state: &AppState) -> Option<String> {
    if state.session().is_none() {
        return Some(
            "Preferences are read-only because this window has no application session.".into(),
        );
    }
    if state.storage_mode() == StorageMode::ReadOnly {
        return Some(
            state.storage_error().map(str::to_string).unwrap_or_else(|| {
                "Another TreeRing instance owns the application data directory; preferences cannot be saved.".into()
            }),
        );
    }
    None
}

fn save(session: &Arc<CoreSession>, patch: PreferencesPatch) -> Result<Preferences, String> {
    session
        .update_preferences(patch)
        .map(|(preferences, _warning)| preferences)
        .map_err(|error| error.message().to_string())
}

fn patch_changes(confirmed: &Preferences, patch: &PreferencesPatch) -> bool {
    let mut candidate = confirmed.clone();
    candidate.apply_patch(patch);
    candidate != *confirmed
}

impl Controls {
    fn build(
        confirmed: &Preferences,
        syncing: &Rc<Cell<bool>>,
        cx: &mut Context<PreferencesPanel>,
    ) -> Self {
        let mut bools = Vec::with_capacity(BoolField::ALL.len());
        for field in BoolField::ALL {
            bools.push((field, checkbox(field, confirmed, syncing, cx)));
        }
        let mut choices = Vec::with_capacity(ChoiceField::ALL.len());
        for field in ChoiceField::ALL {
            choices.push((field, select(field, confirmed, syncing, cx)));
        }
        let mut ints = Vec::with_capacity(IntField::ALL.len());
        for field in IntField::ALL {
            ints.push((field, stepper(field, confirmed, syncing, cx)));
        }
        let nav = Section::ALL
            .iter()
            .map(|section| (*section, cx.focus_handle()))
            .collect();
        let restore = Section::ALL
            .iter()
            .map(|section| (*section, cx.focus_handle()))
            .collect();
        Self {
            bools,
            choices,
            ints,
            nav,
            restore,
            close: cx.focus_handle(),
            confirm: None,
        }
    }
}

fn checkbox(
    field: BoolField,
    confirmed: &Preferences,
    syncing: &Rc<Cell<bool>>,
    cx: &mut Context<PreferencesPanel>,
) -> Entity<Checkbox> {
    let initial = field.value(confirmed);
    let selector = format!("preferences-{}", field.key());
    let entity = cx.new(|cx| {
        let mut checkbox = Checkbox::new(selector.clone(), field.label(), cx);
        checkbox.set_checked(initial, cx);
        checkbox
    });
    let weak = cx.weak_entity();
    let guard = syncing.clone();
    entity.update(cx, |checkbox, _| {
        checkbox.set_on_change(move |checked, app| {
            if guard.get() {
                return;
            }
            let _ = weak.update(app, |panel, cx| panel.on_bool(field, checked, cx));
        });
    });
    entity
}

fn select(
    field: ChoiceField,
    confirmed: &Preferences,
    syncing: &Rc<Cell<bool>>,
    cx: &mut Context<PreferencesPanel>,
) -> Entity<Select> {
    let options = field
        .options()
        .into_iter()
        .map(|(value, label)| SelectOption::new(value, label))
        .collect();
    let initial = field.value(confirmed);
    let selector = format!("preferences-{}", field.key());
    let entity = cx.new(|cx| {
        let mut select = Select::new(selector.clone(), field.label(), options, cx);
        select.set_selected(&initial, cx);
        select
    });
    let weak = cx.weak_entity();
    let guard = syncing.clone();
    entity.update(cx, |select, _| {
        select.set_on_change(move |value, app| {
            if guard.get() {
                return;
            }
            let _ = weak.update(app, |panel, cx| panel.on_choice(field, value, cx));
        });
    });
    entity
}

fn stepper(
    field: IntField,
    confirmed: &Preferences,
    syncing: &Rc<Cell<bool>>,
    cx: &mut Context<PreferencesPanel>,
) -> Entity<Stepper> {
    let initial = field.value(confirmed);
    let (min, max) = field.range();
    let selector = format!("preferences-{}", field.key());
    let input_selector = match field {
        IntField::PagingInitial => "preferences-paging-initial-value",
        IntField::PagingMore => "preferences-paging-more-value",
        IntField::DiscoveryDepth => "preferences-discovery-depth-value",
    };
    let entity = cx.new(|cx| Stepper::new(selector.clone(), input_selector, initial, min, max, cx));
    let weak = cx.weak_entity();
    let guard = syncing.clone();
    entity.update(cx, |stepper, _| {
        stepper.set_on_change(move |value, app| {
            if guard.get() {
                return;
            }
            let _ = weak.update(app, |panel, cx| panel.on_int(field, value, cx));
        });
    });
    entity
}

#[cfg(test)]
impl PreferencesPanel {
    pub(crate) fn bool_value(&self, field: BoolField, cx: &gpui::App) -> bool {
        self.controls
            .bools
            .iter()
            .find(|(candidate, _)| *candidate == field)
            .map(|(_, checkbox)| checkbox.read(cx).checked())
            .unwrap_or(false)
    }

    pub(crate) fn choice_value(&self, field: ChoiceField, cx: &gpui::App) -> Option<String> {
        self.controls
            .choices
            .iter()
            .find(|(candidate, _)| *candidate == field)
            .and_then(|(_, select)| select.read(cx).selected().map(str::to_string))
    }

    pub(crate) fn int_value(&self, field: IntField, cx: &gpui::App) -> i64 {
        self.controls
            .ints
            .iter()
            .find(|(candidate, _)| *candidate == field)
            .map(|(_, stepper)| stepper.read(cx).value())
            .unwrap_or_default()
    }
}

pub(super) const PANEL_BG: u32 = 0x1f2329;
pub(super) const PANEL_BORDER: u32 = 0x3b414a;
pub(super) const TEXT: u32 = 0xe5e7eb;
pub(super) const DIM: u32 = 0x9ca3af;
pub(super) const ERROR: u32 = 0xfca5a5;
