//! Prompt overlay state machine and rendering.
//!
//! The controller owns the single visible credential prompt. All core work
//! (`get_prompt` and `answer_prompt`) runs on a [`JobSlot`] worker; every
//! result is rechecked against the session/repository identity that requested
//! it before it can change the UI. One prompt is shown at a time and the next
//! one is only fetched after the previous answer has settled.

use std::sync::Arc;

use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, IntoElement, KeyDownEvent,
    MouseButton, Render, SharedString, Subscription, Window, div, prelude::*, px, rgb, rgba,
};
use treering_core::types::{
    AnswerPromptRequest, AppError, GetPromptRequest, PromptState, PromptViewWire,
};

use crate::app_state::{AppEvent, AppState, StatusTone};
use crate::jobs::{JobError, JobSlot, Jobs};
use crate::session::CoreSession;
use crate::widgets::{Button, ButtonKind, SecretInput, TextInput};

/// Longest Git-provided prompt text shown in the dialog. Anything longer is
/// truncated with an ellipsis; core already rejects input above 4096 bytes.
pub(crate) const MAX_PROMPT_CHARS: usize = 512;

const ANSWER_LIMIT: usize = 4096;
const DIALOG_WIDTH: f32 = 460.0;
const PANEL_BG: u32 = 0x1f2329;
const PANEL_BORDER: u32 = 0x3b414a;
const MUTED: u32 = 0x9aa1aa;

pub(crate) struct PromptController {
    state: Entity<AppState>,
    jobs: Jobs,
    /// Fetching the pending prompt. A newer notice replaces an obsolete fetch.
    fetch_slot: JobSlot,
    /// Delivering the answer. Kept separate from the fetch so a late fetch can
    /// never displace an answer in flight.
    answer_slot: JobSlot,
    dialog: Option<PromptDialog>,
    /// At least one `PromptPending` notice has not yet produced a dialog.
    pending_notice: bool,
    requesting: bool,
    answering: bool,
    next_request: u64,
    focus_handle: FocusHandle,
    ok_focus: FocusHandle,
    cancel_focus: FocusHandle,
    /// Focus target to restore when the current dialog closes.
    return_focus: Option<FocusHandle>,
    focus_input_pending: bool,
    restore_focus_pending: bool,
    inline_error: Option<String>,
    #[cfg(debug_assertions)]
    last_secret_zeroed: Option<bool>,
    _event_subscription: Subscription,
    _state_observer: Subscription,
}

struct PromptDialog {
    prompt_id: String,
    action_request_id: String,
    text: String,
    secret: bool,
    field: PromptField,
    stamp: SessionStamp,
}

enum PromptField {
    Plain(Entity<TextInput>),
    Secret(Entity<SecretInput>),
}

impl PromptField {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self {
            Self::Plain(input) => input.read(cx).focus_handle(),
            Self::Secret(input) => input.read(cx).focus_handle(cx),
        }
    }

    fn render(&self) -> AnyElement {
        match self {
            Self::Plain(input) => div().child(input.clone()).into_any_element(),
            Self::Secret(input) => div().child(input.clone()).into_any_element(),
        }
    }

    fn take_answer(&self, cx: &mut Context<PromptController>) -> String {
        match self {
            Self::Plain(input) => {
                let answer = input.read(cx).value();
                input.update(cx, |input, cx| input.set_value("", cx));
                answer
            }
            Self::Secret(input) => input.update(cx, |input, cx| input.take(cx)),
        }
    }

    fn restore_answer(&self, answer: &str, cx: &mut Context<PromptController>) {
        match self {
            Self::Plain(input) => input.update(cx, |input, cx| input.set_value(answer, cx)),
            Self::Secret(input) => input.update(cx, |input, cx| input.set_value(answer, cx)),
        }
    }

    #[cfg(debug_assertions)]
    fn secret_buffer_zeroed(&self, cx: &App) -> Option<bool> {
        match self {
            Self::Secret(input) => Some(input.read(cx).buffer_is_zeroed(cx)),
            Self::Plain(_) => None,
        }
    }

    #[cfg(debug_assertions)]
    fn debug_string(&self, cx: &App) -> Option<String> {
        match self {
            Self::Plain(_) => None,
            Self::Secret(input) => Some(format!("{:?}", input.read(cx))),
        }
    }
}

