//! A non-interruptive banner with an information, warning or error tone.
//!
//! Optionally includes one dismiss [`Button`]; the caller provides its focus
//! handle and listener so focus stays inside the caller's tab order.

use std::rc::Rc;

use gpui::{
    App, ClickEvent, FocusHandle, IntoElement, MouseButton, RenderOnce, SharedString, Window, div,
    prelude::*, px, rgb,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BannerTone {
    Info,
    Warning,
    Error,
}

#[derive(IntoElement)]
pub struct Banner {
    id: SharedString,
    tone: BannerTone,
    title: Option<SharedString>,
    message: SharedString,
    dismiss_label: Option<SharedString>,
    dismiss_listener: Option<Rc<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
    dismiss_focus: Option<FocusHandle>,
}

impl Banner {
    pub fn new(
        id: impl Into<SharedString>,
        tone: BannerTone,
        message: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            tone,
            title: None,
            message: message.into(),
            dismiss_label: None,
            dismiss_listener: None,
            dismiss_focus: None,
        }
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn dismiss(
        mut self,
        label: impl Into<SharedString>,
        focus_handle: FocusHandle,
        listener: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.dismiss_label = Some(label.into());
        self.dismiss_focus = Some(focus_handle);
        self.dismiss_listener = Some(Rc::new(listener));
        self
    }

    pub fn tone(&self) -> BannerTone {
        self.tone
    }
}

impl RenderOnce for Banner {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let id = self.id.clone();
        let tone = self.tone;
        let title = self.title.clone();
        let message = self.message.clone();
        let accent = match tone {
            BannerTone::Info => rgb(0x9bb7ff),
            BannerTone::Warning => rgb(0xd8b46a),
            BannerTone::Error => rgb(0xe07b7b),
        };
        let background = match tone {
            BannerTone::Info => rgb(0x14243d),
            BannerTone::Warning => rgb(0x2e2312),
            BannerTone::Error => rgb(0x3d1b1b),
        };
        let text_color = match tone {
            BannerTone::Info => rgb(0xd8dde4),
            BannerTone::Warning => rgb(0xe4d8c0),
            BannerTone::Error => rgb(0xf3b9b9),
        };
        let mut row = div()
            .id(id.clone())
            .debug_selector({
                let id = id.clone();
                move || id.to_string()
            })
            .flex()
            .items_start()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(background)
            .border_1()
            .border_color(accent)
            .child(div().w(px(3.0)).rounded_full().bg(accent));
        let mut body = div().flex().flex_col().gap_1().flex_grow();
        if let Some(title) = title {
            body = body.child(div().text_sm().text_color(text_color).child(title));
        }
        body = body.child(div().text_xs().text_color(text_color).child(message));
        row = row.child(body);
        let Some(listener) = self.dismiss_listener.clone() else {
            return row.into_any_element();
        };
        let label = self
            .dismiss_label
            .clone()
            .unwrap_or_else(|| SharedString::from("关闭"));
        let focus = self
            .dismiss_focus
            .as_ref()
            .expect("dismiss focus set")
            .clone();
        row = row.child(
            div()
                .id(SharedString::from(format!("{id}-dismiss")))
                .debug_selector(move || format!("{id}-dismiss"))
                .track_focus(&focus)
                .tab_stop(true)
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(rgb(0x2a3038))
                .border_1()
                .border_color(rgb(0x4b525c))
                .text_xs()
                .text_color(text_color)
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, {
                    let focus = focus.clone();
                    move |_, window, _| window.focus(&focus)
                })
                .on_click({
                    let listener = listener.clone();
                    move |event, window, app| {
                        if matches!(event, ClickEvent::Mouse(_)) {
                            listener(event, window, app);
                        }
                    }
                })
                .on_key_down(move |event, window, app| {
                    if (event.keystroke.key == "enter" || event.keystroke.key == "space")
                        && !event.keystroke.modifiers.modified()
                    {
                        listener(&ClickEvent::default(), window, app);
                        app.stop_propagation();
                    }
                })
                .child(label),
        );
        row.into_any_element()
    }
}
