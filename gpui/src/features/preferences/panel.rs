//! Preferences panel state: one serialized settings-write worker and the
//! confirmed core snapshot every control is reconciled against.
//!
//! The panel owns only its widgets and queue. It writes one sparse patch at a
//! time through [`CoreSession::update_preferences`]; on the foreground it adopts
//! the newest confirmed values once through [`AppState::adopt_session_preferences`].
//! A failed write never publishes a captured snapshot back into the shared
//! session: the writer re-reads the store on its own thread and the foreground
//! only reads the confirmed cache. The affected control is reconciled from that
//! authoritative state, the failure disposition stays visible for unrelated
//! saves, and the patch is never retried silently.

use std::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, AnyWindowHandle, Context, Entity, FocusHandle, IntoElement, KeyDownEvent, Render,
    Subscription, Window, div, prelude::*,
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

/// What the writer can prove about a failed attempt. A pre-commit failure
/// leaves the confirmed value untouched; a post-rename directory-sync failure
/// has already replaced the file and only power-loss durability is unconfirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureDisposition {
    NotSaved,
    ReplacedDurabilityUnconfirmed,
}

/// One side of the writer seam. Tests inject this seam to emulate committed,
/// pre-commit and session-less failures without touching the native store.
#[derive(Clone)]
pub(crate) enum WriteOutcome {
    Saved(Preferences),
    /// The write was reported as failed. `authoritative` is the value the
    /// writer verified by reading the store back on its own thread: the
    /// committed replacement for a post-rename durability failure, or the
    /// unchanged value for a pre-commit failure. The foreground must never
    /// publish this captured snapshot back into the shared session.
    Failed {
        message: String,
        disposition: FailureDisposition,
        authoritative: Preferences,
    },
}

/// A sparse settings write; the serialized queue calls it exactly once per
/// accepted intent.
pub(crate) type SaveFn = Arc<dyn Fn(PreferencesPatch) -> WriteOutcome + Send + Sync>;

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
    pub(crate) disposition: FailureDisposition,
}

/// Widget reconciliation deferred out of control callbacks. `Select` notifies
/// from inside its own click/key handler, so resetting it synchronously would
/// re-enter the widget; every reconcile therefore runs once per frame.
#[derive(Default)]
enum Reconcile {
    #[default]
    None,
    All,
    Fields(Vec<FieldKey>),
}