/// The exact live identity a prompt belongs to. A delayed result from another
/// session or repository epoch is discarded before touching the UI.
#[derive(Clone)]
struct SessionStamp {
    session: Arc<CoreSession>,
    session_ptr: usize,
    repo_epoch: u64,
}

impl SessionStamp {
    fn capture(state: &AppState) -> Option<Self> {
        let session = state.session()?;
        Some(Self {
            session_ptr: Arc::as_ptr(&session) as usize,
            session,
            repo_epoch: state.repo_epoch(),
        })
    }

    fn is_live(&self, state: &AppState) -> bool {
        state
            .session()
            .is_some_and(|session| Arc::as_ptr(&session) as usize == self.session_ptr)
            && state.repo_epoch() == self.repo_epoch
    }
}

impl PromptController {
    pub(crate) fn new(state: Entity<AppState>, cx: &mut Context<Self>) -> Self {
        let jobs = state.read(cx).jobs();
        let event_subscription = cx.subscribe(&state, |this, _state, event: &AppEvent, cx| {
            if let AppEvent::PromptPending { .. } = event {
                this.pending_notice = true;
                this.maybe_request(cx);
            }
        });
        let state_observer = cx.observe(&state, |this, state, cx| {
            let stale = this
                .dialog
                .as_ref()
                .is_some_and(|dialog| !dialog.stamp.is_live(&state.read(cx)));
            if stale {
                let dialog = this.dialog.take().expect("dialog checked");
                this.defer_status(
                    "The repository changed; the credential prompt was cancelled.",
                    StatusTone::Info,
                    cx,
                );
                this.cancel_prompt(dialog.stamp, dialog.prompt_id, cx);
                this.restore_focus_pending = true;
                cx.notify();
            }
        });
        Self {
            state,
            jobs,
            fetch_slot: JobSlot::default(),
            answer_slot: JobSlot::default(),
            dialog: None,
            pending_notice: false,
            requesting: false,
            answering: false,
            next_request: 0,
            focus_handle: cx.focus_handle(),
            ok_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            return_focus: None,
            focus_input_pending: false,
            restore_focus_pending: false,
            inline_error: None,
            #[cfg(debug_assertions)]
            last_secret_zeroed: None,
            _event_subscription: event_subscription,
            _state_observer: state_observer,
        }
    }

    fn next_request(&mut self, prefix: &str) -> String {
        self.next_request = self.next_request.wrapping_add(1);
        format!("{prefix}-{}", self.next_request)
    }

    /// Fetch a pending prompt only when no dialog is visible and no core call
    /// is in flight. The next prompt is fetched only after the previous answer
    /// settled, so two prompts can never overlap.
    fn maybe_request(&mut self, cx: &mut Context<Self>) {
        if !self.pending_notice || self.dialog.is_some() || self.requesting || self.answering {
            return;
        }
        let Some(stamp) = self
            .state
            .read_with(cx, |state, _| SessionStamp::capture(state))
        else {
            self.pending_notice = false;
            self.post_status(
                "Credential prompts are unavailable because no application session is open.",
                StatusTone::Info,
                cx,
            );
            return;
        };
        self.pending_notice = false;
        self.requesting = true;
        let request_id = self.next_request("prompt-get");
        let worker_session = stamp.session.clone();
        let delivery_stamp = stamp.clone();
        self.fetch_slot.start(
            &self.jobs,
            cx,
            move |_| {
                worker_session
                    .service()
                    .get_prompt(GetPromptRequest { request_id })
            },
            move |this, result, cx| this.on_prompt_result(delivery_stamp, result, cx),
        );
    }

