//! Test-only sample panel used to prove the one-line mount contract and the
//! `AppState` selection observer. It is compiled only for `cfg(test)` and is
//! never a production panel.

use gpui::{
    AnyView, App, Context, Entity, IntoElement, Render, SharedString, Subscription, Window, div,
    prelude::*,
};

use crate::app_state::AppState;

pub(super) struct SamplePanel {
    _state: Entity<AppState>,
    selected_oid: Option<String>,
    _state_observer: Subscription,
}

pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let observer_state = state.clone();
        let _state_observer = cx.observe(&observer_state, |panel: &mut SamplePanel, state, cx| {
            panel.refresh_selection(&state, cx);
        });
        let mut panel = SamplePanel {
            _state: state.clone(),
            selected_oid: None,
            _state_observer,
        };
        panel.refresh_selection(&state, cx);
        panel
    })
    .into()
}

impl SamplePanel {
    fn refresh_selection(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        let selected = state.read_with(cx, |state, _| state.selected_oid().map(str::to_string));
        if selected != self.selected_oid {
            self.selected_oid = selected;
            cx.notify();
        }
    }
}

impl Render for SamplePanel {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let oid = self.selected_oid.clone().unwrap_or_else(|| "none".to_string());
        let text = format!("selected {oid}");
        div()
            .debug_selector(|| "sample-panel".to_string())
            .w_full()
            .h_full()
            .p_2()
            .bg(gpui::rgb(0x20242a))
            .child(
                div()
                    .debug_selector(move || format!("sample-panel-selected-{oid}"))
                    .text_xs()
                    .child(SharedString::from(text)),
            )
    }
}
