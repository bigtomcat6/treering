//! Headless acceptance for the shared widget module.
//!
//! Run with DISPLAY and WAYLAND_DISPLAY unset. Every fixture builds its widgets
//! in a temporary, in-memory window; no saved repository or preferences are
//! read, matching the fresh-environment requirement.

use std::cell::Cell;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui::{
    Context, Entity, EntityInputHandler, FocusHandle, IntoElement, Modifiers, Render, SharedString,
    TestAppContext, VisualTestContext, Window, div, point, prelude::*, px,
};
use treering::widgets::{
    Banner, BannerTone, Button, ButtonKind, Checkbox, ConfirmDialog, Modal, MultiSelectList,
    MultiSelectOption, RadioGroup, RadioOption, SecretInput, Select, SelectOption, Stepper,
    TextInput,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// Run the widget suite with a brand-new HOME/data/config directory and no
/// saved preferences. Widgets must be fully usable with zero stored data.
#[gpui::test]
fn widgets_work_in_a_fresh_environment(cx: &mut TestAppContext) {
    const CHILD: &str = "TREERING_WIDGETS_FRESH_ENV";
    if std::env::var_os(CHILD).is_some() {
        // The child still runs a real widget interaction, proving that no
        // saved state was consulted to build or drive the shared widgets.
        let secret = cx.new(|cx| SecretInput::new("Secret", "fresh-secret", cx));
        let (_view, cx) = cx.add_window_view(|_, _| Host {
            child: secret.clone(),
        });
        cx.run_until_parked();
        click(cx, "fresh-secret");
        cx.simulate_input("fresh");
        cx.run_until_parked();
        assert_eq!(secret.update(cx, |secret, cx| secret.take(cx)), "fresh");
        return;
    }

    let root = fresh_directory();
    for sub in ["home", "data", "config", "tmp"] {
        std::fs::create_dir(root.join(sub)).unwrap();
    }
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "widgets_work_in_a_fresh_environment", "--test-threads=1"])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("HOME", root.join("home"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("TMPDIR", root.join("tmp"))
        .env(CHILD, "1")
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success(),
        "fresh-environment widget run failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn fresh_directory() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "treering-widgets-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&path);
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn focus(cx: &mut VisualTestContext) -> Option<FocusHandle> {
    cx.update(|window, cx| window.focused(cx))
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

/// A minimal root that lays one widget entity in a sized window.
struct Host<T: Render + 'static> {
    child: Entity<T>,
}

impl<T: Render + 'static> Render for Host<T> {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().relative().child(self.child.clone())
    }
}

#[gpui::test]
fn button_click_focuses_and_keyboard_activates(cx: &mut TestAppContext) {
    let clicks = Rc::new(Cell::new(0usize));
    let (root, cx) = cx.add_window_view(|_, cx| ButtonRoot {
        focus: cx.focus_handle(),
        clicks: clicks.clone(),
    });
    let focus_handle = root.read_with(cx, |root, _| root.focus.clone());
    cx.run_until_parked();

    click(cx, "test-button");
    assert_eq!(clicks.get(), 1, "a left click fires the listener");
    assert_eq!(
        focus(cx),
        Some(focus_handle),
        "a left click focuses the button"
    );

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(clicks.get(), 2, "Enter activates a focused button");
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert_eq!(clicks.get(), 3, "Space activates a focused button");
}

struct ButtonRoot {
    focus: FocusHandle,
    clicks: Rc<Cell<usize>>,
}

impl Render for ButtonRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let clicks = self.clicks.clone();
        div().size_full().p_4().child(
            Button::new("test-button", "Run", self.focus.clone())
                .kind(ButtonKind::Primary)
                .on_click(move |_, _, _| clicks.set(clicks.get() + 1)),
        )
    }
}