    fn on_prompt_result(
        &mut self,
        stamp: SessionStamp,
        result: Result<Result<PromptState, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.requesting = false;
        let live = self.state.read_with(cx, |state, _| stamp.is_live(state));
        if !live {
            // A prompt fetched for a replaced session/repository must never be
            // shown, and if the broker still holds it, Git gets a cancel.
            if let Ok(Ok(PromptState {
                prompt: Some(prompt),
            })) = result
            {
                self.cancel_prompt(stamp, prompt.prompt_id, cx);
            }
            self.maybe_request(cx);
            return;
        }
        match result {
            Ok(Ok(PromptState { prompt })) => {
                if let Some(prompt) = prompt {
                    if self.dialog.is_none() {
                        self.open_dialog(prompt, stamp, cx);
                    }
                }
            }
            Ok(Err(error)) => {
                self.post_status(
                    format!(
                        "Unable to read the Git credential prompt: {}",
                        error.message
                    ),
                    StatusTone::Error,
                    cx,
                );
            }
            Err(error) => {
                self.post_status(
                    format!("Unable to read the Git credential prompt: {error:?}"),
                    StatusTone::Error,
                    cx,
                );
            }
        }
        self.maybe_request(cx);
        cx.notify();
    }
    fn open_dialog(&mut self, prompt: PromptViewWire, stamp: SessionStamp, cx: &mut Context<Self>) {
        let PromptViewWire {
            prompt_id,
            action_request_id,
            text,
            secret,
        } = prompt;
        let field = if secret {
            PromptField::Secret(
                cx.new(|cx| SecretInput::new("Answer", "treering-prompt-secret-input", cx)),
            )
        } else {
            PromptField::Plain(cx.new(|cx| {
                TextInput::with_selector("", "Answer", "treering-prompt-plain-input", cx)
            }))
        };
        self.dialog = Some(PromptDialog {
            prompt_id,
            action_request_id,
            text: prompt_display_text(&text),
            secret,
            field,
            stamp,
        });
        self.inline_error = None;
        self.focus_input_pending = true;
        cx.notify();
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        if !dialog.stamp.is_live(&self.state.read(cx)) {
            self.post_status(
                "The repository changed; the credential prompt was cancelled.",
                StatusTone::Info,
                cx,
            );
            self.cancel_prompt(dialog.stamp, dialog.prompt_id, cx);
            self.restore_focus(window);
            cx.notify();
            return;
        }
        let mut answer = ZeroizingAnswer::new(dialog.field.take_answer(cx));
        let error = validate_answer(answer.as_str());
        if let Some(error) = error {
            dialog.field.restore_answer(answer.as_str(), cx);
            self.inline_error = Some(error.to_string());
            self.dialog = Some(dialog);
            self.focus_input_pending = true;
            cx.notify();
            return;
        }
        #[cfg(debug_assertions)]
        {
            self.last_secret_zeroed = dialog.field.secret_buffer_zeroed(cx);
        }
        self.answering = true;
        self.inline_error = None;
        self.restore_focus(window);
        let request_id = self.next_request("prompt-answer");
        let stamp = dialog.stamp.clone();
        let delivery_stamp = stamp.clone();
        let prompt_id = dialog.prompt_id;
        self.answer_slot.start(
            &self.jobs,
            cx,
            move |_| {
                let request = AnswerPromptRequest {
                    request_id,
                    prompt_id,
                    answer: Some(answer.take()),
                };
                stamp.session.service().answer_prompt(request)
            },
            move |this, result, cx| this.on_answer_result(delivery_stamp, result, cx),
        );
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dialog) = self.dialog.take() else {
            return;
        };
        self.inline_error = None;
        self.restore_focus(window);
        self.cancel_prompt(dialog.stamp, dialog.prompt_id, cx);
        self.post_status(
            "Credential prompt cancelled; the operation that needed it will fail.",
            StatusTone::Info,
            cx,
        );
    }

    /// Answer a prompt without a user value (Cancel, repository change, or a
    /// stale fetched prompt). The answer is delivered on the answer worker, so
    /// no core call runs on the UI thread.
    fn cancel_prompt(&mut self, stamp: SessionStamp, prompt_id: String, cx: &mut Context<Self>) {
        self.answering = true;
        let request_id = self.next_request("prompt-cancel");
        let delivery_stamp = stamp.clone();
        self.answer_slot.start(
            &self.jobs,
            cx,
            move |_| {
                let request = AnswerPromptRequest {
                    request_id,
                    prompt_id,
                    answer: None,
                };
                stamp.session.service().answer_prompt(request)
            },
            move |this, result, cx| this.on_answer_result(delivery_stamp, result, cx),
        );
        cx.notify();
    }

    fn on_answer_result(
        &mut self,
        stamp: SessionStamp,
        result: Result<Result<treering_core::types::AnswerPromptResult, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.answering = false;
        let live = self.state.read_with(cx, |state, _| stamp.is_live(state));
        match result {
            Ok(Ok(result)) if !result.accepted => {
                self.post_status(
                    "The credential prompt expired before it was answered. Start the Git operation again.",
                    StatusTone::Error,
                    cx,
                );
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) if live => {
                self.post_status(
                    format!(
                        "Unable to send the Git credential answer: {}",
                        error.message
                    ),
                    StatusTone::Error,
                    cx,
                );
            }
            Ok(Err(_)) => {}
            Err(error) => {
                self.post_status(
                    format!("Unable to send the Git credential answer: {error:?}"),
                    StatusTone::Error,
                    cx,
                );
            }
        }
        self.maybe_request(cx);
        cx.notify();
    }

    fn post_status(&self, text: impl Into<String>, tone: StatusTone, cx: &mut Context<Self>) {
        let text = text.into();
        self.state.update(cx, |state, cx| {
            state.post_status(text, tone, cx);
        });
    }

    /// Post a status after the current effect cycle. Used from an observer of
    /// the state itself, where updating it directly would be re-entrant.
    fn defer_status(&self, text: impl Into<String>, tone: StatusTone, cx: &mut Context<Self>) {
        let text = text.into();
        let state = self.state.clone();
        cx.defer(move |cx| {
            state.update(cx, |state, cx| state.post_status(text, tone, cx));
        });
    }

    fn restore_focus(&mut self, window: &mut Window) {
        self.focus_input_pending = false;
        self.restore_focus_pending = false;
        if let Some(focus) = self.return_focus.take() {
            window.focus(&focus);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                self.cancel(window, cx);
                cx.stop_propagation();
            }
            "enter" => {
                self.submit(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn render_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if self.focus_input_pending {
            if self.return_focus.is_none() {
                self.return_focus = window.focused(cx);
            }
            if let Some(dialog) = self.dialog.as_ref() {
                let focus = dialog.field.focus_handle(cx);
                window.focus(&focus);
            }
            self.focus_input_pending = false;
        }
        let Some(dialog) = self.dialog.as_ref() else {
            return div().into_any_element();
        };
        let text = dialog.text.clone();
        let secret = dialog.secret;
        let field = dialog.field.render();
        let mut panel = div()
            .id("treering-prompt-dialog")
            .debug_selector(|| "treering-prompt-dialog".to_string())
            .w(px(DIALOG_WIDTH))
            .max_h(px(520.0))
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(PANEL_BG))
            .border_1()
            .border_color(rgb(PANEL_BORDER))
            .rounded_lg()
            .text_sm()
            .occlude()
            .track_focus(&self.focus_handle)
            .key_context("CredentialPrompt")
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .id("treering-prompt-title")
                    .debug_selector(|| "treering-prompt-title".to_string())
                    .text_lg()
                    .child(SharedString::from("Git needs credentials")),
            )
            .child(
                div()
                    .id("treering-prompt-text")
                    .debug_selector(|| "treering-prompt-text".to_string())
                    .text_sm()
                    .child(SharedString::from(text)),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(MUTED))
                    .child(SharedString::from(
                        "Git is waiting for this answer. TreeRing clears it after sending.",
                    )),
            )
            .child(
                div()
                    .id(if secret {
                        "treering-prompt-secret-row"
                    } else {
                        "treering-prompt-plain-row"
                    })
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(field),
            );
        if let Some(error) = &self.inline_error {
            panel = panel.child(
                div()
                    .id("treering-prompt-error")
                    .debug_selector(|| "treering-prompt-error".to_string())
                    .text_xs()
                    .text_color(rgb(0xfca5a5))
                    .child(SharedString::from(error.clone())),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    Button::new(
                        "treering-prompt-cancel",
                        "Cancel",
                        self.cancel_focus.clone(),
                    )
                    .kind(ButtonKind::Secondary)
                    .on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| {
                            this.cancel(window, cx);
                        },
                    )),
                )
                .child(
                    Button::new("treering-prompt-ok", "OK", self.ok_focus.clone())
                        .kind(ButtonKind::Primary)
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.submit(window, cx);
                        })),
                ),
        );
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .bg(rgba(0x00000099))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
            )
            .child(panel)
            .into_any_element()
    }

    /// Test-only, non-secret summary of the visible prompt: identity and the
    /// sanitized display text, never the answer or the field contents.
    #[cfg(debug_assertions)]
    pub(crate) fn prompt_id(&self) -> Option<&str> {
        self.dialog.as_ref().map(|dialog| dialog.prompt_id.as_str())
    }

    #[cfg(debug_assertions)]
    pub(crate) fn action_request_id(&self) -> Option<&str> {
        self.dialog
            .as_ref()
            .map(|dialog| dialog.action_request_id.as_str())
    }

    #[cfg(debug_assertions)]
    pub(crate) fn display_text(&self) -> Option<&str> {
        self.dialog.as_ref().map(|dialog| dialog.text.as_str())
    }

    #[cfg(debug_assertions)]
    pub(crate) fn is_secret(&self) -> bool {
        self.dialog.as_ref().is_some_and(|dialog| dialog.secret)
    }

    #[cfg(debug_assertions)]
    pub(crate) fn last_secret_zeroed(&self) -> Option<bool> {
        self.last_secret_zeroed
    }

    #[cfg(debug_assertions)]
    pub(crate) fn field_debug(&self, cx: &App) -> Option<String> {
        self.dialog
            .as_ref()
            .and_then(|dialog| dialog.field.debug_string(cx))
    }
}

