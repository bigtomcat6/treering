//! A dangerous-styled confirmation dialog.
//!
//! Reuses the modal focus contract: the backdrop blocks clicks, `Tab` and
//! `Shift-Tab` wrap between the cancel and confirm buttons, `Escape` cancels,
//! `Enter` confirms unless the cancel button owns focus, and the focus target
//! active when the dialog opened is restored when it closes.

use std::rc::Rc;

use gpui::{
    App, ClickEvent, Context, FocusHandle, IntoElement, KeyDownEvent, MouseButton, Render,
    SharedString, Window, div, prelude::*, px, rgb, rgba,
};

pub type ConfirmListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub struct ConfirmDialog {
    id: SharedString,
    title: SharedString,
    message: SharedString,
    confirm_label: SharedString,
    cancel_label: SharedString,
    on_confirm: Option<ConfirmListener>,
    on_cancel: Option<ConfirmListener>,
    container_focus: FocusHandle,
    confirm_focus: FocusHandle,
    cancel_focus: FocusHandle,
    open: bool,
    return_focus: Option<FocusHandle>,
}

impl ConfirmDialog {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        message: impl Into<SharedString>,
        confirm_label: impl Into<SharedString>,
        cancel_label: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            message: message.into(),
            confirm_label: confirm_label.into(),
            cancel_label: cancel_label.into(),
            on_confirm: None,
            on_cancel: None,
            container_focus: cx.focus_handle(),
            confirm_focus: cx.focus_handle(),
            cancel_focus: cx.focus_handle(),
            open: false,
            return_focus: None,
        }
    }

    pub fn set_on_confirm(
        &mut self,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) {
        self.on_confirm = Some(Rc::new(listener));
    }

    pub fn set_on_cancel(
        &mut self,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) {
        self.on_cancel = Some(Rc::new(listener));
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn return_focus(&self) -> Option<FocusHandle> {
        self.return_focus.clone()
    }

    pub fn confirm_focus_handle(&self) -> FocusHandle {
        self.confirm_focus.clone()
    }

    pub fn cancel_focus_handle(&self) -> FocusHandle {
        self.cancel_focus.clone()
    }

    pub fn container_focus_handle(&self) -> FocusHandle {
        self.container_focus.clone()
    }

    pub fn open_at(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let return_focus = window.focused(cx);
        self.open_with_return_focus(return_focus, window, cx);
    }

    /// Open while restoring focus to an explicit target, independent of the
    /// control that opened the dialog (for example the graph, not the panel
    /// button that started the action).
    pub fn open_at_with_return_focus(
        &mut self,
        return_focus: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_with_return_focus(Some(return_focus), window, cx);
    }

    fn open_with_return_focus(
        &mut self,
        return_focus: Option<FocusHandle>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open {
            return;
        }
        self.return_focus = return_focus;
        self.open = true;
        cx.notify();
        window.focus(&self.confirm_focus);
    }

    pub fn close(&mut self, cx: &mut Context<Self>) -> Option<FocusHandle> {
        if !self.open {
            return None;
        }
        self.open = false;
        let return_focus = self.return_focus.take();
        cx.notify();
        return_focus
    }

    pub fn hide(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A second hide is a no-op rather than a blur of whatever currently
        // owns focus.
        if !self.open {
            return;
        }
        match self.close(cx) {
            Some(handle) => window.focus(&handle),
            None => window.blur(),
        }
    }

    fn confirm(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(listener) = self.on_confirm.clone() {
            listener(&ClickEvent::default(), window, cx);
        }
        self.hide(window, cx);
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(listener) = self.on_cancel.clone() {
            listener(&ClickEvent::default(), window, cx);
        }
        self.hide(window, cx);
    }

    fn cycle(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        let handles = [self.cancel_focus.clone(), self.confirm_focus.clone()];
        let focused = window.focused(cx);
        let index = focused
            .as_ref()
            .and_then(|handle| handles.iter().position(|candidate| candidate == handle));
        let next = match (index, backwards) {
            (Some(position), false) => (position + 1) % handles.len(),
            (Some(position), true) => (position + handles.len() - 1) % handles.len(),
            (None, false) => 0,
            (None, true) => handles.len() - 1,
        };
        window.focus(&handles[next]);
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                self.cancel(window, cx);
                cx.stop_propagation();
            }
            "tab" => {
                self.cycle(event.keystroke.modifiers.shift, window, cx);
                cx.stop_propagation();
            }
            "enter" => {
                let focused = window.focused(cx);
                if focused.as_ref() != Some(&self.cancel_focus) {
                    self.confirm(window, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for ConfirmDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }
        let id = self.id.clone();
        let panel =
            div()
                .id(SharedString::from(format!("{id}-panel")))
                .debug_selector({
                    let id = id.clone();
                    move || format!("{id}-panel")
                })
                .w(px(440.0))
                .p_4()
                .flex()
                .flex_col()
                .gap_3()
                .bg(rgb(0x1f2329))
                .border_1()
                .border_color(rgb(0xb04444))
                .rounded_lg()
                .text_sm()
                .key_context("ConfirmDialog")
                .track_focus(&self.container_focus)
                .on_key_down(cx.listener(Self::key_down))
                .child(
                    div()
                        .text_lg()
                        .text_color(rgb(0xf3b9b9))
                        .child(self.title.clone()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(rgb(0xd8dde4))
                        .child(self.message.clone()),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            super::Button::new(
                                SharedString::from(format!("{id}-cancel")),
                                self.cancel_label.clone(),
                                self.cancel_focus.clone(),
                            )
                            .kind(super::ButtonKind::Secondary)
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, window, cx| this.cancel(window, cx),
                            )),
                        )
                        .child(
                            super::Button::new(
                                SharedString::from(format!("{id}-confirm")),
                                self.confirm_label.clone(),
                                self.confirm_focus.clone(),
                            )
                            .kind(super::ButtonKind::Danger)
                            .on_click(cx.listener(
                                |this, _: &ClickEvent, window, cx| this.confirm(window, cx),
                            )),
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
}

impl gpui::Focusable for ConfirmDialog {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.container_focus.clone()
    }
}