#[gpui::test]
fn checkbox_click_and_keyboard_toggle_with_focus(cx: &mut TestAppContext) {
    let changes = Rc::new(Cell::new(0usize));
    let checkbox = cx.new(|cx| {
        let mut checkbox = Checkbox::new("test-checkbox", "Remember", cx);
        let changes = changes.clone();
        checkbox.set_on_change(move |_, _| changes.set(changes.get() + 1));
        checkbox
    });
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: checkbox.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-checkbox");
    assert!(checkbox.read_with(cx, |checkbox, _| checkbox.checked()));
    assert_eq!(changes.get(), 1);
    assert_eq!(
        focus(cx),
        Some(checkbox.read_with(cx, |checkbox, _| checkbox.focus_handle())),
        "a click focuses the checkbox row"
    );

    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert!(!checkbox.read_with(cx, |checkbox, _| checkbox.checked()));
    assert_eq!(changes.get(), 2, "Space toggles the focused checkbox");
}

#[gpui::test]
fn radio_group_click_and_arrow_keys_move_selection(cx: &mut TestAppContext) {
    let changes = Rc::new(Cell::new(0usize));
    let radio = cx.new(|cx| {
        let mut radio = RadioGroup::new(
            "test-radio",
            vec![
                RadioOption::new("one", "One"),
                RadioOption::new("two", "Two"),
                RadioOption::new("three", "Three"),
            ],
            cx,
        );
        radio.set_selected("one", cx);
        let changes = changes.clone();
        radio.set_on_change(move |_, _| changes.set(changes.get() + 1));
        radio
    });
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: radio.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-radio-option-2");
    assert_eq!(
        radio.read_with(cx, |radio, _| radio.selected().map(str::to_string)),
        Some("three".to_string())
    );
    assert_eq!(changes.get(), 1);
    assert_eq!(
        focus(cx),
        Some(radio.read_with(cx, |radio, _| radio.focus_handle()))
    );

    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(
        radio.read_with(cx, |radio, _| radio.selected().map(str::to_string)),
        Some("one".to_string()),
        "Down wraps to the first option"
    );
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(
        radio.read_with(cx, |radio, _| radio.selected().map(str::to_string)),
        Some("three".to_string()),
        "Up wraps to the last option"
    );
}

#[gpui::test]
fn select_opens_with_keyboard_and_selects_with_enter(cx: &mut TestAppContext) {
    let changes = Rc::new(Cell::new(0usize));
    let select = cx.new(|cx| {
        let mut select = Select::new(
            "test-select",
            "Choose",
            vec![
                SelectOption::new("alpha", "Alpha"),
                SelectOption::new("beta", "Beta"),
                SelectOption::new("gamma", "Gamma"),
            ],
            cx,
        );
        let changes = changes.clone();
        select.set_on_change(move |_, _| changes.set(changes.get() + 1));
        select
    });
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: select.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-select");
    assert!(select.read_with(cx, |select, _| select.is_open()));
    assert_eq!(
        focus(cx),
        Some(select.read_with(cx, |select, _| select.focus_handle()))
    );
    click(cx, "test-select-option-1");
    assert_eq!(
        select.read_with(cx, |select, _| select.selected().map(str::to_string)),
        Some("beta".to_string())
    );
    assert!(!select.read_with(cx, |select, _| select.is_open()));
    assert_eq!(changes.get(), 1);

    click(cx, "test-select");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(
        select.read_with(cx, |select, _| select.selected().map(str::to_string)),
        Some("gamma".to_string())
    );
    assert_eq!(changes.get(), 2);

    click(cx, "test-select");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!select.read_with(cx, |select, _| select.is_open()));
    assert_eq!(
        select.read_with(cx, |select, _| select.selected().map(str::to_string)),
        Some("gamma".to_string()),
        "Escape does not change the value"
    );
}

#[gpui::test]
fn text_input_keeps_selection_and_ime_composition(cx: &mut TestAppContext) {
    let input = cx.new(|cx| TextInput::with_selector("", "Type", "test-text", cx));
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: input.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-text");
    assert_eq!(
        focus(cx),
        Some(input.read_with(cx, |input, _| input.focus_handle()))
    );
    cx.simulate_input("abc");
    cx.run_until_parked();
    assert_eq!(input.read_with(cx, |input, _| input.value()), "abc");

    cx.simulate_keystrokes("shift-left");
    cx.run_until_parked();
    cx.simulate_input("Z");
    cx.run_until_parked();
    assert_eq!(
        input.read_with(cx, |input, _| input.value()),
        "abZ",
        "typing replaces the selected character"
    );

    let marked = input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "かな", Some(0..2), window, cx);
        input.marked_text_range(window, cx)
    });
    assert!(marked.is_some(), "IME composition keeps a marked range");
    assert_eq!(input.read_with(cx, |input, _| input.value()), "abZかな");
}