impl Render for PromptController {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.restore_focus_pending) {
            if let Some(focus) = self.return_focus.take() {
                window.focus(&focus);
            }
        }
        if self.dialog.is_some() {
            self.render_dialog(window, cx)
        } else {
            div().into_any_element()
        }
    }
}

impl Drop for PromptController {
    fn drop(&mut self) {
        // Closing the window owns an outstanding prompt just like Cancel. The
        // entity has no Context at release time, so the bounded broker read is
        // handed to a short-lived worker instead of the window's JobSlots
        // (which may already be shutting down).
        if let Some(dialog) = self.dialog.take() {
            cancel_in_background(dialog.stamp.session.clone(), dialog.prompt_id);
        }
        self.fetch_slot.invalidate();
        self.answer_slot.invalidate();
    }
}

fn cancel_in_background(session: Arc<CoreSession>, prompt_id: String) {
    let _ = std::thread::Builder::new()
        .name("treering-prompt-cancel".into())
        .spawn(move || {
            let _ = session.service().answer_prompt(AnswerPromptRequest {
                request_id: "prompt-close".into(),
                prompt_id,
                answer: None,
            });
        });
}

/// Owns the answer between the field and the answer worker. If the worker
/// cannot start, `Drop` still overwrites the allocation. It deliberately has
/// no `Debug` or `Display` implementation.
struct ZeroizingAnswer(String);

