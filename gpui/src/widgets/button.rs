//! A focusable shared button.
//!
//! The caller supplies the [`FocusHandle`] so a dialog can put the button in
//! its explicit tab order. A left click focuses the button before firing the
//! listener; GPUI's standard keyboard activation then makes `Enter` and
//! `Space` fire the same listener while the button is focused.

use std::rc::Rc;

use gpui::{
    App, ClickEvent, FocusHandle, IntoElement, MouseButton, RenderOnce, SharedString, Window, div,
    prelude::*, rgb,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

pub type ButtonListener = Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

#[derive(IntoElement)]
pub struct Button {
    id: SharedString,
    label: SharedString,
    kind: ButtonKind,
    focus_handle: FocusHandle,
    disabled: bool,
    on_click: Option<ButtonListener>,
}

impl Button {
    pub fn new(
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        focus_handle: FocusHandle,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: ButtonKind::Secondary,
            focus_handle,
            disabled: false,
            on_click: None,
        }
    }

    pub fn kind(mut self, kind: ButtonKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn on_click(
        mut self,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Rc::new(listener));
        self
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn label(&self) -> &SharedString {
        &self.label
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            label,
            kind,
            focus_handle,
            disabled,
            on_click,
        } = self;
        let focus_for_mouse = focus_handle.clone();
        let (background, foreground, border) = match kind {
            ButtonKind::Primary => (0x3d6fd8, 0xffffff, 0x3d6fd8),
            ButtonKind::Secondary => (0x2d333b, 0xd8dde4, 0x4b525c),
            ButtonKind::Danger => (0xb04444, 0xffffff, 0xb04444),
            ButtonKind::Ghost => (0x1f2329, 0xb8c0ca, 0x3b414a),
        };
        let mut element = div()
            .id(id.clone())
            .debug_selector(move || id.to_string())
            .track_focus(&focus_handle)
            .tab_stop(true)
            .flex()
            .items_center()
            .justify_center()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(rgb(background))
            .text_color(rgb(foreground))
            .border_1()
            .border_color(rgb(border))
            .text_xs()
            .on_mouse_down(MouseButton::Left, move |_, window, _| {
                window.focus(&focus_for_mouse);
            })
            .focus(|style| style.border_color(rgb(0x9bb7ff)));

        if disabled {
            element = element
                .opacity(0.45)
                .cursor_default()
                .child(SharedString::from(label));
        } else {
            element = element.cursor_pointer().hover(|style| {
                style.bg(rgb(match kind {
                    ButtonKind::Primary => 0x4c7ee8,
                    ButtonKind::Secondary => 0x363d46,
                    ButtonKind::Danger => 0xc05252,
                    ButtonKind::Ghost => 0x2a2f36,
                }))
            });
            if let Some(listener) = on_click {
                let key_listener = listener.clone();
                element = element
                    .on_click(move |event, window, cx| {
                        if matches!(event, ClickEvent::Mouse(_)) {
                            listener(event, window, cx);
                        }
                    })
                    .on_key_down(move |event, window, cx| {
                        if (event.keystroke.key == "enter" || event.keystroke.key == "space")
                            && !event.keystroke.modifiers.modified()
                        {
                            key_listener(&ClickEvent::default(), window, cx);
                            cx.stop_propagation();
                        }
                    });
            }
            element = element.child(SharedString::from(label));
        }
        element
    }
}