#[gpui::test]
fn masked_text_input_redacts_native_readback_and_click_past_bullets_reaches_end(
    cx: &mut TestAppContext,
) {
    let input = cx.new(|cx| TextInput::new_secret("", "Secret", "test-masked", cx));
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: input.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-masked");
    cx.simulate_input("abcdefg");
    cx.run_until_parked();
    assert!(
        input.read_with(cx, |input, _| input.value().is_empty()),
        "the generic accessor must not copy masked text"
    );

    let (redacted, actual) = input.update_in(cx, |input, window, cx| {
        let mut actual = None;
        let redacted = input
            .text_for_range(0..7, &mut actual, window, cx)
            .expect("the masked field answers the platform request");
        (redacted, actual)
    });
    assert_eq!(redacted, "•••••••");
    assert_eq!(actual, Some(0..7));
    assert!(
        !redacted.contains("abcdefg"),
        "native text readback must not expose cleartext"
    );

    let (redacted, shown) = input.update_in(cx, |input, window, cx| {
        input.set_value("pä日", cx);
        let mut actual = None;
        let redacted = input
            .text_for_range(0..3, &mut actual, window, cx)
            .expect("the masked field answers the platform request");
        (redacted, input.display_text())
    });
    assert_eq!(
        redacted, "•••",
        "one readback bullet per UTF-16 unit, never the cleartext"
    );
    assert_eq!(shown, "•••", "one paint bullet per character");

    input.update_in(cx, |input, window, cx| {
        input.set_value("abcdefg", cx);
        window.focus(&input.focus_handle());
    });
    cx.run_until_parked();

    let bounds = cx.debug_bounds("test-masked").unwrap();
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width - px(1.0),
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    let selection = input.update_in(cx, |input, window, cx| {
        input
            .selected_text_range(false, window, cx)
            .map(|selection| selection.range)
    });
    assert_eq!(
        selection,
        Some(7..7),
        "a click past the seven bullets maps to the end of the cleartext"
    );

    let taken = input.update(cx, |input, cx| input.take_secret(cx));
    assert_eq!(
        taken, "abcdefg",
        "reading the generic accessor did not consume the secret"
    );
    assert!(
        input.read_with(cx, |input, _| input.buffer_is_zeroed()),
        "the full owned allocation is erased after take"
    );
}

#[gpui::test]
fn ime_marked_selection_offsets_follow_new_text_after_non_ascii_prefix(cx: &mut TestAppContext) {
    let input = cx.new(|cx| TextInput::with_selector("", "Type", "test-ime-offset", cx));
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: input.clone(),
    });
    cx.run_until_parked();

    let (selected, selected_text, marked) = input.update_in(cx, |input, window, cx| {
        input.replace_text_in_range(None, "日本", window, cx);
        input.replace_and_mark_text_in_range(None, "かな", Some(1..2), window, cx);
        let selected = input
            .selected_text_range(false, window, cx)
            .expect("the composition has a selection")
            .range;
        let mut actual = None;
        let selected_text = input
            .text_for_range(selected.clone(), &mut actual, window, cx)
            .expect("the selected text is available");
        let marked = input.marked_text_range(window, cx);
        (selected, selected_text, marked)
    });
    assert_eq!(selected, 3..4, "the second kana is selected");
    assert_eq!(selected_text, "な");
    assert_eq!(marked, Some(2..4));

    let (selected, selected_text) = input.update_in(cx, |input, window, cx| {
        input.replace_and_mark_text_in_range(None, "かん", Some(2..2), window, cx);
        let selected = input
            .selected_text_range(false, window, cx)
            .expect("the composition has a selection")
            .range;
        let mut actual = None;
        let selected_text = input
            .text_for_range(selected.clone(), &mut actual, window, cx)
            .expect("the selected text is available");
        (selected, selected_text)
    });
    assert_eq!(selected, 4..4, "the caret stays at the end of the new text");
    assert_eq!(selected_text, "");

    let value = input.update_in(cx, |input, window, cx| {
        input.replace_text_in_range(Some(2..4), "漢字", window, cx);
        input.value()
    });
    assert_eq!(value, "日本漢字");
}

