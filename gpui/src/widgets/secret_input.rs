//! A masked single-line secret field.
//!
//! The widget wraps [`TextInput`] in masked mode, so it keeps the same
//! selection, cursor and IME behavior while painting bullets. [`SecretInput`]
//! deliberately implements `Debug` and `Display` as redacted strings; callers
//! read the value through [`SecretInput::take`] (which zeroes the backing
//! allocation) or [`SecretInput::value`] (an explicit copy).

use std::fmt;

use gpui::{
    App, Context, Entity, FocusHandle, IntoElement, Render, SharedString, Window, prelude::*,
};

use super::TextInput;

pub struct SecretInput {
    inner: Entity<TextInput>,
}

impl SecretInput {
    pub fn new(
        placeholder: impl Into<SharedString>,
        selector: &'static str,
        cx: &mut Context<Self>,
    ) -> Self {
        let inner = cx.new(|cx| TextInput::new_secret("", placeholder, selector, cx));
        Self { inner }
    }

    pub fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.inner.read(cx).focus_handle()
    }

    pub fn value(&self, cx: &App) -> String {
        self.inner.read(cx).value()
    }

    pub fn set_value(&mut self, value: impl AsRef<str>, cx: &mut Context<Self>) {
        self.inner
            .update(cx, |input, cx| input.set_value(value, cx));
    }

    /// Take the cleartext and immediately zero the internal buffer.
    pub fn take(&mut self, cx: &mut Context<Self>) -> String {
        self.inner.update(cx, |input, cx| input.take_secret(cx))
    }

    pub fn buffer_is_zeroed(&self, cx: &App) -> bool {
        self.inner.read(cx).buffer_is_zeroed()
    }

    /// What the field paints. Exposed so callers and tests can verify that the
    /// cleartext is not used for display.
    pub fn display_text(&self, cx: &App) -> String {
        self.inner.read(cx).display_text()
    }
}

impl fmt::Debug for SecretInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretInput(<redacted>)")
    }
}

impl fmt::Display for SecretInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("SecretInput(<redacted>)")
    }
}

impl Render for SecretInput {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.inner.clone()
    }
}
