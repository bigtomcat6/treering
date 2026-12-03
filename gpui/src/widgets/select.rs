//! A single-choice dropdown.
//!
//! The trigger is one focus stop. `Enter`/`Space` opens the list, `Up`/`Down`
//! moves the highlight, `Enter` selects and closes, and `Escape` closes without
//! changing the value. Clicking an option selects it.

use std::rc::Rc;

use gpui::{
    App, Context, FocusHandle, Focusable, IntoElement, MouseButton, Render, SharedString, Window,
    div, prelude::*, px, rgb,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectOption {
    pub value: SharedString,
    pub label: SharedString,
}

impl SelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

pub type SelectListener = Rc<dyn Fn(&str, &mut App) + 'static>;

pub struct Select {
    id: SharedString,
    placeholder: SharedString,
    options: Vec<SelectOption>,
    selected: Option<usize>,
    highlighted: usize,
    open: bool,
    focus_handle: FocusHandle,
    on_change: Option<SelectListener>,
}

impl Select {
    pub fn new(
        id: impl Into<SharedString>,
        placeholder: impl Into<SharedString>,
        options: Vec<SelectOption>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            placeholder: placeholder.into(),
            options,
            selected: None,
            highlighted: 0,
            open: false,
            focus_handle: cx.focus_handle(),
            on_change: None,
        }
    }

    pub fn selected(&self) -> Option<&str> {
        self.selected
            .and_then(|index| self.options.get(index))
            .map(|option| option.value.as_ref())
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Close the list without changing the selected value. The owning surface
    /// uses this when it stops rendering the row (for example after switching
    /// preference sections), so a hidden dropdown cannot keep swallowing keys.
    pub fn close(&mut self, cx: &mut Context<Self>) {
        if self.open {
            self.open = false;
            cx.notify();
        }
    }

    pub fn set_options(&mut self, options: Vec<SelectOption>, cx: &mut Context<Self>) {
        self.options = options;
        if self
            .selected
            .is_some_and(|index| index >= self.options.len())
        {
            self.selected = None;
        }
        if self.highlighted >= self.options.len() {
            self.highlighted = self.options.len().saturating_sub(1);
        }
        cx.notify();
    }

    pub fn set_selected(&mut self, value: &str, cx: &mut Context<Self>) {
        let index = self.options.iter().position(|option| option.value == value);
        self.selected = index;
        self.highlighted = index.unwrap_or(0);
        cx.notify();
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn set_on_change(&mut self, listener: impl Fn(&str, &mut App) + 'static) {
        self.on_change = Some(Rc::new(listener));
    }

    fn toggle_open(&mut self, cx: &mut Context<Self>) {
        self.open = !self.open;
        if self.open {
            self.highlighted = self
                .selected
                .unwrap_or_else(|| self.highlighted.min(self.options.len().saturating_sub(1)));
        }
        cx.notify();
    }

    fn select_highlighted(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.options.is_empty() {
            return;
        }
        let index = self.highlighted.min(self.options.len() - 1);
        self.selected = Some(index);
        self.open = false;
        if let Some(listener) = self.on_change.clone() {
            listener(self.options[index].value.as_ref(), cx);
        }
        window.focus(&self.focus_handle);
        cx.notify();
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "down" => {
                if self.open {
                    if !self.options.is_empty() {
                        self.highlighted = (self.highlighted + 1) % self.options.len();
                    }
                } else {
                    self.open = true;
                    self.highlighted = self.selected.unwrap_or(0);
                }
                cx.notify();
                cx.stop_propagation();
            }
            "up" => {
                if self.open {
                    if !self.options.is_empty() {
                        self.highlighted =
                            (self.highlighted + self.options.len() - 1) % self.options.len();
                    }
                } else {
                    self.open = true;
                    self.highlighted = self
                        .selected
                        .unwrap_or_else(|| self.options.len().saturating_sub(1));
                }
                cx.notify();
                cx.stop_propagation();
            }
            "enter" | "space" => {
                if self.open {
                    self.select_highlighted(window, cx);
                    cx.stop_propagation();
                }
            }
            "escape" if self.open => {
                self.open = false;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for Select {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let label = self
            .selected
            .and_then(|index| self.options.get(index))
            .map(|option| option.label.clone())
            .unwrap_or_else(|| self.placeholder.clone());
        let label_color = if self.selected.is_some() {
            rgb(0xd8dde4)
        } else {
            rgb(0x8d95a0)
        };
        let mut trigger = div()
            .id(self.id.clone())
            .debug_selector({
                let id = self.id.clone();
                move || id.to_string()
            })
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .relative()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(if self.open { 0x3d6fd8 } else { 0x3b414a }))
            .bg(rgb(0x24282e))
            .text_xs()
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, {
                let focus = self.focus_handle.clone();
                move |_, window, _| window.focus(&focus)
            })
            .on_click(cx.listener(|this, event: &gpui::ClickEvent, _, cx| {
                if matches!(event, gpui::ClickEvent::Mouse(_)) {
                    this.toggle_open(cx);
                }
            }))
            .on_key_down(cx.listener(Self::on_key_down))
            .child(div().text_color(label_color).child(label))
            .child(
                div()
                    .text_color(rgb(0x8d95a0))
                    .child(SharedString::from("▾")),
            );
        if !self.open {
            return trigger;
        }
        let mut list = div()
            .absolute()
            .top(px(30.0))
            .left_0()
            .right_0()
            .flex()
            .flex_col()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(rgb(0x3b414a))
            .bg(rgb(0x23272d))
            .shadow_lg();
        for (index, option) in self.options.iter().enumerate() {
            let idle = if index == self.highlighted {
                0x2d333b
            } else {
                0x23272d
            };
            list = list.child(
                div()
                    .id(SharedString::from(format!("{}-option-{index}", self.id)))
                    .debug_selector({
                        let id = self.id.clone();
                        move || format!("{id}-option-{index}")
                    })
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(idle))
                    .text_xs()
                    .cursor_pointer()
                    .on_mouse_down(MouseButton::Left, {
                        let focus = self.focus_handle.clone();
                        move |_, window, _| window.focus(&focus)
                    })
                    .on_click(
                        cx.listener(move |this, event: &gpui::ClickEvent, window, cx| {
                            if matches!(event, gpui::ClickEvent::Mouse(_)) {
                                this.highlighted = index;
                                this.select_highlighted(window, cx);
                                cx.stop_propagation();
                            }
                        }),
                    )
                    .child(option.label.clone()),
            );
        }
        trigger = trigger.child(list);
        trigger
    }
}

impl Focusable for Select {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