#[gpui::test]
fn secret_input_masks_redacts_and_zeroes_after_take(cx: &mut TestAppContext) {
    let secret = cx.new(|cx| SecretInput::new("Secret", "test-secret", cx));
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: secret.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-secret");
    cx.simulate_input("hunter2");
    cx.run_until_parked();
    let shown = secret.read_with(cx, |secret, cx| secret.display_text(cx));
    assert_eq!(
        shown, "•••••••",
        "the field paints one bullet per character"
    );
    assert!(!shown.contains("hunter2"));

    let debug = format!(
        "{:?}",
        secret.read_with(cx, |secret, _| format!("{secret:?}"))
    );
    let display = format!("{}", secret.read_with(cx, |secret, _| format!("{secret}")));
    assert!(!debug.contains("hunter2"), "Debug must not leak the secret");
    assert!(
        !display.contains("hunter2"),
        "Display must not leak the secret"
    );
    assert!(debug.contains("<redacted>"));
    assert!(display.contains("<redacted>"));

    let taken = secret.update(cx, |secret, cx| secret.take(cx));
    assert_eq!(taken, "hunter2");
    assert!(
        secret.read_with(cx, |secret, cx| secret.buffer_is_zeroed(cx)),
        "taking the value zeroes the backing allocation"
    );
    assert!(secret.update(cx, |secret, cx| secret.take(cx)).is_empty());
}

#[gpui::test]
fn multi_select_filters_and_toggles(cx: &mut TestAppContext) {
    let changes = Rc::new(Cell::new(0usize));
    let list = cx.new(|cx| {
        let mut list = MultiSelectList::new(
            "test-multi",
            "test-multi-filter",
            vec![
                MultiSelectOption::new("alpha", "Alpha"),
                MultiSelectOption::new("beta", "Beta"),
                MultiSelectOption::new("gamma", "Gamma"),
            ],
            cx,
        );
        let changes = changes.clone();
        list.set_on_change(move |_, _| changes.set(changes.get() + 1));
        list
    });
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: list.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-multi-filter");
    cx.simulate_input("be");
    cx.run_until_parked();
    assert_eq!(
        list.read_with(cx, |list, _| list.filter_text().to_string()),
        "be",
        "the filter field received the typed text"
    );
    assert_eq!(
        list.read_with(cx, |list, _| list.visible_values()),
        vec![SharedString::from("beta")],
        "only the matching option stays materialised"
    );
    click(cx, "test-multi-option-1");
    assert_eq!(
        list.read_with(cx, |list, _| list.selected()),
        vec![SharedString::from("beta")]
    );
    assert_eq!(changes.get(), 1);

    click(cx, "test-multi-filter");
    cx.simulate_keystrokes("backspace backspace");
    cx.run_until_parked();
    assert!(cx.debug_bounds("test-multi-option-0").is_some());
    click(cx, "test-multi-option-0");
    assert_eq!(
        list.read_with(cx, |list, _| list.selected()),
        vec![SharedString::from("alpha"), SharedString::from("beta")]
    );

    // The list owns focus after a row click, so Up/Down and Space operate on
    // the highlighted row instead of the filter text.
    cx.simulate_keystrokes("down space");
    cx.run_until_parked();
    assert_eq!(
        list.read_with(cx, |list, _| list.selected()),
        vec![SharedString::from("alpha")]
    );

    click(cx, "test-multi-filter");
    cx.simulate_input("zzz");
    cx.run_until_parked();
    assert!(
        list.read_with(cx, |list, _| list.visible_values())
            .is_empty(),
        "a filter with no matches leaves no option rows"
    );
}

