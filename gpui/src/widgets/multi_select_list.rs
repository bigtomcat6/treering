//! A filterable multi-choice list.
//!
//! The widget owns its filter [`TextInput`] and the selected set. Filtering is
//! case-insensitive substring matching. The list itself is one focus stop;
//! `Up`/`Down` moves the highlight and `Space`/`Enter` toggles the highlighted
//! option when the list owns focus. Clicking an option toggles it and focuses
//! the list.

use std::rc::Rc;

use super::TextInput;
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, Render, SharedString, Window, div,
    prelude::*, px, rgb,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MultiSelectOption {
    pub value: SharedString,
    pub label: SharedString,
}

impl MultiSelectOption {
    pub fn new(value: impl Into<SharedString>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
        }
    }
}

pub type MultiSelectListener = Rc<dyn Fn(Vec<SharedString>, &mut App) + 'static>;

pub struct MultiSelectList {
    id: SharedString,
    options: Vec<MultiSelectOption>,
    selected: Vec<bool>,
    filter: Entity<TextInput>,
    filter_text: String,
    highlighted: usize,
    focus_handle: FocusHandle,
    filter_observer: Option<gpui::Subscription>,
    on_change: Option<MultiSelectListener>,
}

impl MultiSelectList {
    pub fn new(
        id: impl Into<SharedString>,
        filter_selector: &'static str,
        options: Vec<MultiSelectOption>,
        cx: &mut Context<Self>,
    ) -> Self {
        let filter = cx.new(|cx| TextInput::with_selector("", "筛选…", filter_selector, cx));
        let mut this = Self {
            id: id.into(),
            selected: vec![false; options.len()],
            options,
            filter: filter.clone(),
            filter_text: String::new(),
            highlighted: 0,
            focus_handle: cx.focus_handle(),
            filter_observer: None,
            on_change: None,
        };
        this.filter_observer = Some(cx.observe(&filter, move |this, filter, cx| {
            let text = filter.read(cx).value();
            if text != this.filter_text {
                this.filter_text = text;
                this.clamp_highlight();
                cx.notify();
            }
        }));
        this.clamp_highlight();
        this
    }

    pub fn selected(&self) -> Vec<SharedString> {
        self.options
            .iter()
            .zip(self.selected.iter())
            .filter_map(|(option, selected)| selected.then_some(option.value.clone()))
            .collect()
    }

    pub fn is_selected(&self, value: &str) -> bool {
        self.options
            .iter()
            .zip(self.selected.iter())
            .any(|(option, selected)| *selected && option.value == value)
    }

    pub fn set_selected(
        &mut self,
        values: impl IntoIterator<Item = impl AsRef<str>>,
        cx: &mut Context<Self>,
    ) {
        let wanted: Vec<String> = values
            .into_iter()
            .map(|value| value.as_ref().to_string())
            .collect();
        for (index, option) in self.options.iter().enumerate() {
            self.selected[index] = wanted.iter().any(|value| value == option.value.as_ref());
        }
        cx.notify();
    }

    pub fn filter_text(&self) -> &str {
        &self.filter_text
    }

