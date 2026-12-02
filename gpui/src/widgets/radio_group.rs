//! A radio group with arrow-key navigation.
//!
//! The group holds one focus handle. Left/Up selects the previous option and
//! Right/Down selects the next one, wrapping at the ends. A click focuses the
//! group and selects the clicked option.

use std::rc::Rc;

use gpui::{
    App, Context, FocusHandle, Focusable, IntoElement, MouseButton, Render, SharedString, Window,
    div, prelude::*, px, rgb,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RadioOption {
    pub value: SharedString,
    pub label: SharedString,
}

impl RadioOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

pub type RadioListener = Rc<dyn Fn(&str, &mut App) + 'static>;

pub struct RadioGroup {
    id: SharedString,
    options: Vec<RadioOption>,
    selected: Option<usize>,
    focus_handle: FocusHandle,
    on_change: Option<RadioListener>,
}

impl RadioGroup {
    pub fn new(
        id: impl Into<SharedString>,
        options: Vec<RadioOption>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            options,
            selected: None,
            focus_handle: cx.focus_handle(),
            on_change: None,
        }
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected
            .and_then(|index| self.options.get(index))
            .map(|option| option.value.as_ref())
    }

    pub fn set_options(&mut self, options: Vec<RadioOption>, cx: &mut Context<Self>) {
        self.options = options;
        if self
            .selected
            .is_some_and(|index| index >= self.options.len())
        {
            self.selected = None;
        }
        cx.notify();
    }

    pub fn set_selected(&mut self, value: &str, cx: &mut Context<Self>) {
        let index = self.options.iter().position(|option| option.value == value);
        if self.selected == index {
            return;
        }
        self.selected = index;
        if let Some(index) = index {
            if let Some(listener) = self.on_change.clone() {
                listener(self.options[index].value.as_ref(), cx);
            }
        }
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn set_on_change(&mut self, listener: impl Fn(&str, &mut App) + 'static) {
        self.on_change = Some(Rc::new(listener));
    }

    fn select_index(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.is_empty() {
            return;
        }
        window.focus(&self.focus_handle);
        let index = index.min(self.options.len() - 1);
        if self.selected == Some(index) {
            return;
        }
        self.selected = Some(index);
        if let Some(listener) = self.on_change.clone() {
            listener(self.options[index].value.as_ref(), cx);
        }
        cx.notify();
    }

    fn step(&mut self, backwards: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.is_empty() {
            return;
        }
        let current = self.selected.unwrap_or(0);
        let next = if backwards {
            (current + self.options.len() - 1) % self.options.len()
        } else {
            (current + 1) % self.options.len()
        };
        self.select_index(next, window, cx);
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "left" | "up" => {
                self.step(true, window, cx);
                cx.stop_propagation();
            }
            "right" | "down" => {
                self.step(false, window, cx);
                cx.stop_propagation();
            }
            "space" if self.selected.is_none() => {
                self.select_index(0, window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for RadioGroup {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut row = div()
            .id(self.id.clone())
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .flex()
            .flex_wrap()
            .gap_3()
            .px_1()
            .py_1()
            .rounded_sm()
            .focus(|style| style.bg(rgb(0x2a3038)))
            .on_mouse_down(MouseButton::Left, {
                let focus = self.focus_handle.clone();
                move |_, window, _| window.focus(&focus)
            })
            .on_key_down(cx.listener(Self::on_key_down));
        for (index, option) in self.options.iter().enumerate() {
            let selected = self.selected == Some(index);
            let mut entry = div()
                .id(SharedString::from(format!("{}-option-{index}", self.id)))
                .debug_selector({
                    let id = self.id.clone();
                    move || format!("{id}-option-{index}")
                })
                .flex()
                .items_center()
                .gap_2()
                .cursor_pointer();
            if !selected {
                entry =
                    entry.on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                        this.select_index(index, window, cx);
                    }));
            }
            row = row.child(
                entry
                    .child(
                        div()
                            .w(px(12.0))
                            .h(px(12.0))
                            .rounded_full()
                            .border_1()
                            .border_color(rgb(if selected { 0x3d6fd8 } else { 0x6b7683 }))
                            .when(selected, |element| element.bg(rgb(0x3d6fd8))),
                    )
                    .child(div().text_xs().child(option.label.clone())),
            );
        }
        row
    }
}

impl Focusable for RadioGroup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