#[gpui::test]
fn stepper_clamps_steps_and_arrow_keys(cx: &mut TestAppContext) {
    let changes = Rc::new(Cell::new(0usize));
    let stepper = cx.new(|cx| {
        let mut stepper = Stepper::new("test-stepper", "test-stepper-input", 1, 1, 3, cx);
        let changes = changes.clone();
        stepper.set_on_change(move |_, _| changes.set(changes.get() + 1));
        stepper
    });
    let (_view, cx) = cx.add_window_view(|_, _| Host {
        child: stepper.clone(),
    });
    cx.run_until_parked();

    click(cx, "test-stepper-plus");
    click(cx, "test-stepper-plus");
    assert_eq!(stepper.read_with(cx, |stepper, _| stepper.value()), 3);
    click(cx, "test-stepper-plus");
    assert_eq!(
        stepper.read_with(cx, |stepper, _| stepper.value()),
        3,
        "the maximum is a hard clamp"
    );
    click(cx, "test-stepper-minus");
    assert_eq!(stepper.read_with(cx, |stepper, _| stepper.value()), 2);

    click(cx, "test-stepper-input");
    cx.simulate_keystrokes("down down down");
    cx.run_until_parked();
    assert_eq!(
        stepper.read_with(cx, |stepper, _| stepper.value()),
        1,
        "the minimum is a hard clamp"
    );
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(stepper.read_with(cx, |stepper, _| stepper.value()), 2);

    cx.simulate_input("99");
    cx.run_until_parked();
    assert_eq!(
        stepper.read_with(cx, |stepper, _| stepper.value()),
        3,
        "typed values are clamped"
    );
    assert_eq!(
        stepper.read_with(cx, |stepper, cx| stepper.input_value(cx)),
        "3",
        "the visible field is synchronised with the clamped value"
    );
    assert_eq!(changes.get(), 6);
}

#[gpui::test]
fn banners_expose_all_tones_and_a_focusable_dismiss(cx: &mut TestAppContext) {
    let dismissals = Rc::new(Cell::new(0usize));
    let (root, cx) = cx.add_window_view(|_, cx| BannerRoot {
        dismissals: dismissals.clone(),
        dismiss_focus: cx.focus_handle(),
    });
    let dismiss_focus = root.read_with(cx, |root, _| root.dismiss_focus.clone());
    cx.run_until_parked();

    assert!(cx.debug_bounds("test-banner-info").is_some());
    assert!(cx.debug_bounds("test-banner-warning").is_some());
    assert!(cx.debug_bounds("test-banner-error").is_some());
    click(cx, "test-banner-error-dismiss");
    assert_eq!(dismissals.get(), 1);
    assert_eq!(focus(cx), Some(dismiss_focus));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        dismissals.get(),
        2,
        "Enter activates the focused dismiss button"
    );
}

struct BannerRoot {
    dismissals: Rc<Cell<usize>>,
    dismiss_focus: FocusHandle,
}

impl Render for BannerRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let dismissals = self.dismissals.clone();
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_2()
            .p_4()
            .child(Banner::new(
                "test-banner-info",
                BannerTone::Info,
                "Informational message.",
            ))
            .child(Banner::new(
                "test-banner-warning",
                BannerTone::Warning,
                "Warning message.",
            ))
            .child(
                Banner::new("test-banner-error", BannerTone::Error, "Error message.").dismiss(
                    "Dismiss",
                    self.dismiss_focus.clone(),
                    move |_, _, _| dismissals.set(dismissals.get() + 1),
                ),
            )
    }
}