pub(crate) struct PreferencesPanel {
    app: Entity<AppState>,
    about_loader: AboutLoader,
    writer: SaveFn,
    pub(crate) about: AboutState,
    pub(crate) confirmed: Preferences,
    pub(crate) section: Section,
    pub(crate) visible: bool,
    pub(crate) errors: Vec<FieldError>,
    pending_reconcile: Reconcile,
    pending_restore: Option<Section>,
    pub(crate) controls: Controls,
    syncing: Rc<Cell<bool>>,
    focus: FocusHandle,
    focus_pending: bool,
    /// True while a keyboard-owning layer above this panel (the actions modal
    /// or this panel's own restore confirmation) holds focus. When that layer
    /// dismisses without closing this panel, the panel takes the keyboard back
    /// so graph shortcuts cannot run behind a visible modal.
    occluded_by_modal: bool,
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
        Self::new_with_seams(state, about_loader, None, window, cx)
    }

    /// Fully injectable seam: tests may replace the writer and prove committed,
    /// pre-commit and session-less failures against the real core session.
    pub(crate) fn new_with_seams(
        state: Entity<AppState>,
        about_loader: AboutLoader,
        writer: Option<SaveFn>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let confirmed = state.read_with(cx, |state, _| state.preferences());
        let read_only = state.read_with(cx, |state, _| read_only_reason(state));
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let writer =
            writer.unwrap_or_else(|| session_writer(state.read_with(cx, |s, _| s.session())));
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
                    // Only the idle panel reconciles widgets; the writer slot
                    // owns reconciliation while saves are in flight.
                    if !panel.saving && panel.queue.is_empty() {
                        panel.mark_all();
                    }
                    cx.notify();
                }
                _ => {}
            },
        );

        let weak = cx.weak_entity();
        let owner_window = window_handle;
        // Panel-level key interception stays local to this feature. A focused
        // Find-style text field must not swallow Cmd+,; only a keyboard-owning
        // modal does.
        let shortcut_subscription = cx.intercept_keystrokes(move |event, window, app| {
            if window.window_handle() != owner_window {
                return;
            }
            let modal_owner = event.context_stack.iter().any(|context| {
                context.contains("ActionModal") || context.contains("ConfirmDialog")
            });
            let keystroke = &event.keystroke;
            let secondary = keystroke.modifiers.platform || keystroke.modifiers.control;
            if !modal_owner
                && secondary
                && !keystroke.modifiers.alt
                && !keystroke.modifiers.function
                && keystroke.key == ","
            {
                let _ = weak.update(app, |panel, cx| panel.open_from_shortcut(cx));
                app.stop_propagation();
                return;
            }
            // An actions modal or confirm dialog painted above this panel owns
            // the keyboard; Escape belongs to it, not to a preferences panel
            // still visible underneath.
            if !modal_owner
                && keystroke.key == "escape"
                && !keystroke.modifiers.modified()
            {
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
            writer,
            about: AboutState::loading(),
            confirmed,
            section: Section::Timeline,
            visible: false,
            errors: Vec::new(),
            pending_reconcile: Reconcile::None,
            pending_restore: None,
            controls,
            syncing,
            focus,
            focus_pending: false,
            occluded_by_modal: false,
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

    /// The global Cmd+, shortcut. An already-open panel keeps its section and
    /// only takes focus back, so the shortcut never yanks the user away from
    /// the section they are editing.
    pub(crate) fn open_from_shortcut(&mut self, cx: &mut Context<Self>) {
        if self.visible {
            self.focus_pending = true;
            cx.notify();
        } else {
            self.open(Section::Timeline, cx);
        }
    }

    pub(crate) fn open(&mut self, section: Section, cx: &mut Context<Self>) {
        self.close_dropdowns(None, cx);
        self.section = section;
        self.focus_pending = true;
        self.occluded_by_modal = false;
        self.visible = true;
        self.confirmed = self.app.read_with(cx, |state, _| state.preferences());
        self.read_only = self.app.read_with(cx, |state, _| read_only_reason(state));
        self.pending_reconcile = Reconcile::None;
        self.sync_widgets(cx);
        cx.notify();
    }

    pub(crate) fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        self.close_dropdowns(None, cx);
        if let Some(confirm) = &self.controls.confirm {
            confirm.update(cx, |confirm, cx| confirm.hide(window, cx));
        }
        self.visible = false;
        self.focus_pending = false;
        self.occluded_by_modal = false;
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
        // Yield only to the dropdown that is focused right now and belongs to
        // the visible section. A stale open flag on a hidden row must never
        // swallow Escape; switching sections closes those dropdowns.
        let dropdown_owns_escape = self.controls.choices.iter().any(|(field, select)| {
            field.section() == self.section
                && select.read(cx).is_open()
                && select.read(cx).focus_handle().is_focused(window)
        });
        if dropdown_owns_escape {
            return false;
        }
        self.close(window, cx);
        true
    }

    /// Close dropdowns whose rows are not part of `except`. When `except` is
    /// `None`, every dropdown closes. Their open flag and focus stop are
    /// obsolete once the row disappears, so they must not keep owning Escape.
    fn close_dropdowns(&self, except: Option<Section>, cx: &mut Context<Self>) {
        for (field, select) in &self.controls.choices {
            if Some(field.section()) != except {
                select.update(cx, |select, cx| select.close(cx));
            }
        }
    }

    pub(crate) fn select_section(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.section == section {
            return;
        }
        self.close_dropdowns(Some(section), cx);
        self.section = section;
        // The row that owned the dropdown focus is gone. Move focus to the
        // section's own nav entry so the panel, not a hidden widget, owns the
        // next Escape.
        if let Some((_, focus)) = self
            .controls
            .nav
            .iter()
            .find(|(candidate, _)| *candidate == section)
        {
            window.focus(focus);
        }
        cx.notify();
    }

    /// Tab handling for the panel's own controls. Widget-owned Tab behavior is
    /// left to the shared widgets; this cycles with wrap so focus never escapes
    /// the overlay.
    fn trap_tab(&mut self, shift: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let order = self.focus_order(cx);
        if order.is_empty() {
            return false;
        }
        let index = window
            .focused(cx)
            .and_then(|focused| order.iter().position(|handle| handle == &focused));
        let next = match (index, shift) {
            (Some(index), false) => (index + 1) % order.len(),
            (Some(0), true) => order.len() - 1,
            (Some(index), true) => index - 1,
            (None, false) => 0,
            (None, true) => order.len() - 1,
        };
        window.focus(&order[next]);
        true
    }

    /// Panel key handler. Tab is trapped here so a headless or platform
    /// default traversal cannot move focus outside the modal.
    pub(super) fn key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if event.keystroke.key == "tab" {
            return self.trap_tab(event.keystroke.modifiers.shift, window, cx);
        }
        false
    }

    fn focus_order(&self, cx: &gpui::App) -> Vec<FocusHandle> {
        let mut order: Vec<FocusHandle> =
            self.controls.nav.iter().map(|(_, f)| f.clone()).collect();
        order.push(self.controls.close.clone());
        if self.read_only.is_none() {
            for (field, checkbox) in &self.controls.bools {
                if field.section() == self.section {
                    order.push(checkbox.read(cx).focus_handle());
                }
            }
            for (field, select) in &self.controls.choices {
                if field.section() == self.section {
                    order.push(select.read(cx).focus_handle());
                }
            }
            for (field, stepper) in &self.controls.ints {
                if field.section() == self.section {
                    let stepper = stepper.read(cx);
                    order.push(stepper.focus_handle());
                    order.push(stepper.input_focus_handle(cx));
                }
            }
            if self.section.has_defaults() {
                if let Some((_, focus)) = self
                    .controls
                    .restore
                    .iter()
                    .find(|(candidate, _)| *candidate == self.section)
                {
                    order.push(focus.clone());
                }
            }
        }
        order
    }

    fn submit(&mut self, patch: PreferencesPatch, field: FieldKey, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            self.mark(field);
            cx.notify();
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

    /// Evaluate every queued intent against the value that is settled when the
    /// write actually runs: a no-op intent is dropped rather than resurrecting
    /// a stale pre-save value, so a rapid reversal keeps its last intent.
    fn start_next(&mut self, cx: &mut Context<Self>) {
        if self.saving {
            return;
        }
        loop {
            let Some(queued) = self.queue.pop_front() else {
                return;
            };
            if !self.writable(cx) {
                self.mark_all();
                cx.notify();
                return;
            }
            if !patch_changes(&self.confirmed, &queued.patch) {
                self.mark(queued.field);
                if self.queue.is_empty() {
                    self.mark_all();
                }
                cx.notify();
                continue;
            }
            let jobs = self.app.read_with(cx, |state, _| state.jobs());
            self.generation = self.generation.wrapping_add(1);
            let generation = self.generation;
            let field = queued.field;
            self.saving = true;
            let writer = self.writer.clone();
            self.slot.start(
                &jobs,
                cx,
                move |_| writer(queued.patch),
                move |panel, result, cx| panel.on_saved(generation, field, result, cx),
            );
            cx.notify();
            return;
        }
    }

    fn on_saved(
        &mut self,
        generation: u64,
        field: FieldKey,
        result: Result<WriteOutcome, JobError>,
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        self.saving = false;
        match result {
            Ok(WriteOutcome::Saved(preferences)) => {
                // Adopt the verified authoritative committed state exactly once.
                if !self.adopt_authoritative(cx) {
                    self.confirmed = preferences;
                }
                self.clear_error(field);
                self.apply_display(cx);
                if self.queue.is_empty() {
                    self.mark_all();
                }
            }
            Ok(WriteOutcome::Failed {
                message,
                disposition,
                authoritative,
            }) => {
                // The writer never publishes its captured snapshot back into
                // the shared session: on main the session reloads its own
                // authoritative cache under the writer lock before returning.
                // The foreground only reads that cache (no disk I/O), so a
                // newer writer's state cannot be overwritten here.
                if !self.adopt_authoritative(cx) {
                    self.confirmed = authoritative;
                }
                self.set_error(field, message, disposition);
                self.apply_display(cx);
                if self.queue.is_empty() {
                    self.mark(field);
                }
            }
            Err(error) => {
                let message = match error {
                    JobError::Spawn(message) => format!("Settings worker did not start: {message}"),
                    JobError::Disconnected => "Settings worker stopped without a result.".into(),
                    JobError::Shutdown => "Settings saving stopped during shutdown.".into(),
                };
                // A slot failure is not a store verdict: the confirmed cache is
                // still the last known state and nothing was replaced.
                self.adopt_authoritative(cx);
                self.set_error(field, message, FailureDisposition::NotSaved);
                self.apply_display(cx);
                if self.queue.is_empty() {
                    self.mark(field);
                }
            }
        }
        // A queued intent sees the same settled snapshot either way.
        self.start_next(cx);
        cx.notify();
    }

    fn adopt_authoritative(&mut self, cx: &mut Context<Self>) -> bool {
        if self.app.read_with(cx, |state, _| state.session().is_some()) {
            self.app
                .update(cx, |state, cx| state.adopt_session_preferences(cx));
            self.confirmed = self.app.read_with(cx, |state, _| state.preferences());
            true
        } else {
            false
        }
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
        cx.notify();
    }

    fn mark(&mut self, field: FieldKey) {
        self.pending_reconcile =
            match std::mem::replace(&mut self.pending_reconcile, Reconcile::None) {
                Reconcile::All => Reconcile::All,
                Reconcile::None => Reconcile::Fields(vec![field]),
                Reconcile::Fields(mut keys) => {
                    if !keys.contains(&field) {
                        keys.push(field);
                    }
                    Reconcile::Fields(keys)
                }
            };
    }

    fn mark_all(&mut self) {
        self.pending_reconcile = Reconcile::All;
    }

    fn flush_reconcile(&mut self, cx: &mut Context<Self>) {
        match std::mem::replace(&mut self.pending_reconcile, Reconcile::None) {
            Reconcile::None => {}
            Reconcile::All => self.sync_widgets(cx),
            Reconcile::Fields(keys) => {
                self.syncing.set(true);
                for key in keys {
                    self.sync_field(key, cx);
                }
                self.syncing.set(false);
                cx.notify();
            }
        }
    }

    fn sync_field(&mut self, key: FieldKey, cx: &mut Context<Self>) {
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

    fn set_error(&mut self, field: FieldKey, message: String, disposition: FailureDisposition) {
        if let Some(existing) = self.errors.iter_mut().find(|error| error.field == field) {
            existing.message = message;
            existing.disposition = disposition;
        } else {
            self.errors.push(FieldError {
                field,
                message,
                disposition,
            });
        }
    }

    fn clear_error(&mut self, field: FieldKey) {
        // A successful section restore is related to every field it just
        // wrote; an unrelated save must keep its error visible.
        self.errors.retain(|error| {
            error.field != field
                && !(matches!(field, FieldKey::Section(section) if error.field.section() == section))
        });
    }

    fn on_bool(&mut self, field: BoolField, value: bool, cx: &mut Context<Self>) {
        self.submit(field.patch(value), FieldKey::Bool(field), cx);
    }

    fn on_choice(&mut self, field: ChoiceField, value: &str, cx: &mut Context<Self>) {
        let Some(patch) = field.patch(value) else {
            self.set_error(
                FieldKey::Choice(field),
                format!("Invalid value for {}", field.key()),
                FailureDisposition::NotSaved,
            );
            self.mark(FieldKey::Choice(field));
            cx.notify();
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

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn is_open(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn saving(&self) -> bool {
        self.saving
    }

    fn remember_return_focus(&mut self, window: &Window, cx: &gpui::App) {
        // Capture only a focus target outside this panel. A modal closing onto
        // the panel must not make the panel its own return target.
        if self.return_focus.is_none() && !self.focus.contains_focused(window, cx) {
            self.return_focus = window.focused(cx);
        }
    }

    fn render_open(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.flush_reconcile(cx);
        self.open_pending_restore(window, cx);
        // This panel registers below the actions modal and its own restore
        // confirmation. A higher keyboard-owning layer keeps the keyboard; when
        // it dismisses while this panel stays visible, focus returns to the
        // graph underneath and graph shortcuts would run behind an open modal.
        // Reclaim the keyboard exactly on that transition.
        let modal_owner = window.context_stack().iter().any(|context| {
            context.contains("ActionModal") || context.contains("ConfirmDialog")
        });
        if self.focus_pending {
            // A programmatic open-panel request can arrive while a
            // keyboard-owning modal is already focused; that modal keeps the
            // keyboard and this lower layer must not steal it.
            if modal_owner {
                self.occluded_by_modal = true;
            } else {
                self.remember_return_focus(window, cx);
                window.focus(&self.focus);
            }
            self.focus_pending = false;
        } else if self.visible {
            if modal_owner {
                self.occluded_by_modal = true;
            } else if self.occluded_by_modal {
                self.occluded_by_modal = false;
                self.remember_return_focus(window, cx);
                window.focus(&self.focus);
            }
        }
        render::render_panel(self, cx)
    }

    // These test-only helpers are called from the separate integration target
    // that includes this module, so the unit-test build alone sees them as
    // unused.
    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn set_bool_for_test(
        &mut self,
        field: BoolField,
        value: bool,
        cx: &mut Context<Self>,
    ) {
        self.on_bool(field, value, cx);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn set_choice_for_test(
        &mut self,
        field: ChoiceField,
        value: &str,
        cx: &mut Context<Self>,
    ) {
        self.on_choice(field, value, cx);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn set_int_for_test(&mut self, field: IntField, value: i64, cx: &mut Context<Self>) {
        self.on_int(field, value, cx);
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn hide_for_test(&mut self, cx: &mut Context<Self>) {
        self.visible = false;
        self.focus_pending = false;
        self.occluded_by_modal = false;
        cx.notify();
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn restore_is_open(&self, cx: &gpui::App) -> bool {
        self.controls
            .confirm
            .as_ref()
            .is_some_and(|confirm| confirm.read(cx).is_open())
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

fn session_writer(session: Option<Arc<CoreSession>>) -> SaveFn {
    Arc::new(move |patch| {
        let Some(session) = session.as_ref() else {
            return WriteOutcome::Failed {
                message:
                    "Preferences are read-only because this window has no application session."
                        .into(),
                disposition: FailureDisposition::NotSaved,
                authoritative: Preferences::default(),
            };
        };
        match session.update_preferences(patch.clone()) {
            Ok((preferences, _warning)) => WriteOutcome::Saved(preferences),
            Err(error) => {
                // Main's session reloads the authoritative cache under its
                // writer lock before returning this error, so this is the
                // newest confirmed snapshot; no foreground caller reads disk.
                let authoritative = session.preferences();
                // Interim disposition, derived only from the authoritative
                // snapshot: if applying this patch there is already a no-op,
                // the replacement (or an identical concurrent value) landed
                // and only power-loss durability is unconfirmed. Otherwise the
                // attempt changed nothing. A typed writer verdict is still the
                // correct home for this distinction.
                let mut candidate = authoritative.clone();
                candidate.apply_patch(&patch);
                let disposition = if candidate == authoritative {
                    FailureDisposition::ReplacedDurabilityUnconfirmed
                } else {
                    FailureDisposition::NotSaved
                };
                WriteOutcome::Failed {
                    message: error.message().to_string(),
                    disposition,
                    authoritative,
                }
            }
        }
    })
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
#[allow(dead_code)]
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
