//! Shared modal overlays with focus trapping and focus restoration.
//!
//! A modal paints a full-window occluding backdrop, so clicks never reach the
//! graph or panels below it. `Tab` and `Shift-Tab` cycle inside the modal's
//! registered focus handles and wrap at the ends. `Escape` cancels and closes;
//! `Enter` activates the default button. The focus target that was active when
//! the modal opened is restored when it closes.

use std::rc::Rc;

use gpui::{
    AnyElement, App, ClickEvent, Context, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    MouseButton, Pixels, Render, SharedString, Window, div, prelude::*, px, rgb, rgba,
};

pub type ModalListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

pub struct ModalButton {
    label: SharedString,
    kind: super::ButtonKind,
    listener: ModalListener,
}

pub struct Modal {
    id: SharedString,
    title: SharedString,
    body: Option<Rc<dyn Fn(&mut Window, &mut App) -> AnyElement>>,
    primary: Option<ModalButton>,
    secondary: Option<ModalButton>,
    on_cancel: Option<ModalListener>,
    body_focus: Vec<FocusHandle>,
    container_focus: FocusHandle,
    primary_focus: FocusHandle,
    secondary_focus: FocusHandle,
    open: bool,
    return_focus: Option<FocusHandle>,
    width: Pixels,
}

impl Modal {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            body: None,
            primary: None,
            secondary: None,
            on_cancel: None,
            body_focus: Vec::new(),
            container_focus: cx.focus_handle(),
            primary_focus: cx.focus_handle(),
            secondary_focus: cx.focus_handle(),
            open: false,
            return_focus: None,
            width: px(480.0),
        }
    }

    /// Store a body builder, not a rendered element: GPUI elements belong to
    /// the frame that created them and cannot be cached in an entity.
    pub fn set_body(&mut self, body: impl Fn(&mut Window, &mut App) -> AnyElement + 'static) {
        self.body = Some(Rc::new(body));
    }

    pub fn set_primary(
        &mut self,
        label: impl Into<SharedString>,
        kind: super::ButtonKind,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) {
        self.primary = Some(ModalButton {
            label: label.into(),
            kind,
            listener: Rc::new(listener),
        });
    }

    pub fn set_secondary(
        &mut self,
        label: impl Into<SharedString>,
        kind: super::ButtonKind,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) {
        self.secondary = Some(ModalButton {
            label: label.into(),
            kind,
            listener: Rc::new(listener),
        });
    }

    pub fn set_on_cancel(
        &mut self,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) {
        self.on_cancel = Some(Rc::new(listener));
    }

    /// Add a body control (for example a text field) to the explicit tab ring.
    pub fn add_focus_handle(&mut self, handle: FocusHandle) {
        self.body_focus.push(handle);
    }

    pub fn width(mut self, width: Pixels) -> Self {
        self.width = width;
        self
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn return_focus(&self) -> Option<FocusHandle> {
        self.return_focus.clone()
    }

    pub fn container_focus_handle(&self) -> FocusHandle {
        self.container_focus.clone()
    }

    pub fn primary_focus_handle(&self) -> FocusHandle {
        self.primary_focus.clone()
    }

    pub fn secondary_focus_handle(&self) -> FocusHandle {
        self.secondary_focus.clone()
    }

    fn focus_order(&self) -> Vec<FocusHandle> {
        let mut handles = self.body_focus.clone();
        if self.secondary.is_some() {
            handles.push(self.secondary_focus.clone());
        }
        if self.primary.is_some() {
            handles.push(self.primary_focus.clone());
        }
        handles
    }

    fn initial_focus(&self) -> FocusHandle {
        self.body_focus
            .first()
            .cloned()
            .or_else(|| self.primary.is_some().then(|| self.primary_focus.clone()))
            .or_else(|| self.secondary.is_some().then(|| self.secondary_focus.clone()))
            .unwrap_or_else(|| self.container_focus.clone())
    }

    pub fn open_at(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let return_focus = window.focused(cx);
        self.open_with_return_focus(return_focus, window, cx);
    }

    /// Open while restoring focus to an explicit target, independent of the
    /// control that opened the modal. Features that open a modal from a panel
    /// or button can pass the graph's focus handle so closing always returns
    /// to the graph.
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
        let handle = self.initial_focus();
        window.focus(&handle);
    }

    /// Close and return the focus target to restore. Callers with a window
    /// should move focus to it, or use [`Self::hide`].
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
        // Hiding an already-closed modal must not blur or steal focus. This
        // also makes a listener that closes the modal before the key handler
        // runs harmless.
        if !self.open {
            return;
        }
        match self.close(cx) {
            Some(handle) => window.focus(&handle),
            None => window.blur(),
        }
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(listener) = self.on_cancel.clone() {
            listener(&ClickEvent::default(), window, cx);
        }
        self.hide(window, cx);
    }

    fn activate_primary(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(primary) = self.primary.as_ref() {
            let listener = primary.listener.clone();
            // Enter in the body runs while this entity is being updated.
            // Defer the public callback so a listener may safely close or
            // re-enter the modal without a nested entity update panic.
            window.defer(cx, move |window, cx| {
                listener(&ClickEvent::default(), window, cx);
            });
        }
    }

    fn modal_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "escape" => {
                self.cancel(window, cx);
                cx.stop_propagation();
            }
            "tab" => {
                cycle_focus(
                    &self.focus_order(),
                    event.keystroke.modifiers.shift,
                    window,
                    cx,
                );
                cx.stop_propagation();
            }
            "enter" => {
                let focused = window.focused(cx);
                let is_button = focused.as_ref() == Some(&self.primary_focus)
                    || focused.as_ref() == Some(&self.secondary_focus);
                if !is_button {
                    self.activate_primary(window, cx);
                }
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

fn cycle_focus(handles: &[FocusHandle], backwards: bool, window: &mut Window, cx: &mut App) {
    if handles.is_empty() {
        return;
    }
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

impl Render for Modal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }
        let id = self.id.clone();
        let mut panel = div()
            .id(SharedString::from(format!("{id}-panel")))
            .debug_selector({
                let id = id.clone();
                move || format!("{id}-panel")
            })
            .w(self.width)
            .max_h(px(520.0))
            .overflow_y_scroll()
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .bg(rgb(0x1f2329))
            .border_1()
            .border_color(rgb(0x3b414a))
            .rounded_lg()
            .text_sm()
            .key_context("Modal")
            .track_focus(&self.container_focus)
            .on_key_down(cx.listener(Self::modal_key_down))
            .child(div().text_lg().child(self.title.clone()));
        if let Some(body) = self.body.as_ref() {
            panel = panel.child(body(_window, cx));
        }
        let mut footer = div().flex().justify_end().gap_2();
        if let Some(secondary) = &self.secondary {
            let button = super::Button::new(
                SharedString::from(format!("{id}-secondary")),
                secondary.label.clone(),
                self.secondary_focus.clone(),
            )
            .kind(secondary.kind)
            .on_click({
                let listener = secondary.listener.clone();
                let handle = self.secondary_focus.clone();
                move |event, window, cx| {
                    window.focus(&handle);
                    listener(event, window, cx);
                }
            });
            footer = footer.child(button);
        }
        if let Some(primary) = &self.primary {
            let button = super::Button::new(
                SharedString::from(format!("{id}-primary")),
                primary.label.clone(),
                self.primary_focus.clone(),
            )
            .kind(primary.kind)
            .on_click({
                let listener = primary.listener.clone();
                let handle = self.primary_focus.clone();
                move |event, window, cx| {
                    window.focus(&handle);
                    listener(event, window, cx);
                }
            });
            footer = footer.child(button);
        }
        panel = panel.child(footer);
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

impl Focusable for Modal {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.container_focus.clone()
    }
}