#[gpui::test]
fn modal_blocks_background_clicks_traps_focus_and_restores_it(cx: &mut TestAppContext) {
    let background_clicks = Rc::new(Cell::new(0usize));
    let primary_clicks = Rc::new(Cell::new(0usize));
    let primary_clicks_handle = primary_clicks.clone();
    let cancel_clicks = Rc::new(Cell::new(0usize));
    let cancel_clicks_handle = cancel_clicks.clone();
    let escape_calls = Rc::new(Cell::new(0usize));
    let calls = escape_calls.clone();
    let modal = cx.new(|cx| {
        let entity = cx.weak_entity();
        let mut modal = Modal::new("test-modal", "Confirm action", cx);
        modal.set_body(|_, _| div().text_xs().child("Modal body").into_any_element());
        modal.set_primary("Continue", ButtonKind::Primary, move |_, _, _| {
            primary_clicks_handle.set(primary_clicks_handle.get() + 1)
        });
        modal.set_secondary("Cancel", ButtonKind::Secondary, move |_, _, _| {
            cancel_clicks_handle.set(cancel_clicks_handle.get() + 1)
        });
        modal.set_on_cancel(move |_, window, cx| {
            entity
                .update(cx, |modal, cx| {
                    assert!(
                        !modal.is_open(),
                        "Escape closes before invoking the callback"
                    );
                    modal.hide(window, cx);
                })
                .unwrap();
            calls.set(calls.get() + 1);
        });
        modal
    });
    let (view, cx) = cx.add_window_view(|_, cx| ModalRoot {
        background_focus: cx.focus_handle(),
        graph_focus: cx.focus_handle(),
        background_clicks: background_clicks.clone(),
        modal: modal.clone(),
    });
    let background_focus = view.read_with(cx, |root, _| root.background_focus.clone());
    let graph_focus = view.read_with(cx, |root, _| root.graph_focus.clone());
    cx.run_until_parked();

    click(cx, "test-background");
    assert_eq!(background_clicks.get(), 1);
    assert_eq!(focus(cx), Some(background_focus.clone()));

    modal.update_in(cx, |modal, window, cx| {
        modal.open_at_with_return_focus(graph_focus.clone(), window, cx)
    });
    cx.run_until_parked();
    assert!(modal.read_with(cx, |modal, _| modal.is_open()));
    assert_eq!(
        focus(cx),
        Some(modal.read_with(cx, |modal, _| modal.primary_focus_handle())),
        "the modal takes focus when it opens"
    );

    click(cx, "test-background");
    assert_eq!(
        background_clicks.get(),
        1,
        "the occluding backdrop must block clicks below the modal"
    );

    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(modal.read_with(cx, |modal, _| modal.secondary_focus_handle())),
        "Tab moves focus to the next modal control"
    );
    cx.simulate_keystrokes("shift-tab");
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(modal.read_with(cx, |modal, _| modal.primary_focus_handle())),
        "Shift-Tab moves focus back"
    );

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(
        primary_clicks.get(),
        1,
        "Enter activates the default button"
    );

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!modal.read_with(cx, |modal, _| modal.is_open()));
    assert_eq!(escape_calls.get(), 1);
    assert_eq!(
        focus(cx),
        Some(graph_focus),
        "closing restores focus to the graph, not the opener"
    );
    assert_eq!(
        cancel_clicks.get(),
        0,
        "Escape cancels without the secondary listener"
    );
}