impl ZeroizingAnswer {
    fn new(value: String) -> Self {
        Self(value)
    }

    fn as_str(&self) -> &str {
        &self.0
    }

    fn take(&mut self) -> String {
        std::mem::take(&mut self.0)
    }
}

impl Drop for ZeroizingAnswer {
    fn drop(&mut self) {
        zeroize_string(&mut self.0);
    }
}

/// Overwrite a retained answer. Uses volatile writes and a compiler fence so
/// the cleared allocation cannot be optimized back to a live store.
fn zeroize_string(value: &mut String) {
    let capacity = value.capacity();
    if capacity > 0 {
        unsafe {
            let bytes = value.as_mut_vec().as_mut_ptr();
            for index in 0..capacity {
                std::ptr::write_volatile(bytes.add(index), 0u8);
            }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        value.clear();
    }
}

/// Validate a credential answer before it leaves the UI. Digest newlines and
/// NULs, plus the core's 4096-byte limit, are reported without echoing the
/// answer.
fn validate_answer(answer: &str) -> Option<&'static str> {
    if answer.len() > ANSWER_LIMIT {
        return Some("The answer is too long.");
    }
    if answer.bytes().any(|byte| matches!(byte, 0 | b'\r' | b'\n')) {
        return Some("The answer cannot contain line breaks.");
    }
    None
}

/// Treat a Git-provided prompt as inert display data. Control characters and
/// bidi-control characters become replacement characters, and overly long
/// prompts are truncated with an ellipsis. The result never contains a raw
/// control character and is never interpreted as markup or a command.
pub(crate) fn prompt_display_text(raw: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in raw.chars() {
        if count == MAX_PROMPT_CHARS {
            truncated = true;
            break;
        }
        out.push(if ch.is_control() || is_bidi_control(ch) {
            '\u{FFFD}'
        } else {
            ch
        });
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

fn is_bidi_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}
