//! A numeric stepper with a minimum and maximum.
//!
//! The `−`/`+` buttons and `Up`/`Down` change the value within `[min, max]`.
//! The text field accepts normal input and clamps parsed values into range.
//! The caller supplies the text selector so tests and panels can address it.

use std::rc::Rc;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, IntoElement, MouseButton, Render, SharedString,
    Window, div, prelude::*, px, rgb,
};

pub type StepperListener = Rc<dyn Fn(i64, &mut App) + 'static>;

pub struct Stepper {
    id: SharedString,
    value: i64,
    min: i64,
    max: i64,
    input: Entity<super::TextInput>,
    focus_handle: FocusHandle,
    decrement_handle: FocusHandle,
    increment_handle: FocusHandle,
    syncing: bool,
    input_observer: Option<gpui::Subscription>,
    on_change: Option<StepperListener>,
}

impl Stepper {
    pub fn new(
        id: impl Into<SharedString>,
        input_selector: &'static str,
        initial: i64,
        min: i64,
        max: i64,
        cx: &mut Context<Self>,
    ) -> Self {
        assert!(min <= max, "stepper minimum must not exceed maximum");
        let value = initial.clamp(min, max);
        let input = cx.new(|cx| {
            super::TextInput::with_selector(value.to_string(), "数字", input_selector, cx)
        });
        let mut this = Self {
            id: id.into(),
            value,
            min,
            max,
            input: input.clone(),
            focus_handle: cx.focus_handle(),
            decrement_handle: cx.focus_handle(),
            increment_handle: cx.focus_handle(),
            syncing: false,
            input_observer: None,
            on_change: None,
        };
        this.input_observer = Some(cx.observe(&input, move |this, input, cx| {
            if this.syncing {
                return;
            }
            let text = input.read(cx).value();
            if let Ok(parsed) = text.trim().parse::<i64>() {
                let clamped = parsed.clamp(this.min, this.max);
                if this.value != clamped {
                    this.value = clamped;
                    if let Some(listener) = this.on_change.clone() {
                        listener(clamped, cx);
                    }
                    cx.notify();
                }
                if parsed != clamped {
                    let input = input.clone();
                    let text = clamped.to_string();
                    cx.defer(move |cx| {
                        input.update(cx, |field, cx| field.set_value(text, cx));
                    });
                }
            }
        }));
        this
    }

    pub fn value(&self) -> i64 {
        self.value
    }

    pub fn min(&self) -> i64 {
        self.min
    }

    pub fn max(&self) -> i64 {
        self.max
    }

    pub fn focus_handle(&self) -> FocusHandle {
        self.focus_handle.clone()
    }

    pub fn input_focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle()
    }

    pub fn input_value(&self, cx: &App) -> String {
        self.input.read(cx).value()
    }

    pub fn set_value(&mut self, value: i64, cx: &mut Context<Self>) {
        self.update_value(value, cx);
    }

    pub fn set_on_change(&mut self, listener: impl Fn(i64, &mut App) + 'static) {
        self.on_change = Some(Rc::new(listener));
    }

    fn update_value(&mut self, value: i64, cx: &mut Context<Self>) {
        let clamped = value.clamp(self.min, self.max);
        if self.value == clamped && self.input.read(cx).value() == clamped.to_string() {
            return;
        }
        self.value = clamped;
        self.syncing = true;
        self.input.update(cx, |field, cx| {
            field.set_value(clamped.to_string(), cx);
        });
        self.syncing = false;
        if let Some(listener) = self.on_change.clone() {
            listener(clamped, cx);
        }
        cx.notify();
    }

    fn step(&mut self, delta: i64, cx: &mut Context<Self>) {
        self.update_value(self.value.saturating_add(delta), cx);
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event.keystroke.key.as_str() {
            "up" => {
                self.step(1, cx);
                cx.stop_propagation();
            }
            "down" => {
                self.step(-1, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }
}

impl Render for Stepper {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let id = self.id.clone();
        let disabled_decrement = self.value <= self.min;
        let disabled_increment = self.value >= self.max;
        let mut row = div()
            .id(id.clone())
            .debug_selector({
                let id = id.clone();
                move || id.to_string()
            })
            .track_focus(&self.focus_handle)
            .tab_stop(true)
            .flex()
            .items_center()
            .gap_2()
            .on_key_down(cx.listener(Self::on_key_down));
        row = row.child(
            div()
                .id(SharedString::from(format!("{}-minus", id)))
                .debug_selector({
                    let id = id.clone();
                    move || format!("{id}-minus")
                })
                .track_focus(&self.decrement_handle)
                .tab_stop(true)
                .w(px(26.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .bg(rgb(0x2d333b))
                .border_1()
                .border_color(rgb(0x3b414a))
                .text_xs()
                .cursor_pointer()
                .opacity(if disabled_decrement { 0.4 } else { 1.0 })
                .on_mouse_down(MouseButton::Left, {
                    let focus = self.decrement_handle.clone();
                    move |_, window, _| window.focus(&focus)
                })
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _window, cx| {
                    this.step(-1, cx);
                }))
                .child(SharedString::from("−")),
        );
        row = row.child(self.input.clone());
        row = row.child(
            div()
                .id(SharedString::from(format!("{}-plus", id)))
                .debug_selector({
                    let id = id.clone();
                    move || format!("{id}-plus")
                })
                .track_focus(&self.increment_handle)
                .tab_stop(true)
                .w(px(26.0))
                .h(px(24.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .bg(rgb(0x2d333b))
                .border_1()
                .border_color(rgb(0x3b414a))
                .text_xs()
                .cursor_pointer()
                .opacity(if disabled_increment { 0.4 } else { 1.0 })
                .on_mouse_down(MouseButton::Left, {
                    let focus = self.increment_handle.clone();
                    move |_, window, _| window.focus(&focus)
                })
                .on_click(cx.listener(|this, _: &gpui::ClickEvent, _window, cx| {
                    this.step(1, cx);
                }))
                .child(SharedString::from("+")),
        );
        row
    }
}

impl Focusable for Stepper {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