#[gpui::test]
fn modal_body_enter_defers_listener_and_hide_twice_keeps_focus(cx: &mut TestAppContext) {
    let primary_calls = Rc::new(Cell::new(0usize));
    let calls = primary_calls.clone();
    let modal = cx.new(|cx| {
        let entity = cx.weak_entity();
        let mut modal = Modal::new("test-modal-enter", "Confirm action", cx);
        modal.set_body(|_, _| div().text_xs().child("Modal body").into_any_element());
        modal.set_primary("Continue", ButtonKind::Primary, move |_, window, cx| {
            calls.set(calls.get() + 1);
            // A listener is allowed to close the modal. Enter in the body is
            // handled during the modal's entity update, so this must not be a
            // nested update.
            entity
                .update(cx, |modal, cx| modal.hide(window, cx))
                .unwrap();
        });
        modal
    });
    let (root, cx) = cx.add_window_view(|_, cx| ModalRoot {
        background_focus: cx.focus_handle(),
        graph_focus: cx.focus_handle(),
        background_clicks: Rc::new(Cell::new(0)),
        modal: modal.clone(),
    });
    let background_focus = root.read_with(cx, |root, _| root.background_focus.clone());
    let graph_focus = root.read_with(cx, |root, _| root.graph_focus.clone());
    cx.run_until_parked();

    click(cx, "test-background");
    assert_eq!(focus(cx), Some(background_focus.clone()));
    modal.update_in(cx, |modal, window, cx| {
        modal.open_at_with_return_focus(graph_focus.clone(), window, cx);
        // Put focus on the panel/body, not on either footer button.
        window.focus(&modal.container_focus_handle());
    });
    cx.run_until_parked();

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(primary_calls.get(), 1);
    assert!(!modal.read_with(cx, |modal, _| modal.is_open()));
    assert_eq!(focus(cx), Some(graph_focus.clone()));

    click(cx, "test-background");
    modal.update_in(cx, |modal, window, cx| {
        modal.open_at_with_return_focus(graph_focus.clone(), window, cx)
    });
    modal.update_in(cx, |modal, window, cx| modal.hide(window, cx));
    cx.run_until_parked();
    assert!(!modal.read_with(cx, |modal, _| modal.is_open()));
    assert_eq!(
        focus(cx),
        Some(graph_focus.clone()),
        "the explicit target wins over the control that opened the modal"
    );
    click(cx, "test-background");
    modal.update_in(cx, |modal, window, cx| modal.hide(window, cx));
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(background_focus),
        "a second hide does not blur or steal focus"
    );
}

struct ModalRoot {
    background_focus: FocusHandle,
    graph_focus: FocusHandle,
    background_clicks: Rc<Cell<usize>>,
    modal: Entity<Modal>,
}

impl Render for ModalRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let background_clicks = self.background_clicks.clone();
        div()
            .size_full()
            .relative()
            .p_4()
            .child(
                Button::new(
                    "test-background",
                    "Background",
                    self.background_focus.clone(),
                )
                .kind(ButtonKind::Secondary)
                .on_click(move |_, _, _| background_clicks.set(background_clicks.get() + 1)),
            )
            .child(div().track_focus(&self.graph_focus).child("Graph"))
            .child(self.modal.clone())
    }
}

