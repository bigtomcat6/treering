//! A labelled checkbox with click and keyboard toggling.
//!
//! `Space` and `Enter` toggle through GPUI's standard focused-element
//! activation, and a left click focuses the row before toggling.

use std::rc::Rc;

use gpui::{
    App, Context, FocusHandle, Focusable, IntoElement, MouseButton, Render, SharedString, Window,
    div, prelude::*, px, rgb,
};

pub type CheckboxListener = Rc<dyn Fn(bool, &mut App) + 'static>;

pub struct Checkbox {
    id: SharedString,
    label: SharedString,
    checked: bool,
    disabled: bool,
    focus_handle: FocusHandle,
    on_change: Option<CheckboxListener>,
}

impl Checkbox {
    pub fn new(
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            checked: false,
            disabled: false,
            focus_handle: cx.focus_handle().tab_stop(true),
            on_change: None,
        }
    }

    pub fn checked(&self) -> bool {
        self.checked
    }

    pub fn set_checked(&mut self, checked: bool, cx: &mut Context<Self>) {
        if self.checked == checked {
            return;
        }
        self.checked = checked;
        if let Some(listener) = self.on_change.clone() {
            listener(checked, cx);
        }
        cx.notify();
    }

    pub fn disabled(&self) -> bool {
        self.disabled
    }

    pub fn set_disabled(&mut self, disabled: bool, cx: &mut Context<Self>) {
        self.disabled = disabled;
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn set_on_change(&mut self, listener: impl Fn(bool, &mut App) + 'static) {
        self.on_change = Some(Rc::new(listener));
    }

    fn key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (event.keystroke.key == "enter" || event.keystroke.key == "space")
            && !event.keystroke.modifiers.modified()
        {
            self.toggle(window, cx);
            cx.stop_propagation();
        }
    }

    fn toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.disabled {
            return;
        }
        window.focus(&self.focus_handle);
        let next = !self.checked;
        self.set_checked(next, cx);
    }
}

impl Render for Checkbox {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.id.clone();
        let checked = self.checked;
        let disabled = self.disabled;
        let check = div()
            .w(px(14.0))
            .h(px(14.0))
            .border_1()
            .border_color(rgb(if checked { 0x3d6fd8 } else { 0x6b7683 }))
            .rounded_sm()
            .flex()
            .items_center()
            .justify_center()
            .when(checked, |element| element.bg(rgb(0x3d6fd8)))
            .child(
                div()
                    .text_color(rgb(0xffffff))
                    .text_size(px(10.0))
                    .child(if checked {
                        SharedString::from("✓")
                    } else {
                        SharedString::from("")
                    }),
            );
        let mut row = div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .flex()
            .items_center()
            .gap_2()
            .px_1()
            .py_1()
            .rounded_sm()
            .focus(|style| style.bg(rgb(0x2a3038)))
            .child(check)
            .child(div().text_xs().child(self.label.clone()));
        if disabled {
            row = row.opacity(0.45).cursor_default();
        } else {
            let focus = self.focus_handle.clone();
            row = row
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, window, _| {
                    window.focus(&focus);
                })
                .on_key_down(cx.listener(Self::key_down))
                .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                    if matches!(event, gpui::ClickEvent::Mouse(_)) {
                        this.toggle(window, cx);
                    }
                }));
        }
        row
    }
}

impl Focusable for Checkbox {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