    pub fn visible_values(&self) -> Vec<SharedString> {
        self.filtered_indices()
            .into_iter()
            .map(|index| self.options[index].value.clone())
            .collect()
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn set_on_change(&mut self, listener: impl Fn(Vec<SharedString>, &mut App) + 'static) {
        self.on_change = Some(Rc::new(listener));
    }

    fn clamp_highlight(&mut self) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            self.highlighted = 0;
        } else if !filtered.contains(&self.highlighted) {
            self.highlighted = filtered[0];
        }
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let filter = self.filter_text.to_lowercase();
        if filter.is_empty() {
            return (0..self.options.len()).collect();
        }
        self.options
            .iter()
            .enumerate()
            .filter(|(_, option)| {
                option.label.to_lowercase().contains(&filter)
                    || option.value.to_lowercase().contains(&filter)
            })
            .map(|(index, _)| index)
            .collect()
    }

    fn toggle_option(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.options.len() {
            return;
        }
        window.focus(&self.focus_handle);
        self.highlighted = index;
        self.selected[index] = !self.selected[index];
        if let Some(listener) = self.on_change.clone() {
            listener(self.selected(), cx);
        }
        cx.notify();
    }

    fn step(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let filtered = self.filtered_indices();
        if filtered.is_empty() {
            return;
        }
        let current_position = filtered.iter().position(|&index| index == self.highlighted);
        let position = current_position.unwrap_or(0);
        let next = if backwards {
            (position + filtered.len() - 1) % filtered.len()
        } else {
            (position + 1) % filtered.len()
        };
        self.highlighted = filtered[next];
        cx.notify();
    }

    fn toggle_highlighted(&mut self, cx: &mut Context<Self>) {
        let filtered = self.filtered_indices();
        let Some(position) = filtered.iter().position(|index| *index == self.highlighted) else {
            return;
        };
        let index = filtered[position];
        self.selected[index] = !self.selected[index];
        if let Some(listener) = self.on_change.clone() {
            listener(self.selected(), cx);
        }
        cx.notify();
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        match event.keystroke.key.as_str() {
            "down" => {
                self.step(false, cx);
                cx.stop_propagation();
            }
            "up" => {
                self.step(true, cx);
                cx.stop_propagation();
            }
            "enter" | "space" => {
                self.toggle_highlighted(cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for MultiSelectList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filtered = self.filtered_indices();
        let id = self.id.clone();
        let mut row = div()
            .id(id.clone())
            .debug_selector({
                let id = id.clone();
                move || id.to_string()
            })
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .flex()
            .flex_col()
            .gap_2()
            .px_2()
            .py_2()
            .rounded_md()
            .bg(rgb(0x24282e))
            .border_1()
            .border_color(rgb(0x3b414a))
            .focus(|style| style.border_color(rgb(0x3d6fd8)))
            .on_key_down(cx.listener(Self::on_key_down));
        row = row.child(self.filter.clone());
        if self.options.is_empty() {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x8d95a0))
                    .child(SharedString::from("没有可用的选项。")),
            );
        } else if filtered.is_empty() {
            row = row.child(
                div()
                    .text_xs()
                    .text_color(rgb(0x8d95a0))
                    .child(SharedString::from("没有匹配的选项。")),
            );
        } else {
            let mut list = div().flex().flex_col().gap_1();
            for &original in &filtered {
                let option = &self.options[original];
                let selected = self.selected.get(original).copied().unwrap_or(false);
                let highlight = original == self.highlighted;
                let mut entry = div()
                    .id(SharedString::from(format!("{id}-option-{original}")))
                    .debug_selector({
                        let id = id.clone();
                        move || format!("{id}-option-{original}")
                    })
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .px_1()
                    .py_1()
                    .rounded_sm()
                    .bg(if highlight {
                        rgb(0x2d333b)
                    } else {
                        rgb(0x24282e)
                    })
                    .border_1()
                    .border_color(rgb(0x3b414a));
                entry = entry.child(
                    div()
                        .w(px(14.0))
                        .h(px(14.0))
                        .border_1()
                        .border_color(rgb(if selected { 0x3d6fd8 } else { 0x6b7683 }))
                        .rounded_sm()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(selected, |element| element.bg(rgb(0x3d6fd8)))
                        .child(if selected {
                            SharedString::from("✓")
                        } else {
                            SharedString::from("")
                        }),
                );
                entry = entry.child(div().text_xs().child(option.label.clone()));
                entry =
                    entry.on_click(cx.listener(move |this, _: &gpui::ClickEvent, window, cx| {
                        this.toggle_option(original, window, cx);
                    }));
                list = list.child(entry);
            }
            row = row.child(list);
        }
        row
    }
}

impl Focusable for MultiSelectList {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