#[gpui::test]
fn confirm_dialog_enter_confirms_escape_cancels_and_focus_returns(cx: &mut TestAppContext) {
    let confirmed = Rc::new(Cell::new(0usize));
    let cancelled = Rc::new(Cell::new(0usize));
    let dialog = reentrant_confirm_dialog(cx, &confirmed, &cancelled);
    let (root, cx) = cx.add_window_view(|_, cx| ConfirmRoot {
        background_focus: cx.focus_handle(),
        graph_focus: cx.focus_handle(),
        dialog: dialog.clone(),
    });
    let background_focus = root.read_with(cx, |root, _| root.background_focus.clone());
    let graph_focus = root.read_with(cx, |root, _| root.graph_focus.clone());
    cx.run_until_parked();

    click(cx, "test-background");
    assert_eq!(focus(cx), Some(background_focus.clone()));

    dialog.update_in(cx, |dialog, window, cx| {
        dialog.open_at_with_return_focus(graph_focus.clone(), window, cx)
    });
    cx.run_until_parked();
    assert!(dialog.read_with(cx, |dialog, _| dialog.is_open()));
    assert_eq!(
        focus(cx),
        Some(dialog.read_with(cx, |dialog, _| dialog.confirm_focus_handle())),
        "the dangerous confirm button takes initial focus"
    );

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!dialog.read_with(cx, |dialog, _| dialog.is_open()));
    assert_eq!(cancelled.get(), 1);
    assert_eq!(confirmed.get(), 0);
    assert_eq!(focus(cx), Some(graph_focus.clone()));

    dialog.update_in(cx, |dialog, window, cx| {
        dialog.open_at_with_return_focus(graph_focus.clone(), window, cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(dialog.read_with(cx, |dialog, _| dialog.cancel_focus_handle())),
        "Tab wraps to the cancel button"
    );
    cx.simulate_keystrokes("shift-tab");
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(dialog.read_with(cx, |dialog, _| dialog.confirm_focus_handle()))
    );

    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(confirmed.get(), 1);
    assert!(!dialog.read_with(cx, |dialog, _| dialog.is_open()));
    assert_eq!(focus(cx), Some(graph_focus.clone()));

    // Enter on the panel (not a focused button) takes the dialog's default path.
    dialog.update_in(cx, |dialog, window, cx| {
        dialog.open_at_with_return_focus(graph_focus.clone(), window, cx);
        window.focus(&dialog.container_focus_handle());
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(confirmed.get(), 2);
    assert!(!dialog.read_with(cx, |dialog, _| dialog.is_open()));
    assert_eq!(focus(cx), Some(graph_focus.clone()));

    click(cx, "test-background");
    dialog.update_in(cx, |dialog, window, cx| {
        dialog.open_at_with_return_focus(graph_focus.clone(), window, cx)
    });
    dialog.update_in(cx, |dialog, window, cx| dialog.hide(window, cx));
    cx.run_until_parked();
    assert!(!dialog.read_with(cx, |dialog, _| dialog.is_open()));
    assert_eq!(
        focus(cx),
        Some(graph_focus.clone()),
        "the explicit target wins over the control that opened the dialog"
    );
    click(cx, "test-background");
    dialog.update_in(cx, |dialog, window, cx| dialog.hide(window, cx));
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(background_focus),
        "a second hide does not blur or steal focus"
    );
}

#[gpui::test]
fn confirm_dialog_mouse_buttons_allow_reentry(cx: &mut TestAppContext) {
    let confirmed = Rc::new(Cell::new(0usize));
    let cancelled = Rc::new(Cell::new(0usize));
    let dialog = reentrant_confirm_dialog(cx, &confirmed, &cancelled);
    let (root, cx) = cx.add_window_view(|_, cx| ConfirmRoot {
        background_focus: cx.focus_handle(),
        graph_focus: cx.focus_handle(),
        dialog: dialog.clone(),
    });
    let graph_focus = root.read_with(cx, |root, _| root.graph_focus.clone());

    for (button, expected) in [
        ("test-confirm-confirm", (1, 0)),
        ("test-confirm-cancel", (1, 1)),
    ] {
        dialog.update_in(cx, |dialog, window, cx| {
            dialog.open_at_with_return_focus(graph_focus.clone(), window, cx)
        });
        cx.run_until_parked();
        click(cx, button);
        assert_eq!((confirmed.get(), cancelled.get()), expected);
        assert!(!dialog.read_with(cx, |dialog, _| dialog.is_open()));
        assert_eq!(focus(cx), Some(graph_focus.clone()));
    }
}

fn reentrant_confirm_dialog(
    cx: &mut TestAppContext,
    confirmed: &Rc<Cell<usize>>,
    cancelled: &Rc<Cell<usize>>,
) -> Entity<ConfirmDialog> {
    cx.new(|cx| {
        let mut dialog = ConfirmDialog::new(
            "test-confirm",
            "Delete branch",
            "This cannot be undone.",
            "Delete",
            "Keep",
            cx,
        );
        let listener = |calls: Rc<Cell<usize>>| {
            let entity = cx.weak_entity();
            move |_: &gpui::ClickEvent, window: &mut Window, cx: &mut gpui::App| {
                entity
                    .update(cx, |dialog, cx| {
                        assert!(
                            !dialog.is_open(),
                            "the dialog closes before invoking its callback"
                        );
                        dialog.hide(window, cx);
                    })
                    .unwrap();
                calls.set(calls.get() + 1);
            }
        };
        dialog.set_on_confirm(listener(confirmed.clone()));
        dialog.set_on_cancel(listener(cancelled.clone()));
        dialog
    })
}

struct ConfirmRoot {
    background_focus: FocusHandle,
    graph_focus: FocusHandle,
    dialog: Entity<ConfirmDialog>,
}

impl Render for ConfirmRoot {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .relative()
            .p_4()
            .child(Button::new(
                "test-background",
                "Background",
                self.background_focus.clone(),
            ))
            .child(div().track_focus(&self.graph_focus).child("Graph"))
            .child(self.dialog.clone())
    }
}
