//! Painting for the preferences overlay.
//!
//! Every interactive row is a shared T2 widget entity; the panel owns the
//! confirmed preferences snapshot and the widgets are reconciled against it.
//! Read-only windows render the same values as text, with no controls and no
//! restore actions, and explain why saving is refused.

use gpui::{
    AnyElement, Context, Div, IntoElement, KeyDownEvent, MouseButton, SharedString, div,
    prelude::*, px, rgb, rgba,
};

use super::model::{BoolField, ChoiceField, IntField, Section};
use super::panel::{
    DIM, ERROR, PANEL_BG, PANEL_BORDER, PreferencesPanel, TEXT, FailureDisposition,
};
use crate::widgets::{Banner, BannerTone, Button, ButtonKind, Checkbox, Select, Stepper};

const PANEL_WIDTH: f32 = 780.0;
const PANEL_HEIGHT: f32 = 620.0;
const SIDEBAR_WIDTH: f32 = 190.0;
const HEADER_HEIGHT: f32 = 46.0;

pub(super) fn render_panel(
    panel: &mut PreferencesPanel,
    cx: &mut Context<PreferencesPanel>,
) -> AnyElement {
    let focus = panel.focus_handle();
    let mut root = div()
        .id("preferences-overlay")
        .debug_selector(|| "preferences-overlay".to_string())
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .bg(rgba(0x00000099))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation());

    let mut card = div()
        .id("preferences-panel")
        .debug_selector(|| "preferences-panel".to_string())
        .w(px(PANEL_WIDTH))
        .h(px(PANEL_HEIGHT))
        .flex()
        .flex_row()
        .overflow_hidden()
        .rounded_lg()
        .border_1()
        .border_color(rgb(PANEL_BORDER))
        .bg(rgb(PANEL_BG))
        .text_color(rgb(TEXT))
        .text_sm()
        .key_context("PreferencesModal")
        .track_focus(&focus)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_key_down(cx.listener(|panel, event: &KeyDownEvent, window, cx| {
            if panel.key_down(event, window, cx) {
                cx.stop_propagation();
            }
        }));

    card = card.child(render_sidebar(panel, cx));
    card = card.child(render_body(panel, cx));
    root = root.child(card);

    if let Some(confirm) = &panel.controls.confirm {
        if confirm.read(cx).is_open() {
            root = root.child(confirm.clone());
        }
    }
    root.into_any_element()
}

fn render_sidebar(
    panel: &mut PreferencesPanel,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let mut sidebar = div()
        .id("preferences-sidebar")
        .debug_selector(|| "preferences-sidebar".to_string())
        .w(px(SIDEBAR_WIDTH))
        .h_full()
        .flex_shrink_0()
        .flex()
        .flex_col()
        .gap_1()
        .p_3()
        .border_r_1()
        .border_color(rgb(PANEL_BORDER))
        .bg(rgb(0x24282e));
    sidebar = sidebar.child(
        div()
            .px_2()
            .pb_2()
            .text_base()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(SharedString::from("Preferences")),
    );
    let nav = panel.controls.nav.clone();
    for (section, focus) in nav {
        let selected = panel.section == section;
        sidebar = sidebar.child(
            div().w_full().child(
                Button::new(
                    format!("preferences-nav-{}", section.key()),
                    section.label(),
                    focus,
                )
                .kind(if selected {
                    ButtonKind::Primary
                } else {
                    ButtonKind::Ghost
                })
                .on_click(cx.listener(move |panel, _, window, cx| {
                    panel.select_section(section, window, cx);
                })),
            ),
        );
    }
    sidebar.child(div().flex_1()).child(
        div().w_full().child(
            Button::new("preferences-close", "Close", panel.controls.close.clone())
                .kind(ButtonKind::Secondary)
                .on_click(cx.listener(|panel, _, window, cx| panel.close(window, cx))),
        ),
    )
}

fn render_body(
    panel: &mut PreferencesPanel,
    cx: &mut Context<PreferencesPanel>,
) -> impl IntoElement {
    let mut body = div()
        .id("preferences-body")
        .debug_selector(|| "preferences-body".to_string())
        .flex()
        .flex_1()
        .min_w_0()
        .h_full()
        .flex_col();

    let title = panel.section.label();
    body =
        body.child(
            div()
                .h(px(HEADER_HEIGHT))
                .w_full()
                .flex_shrink_0()
                .px_4()
                .flex()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(rgb(PANEL_BORDER))
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(SharedString::from(title)),
                )
                .child(div().text_xs().text_color(rgb(DIM)).child(
                    match panel.read_only_reason() {
                        Some(_) => SharedString::from("read-only"),
                        None => SharedString::from("changes save immediately"),
                    },
                )),
        );

    if let Some(reason) = panel.read_only_reason() {
        body = body.child(
            div().p_3().child(
                Banner::new(
                    "preferences-read-only",
                    BannerTone::Info,
                    reason.to_string(),
                )
                .title("Read-only preferences"),
            ),
        );
    }

    for error in &panel.errors {
        let field = error.field.label();
        // A pre-commit failure left the store untouched; a post-rename
        // failure already replaced the file and only power-loss durability is
        // unconfirmed. They must never read as the same outcome.
        let (title, tone, state) = match error.disposition {
            FailureDisposition::NotSaved => (
                "Preference not saved",
                BannerTone::Error,
                "not-saved",
            ),
            FailureDisposition::ReplacedDurabilityUnconfirmed => (
                "Preference file replaced; durability unconfirmed",
                BannerTone::Warning,
                "replaced",
            ),
        };
        body = body.child(
            div().px_3().pt_2().child(
                div()
                    .debug_selector({
                        let field = field.clone();
                        move || format!("preferences-field-error-{field}")
                    })
                    .child(
                        div()
                            .debug_selector({
                                let field = field.clone();
                                move || format!("preferences-error-state-{state}-{field}")
                            })
                            .child(
                                Banner::new(
                                    format!("preferences-error-{}", field),
                                    tone,
                                    format!("{field}: {}", error.message),
                                )
                                .title(title),
                            ),
                    ),
            ),
        );
    }

    if panel.section == Section::About {
        body = body.child(render_about(panel));
    } else if panel.read_only_reason().is_some() {
        body = body.child(render_read_only(panel));
    } else {
        body = body.child(render_editable(panel, cx));
    }
    body
}

fn render_editable(panel: &mut PreferencesPanel, cx: &mut Context<PreferencesPanel>) -> AnyElement {
    let mut content = div()
        .id("preferences-content")
        .debug_selector(|| "preferences-content".to_string())
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_4()
        .flex()
        .flex_col()
        .gap_3();

    for (field, checkbox) in &panel.controls.bools {
        if field.section() == panel.section {
            content = content.child(bool_row(*field, checkbox));
        }
    }
    for (field, select) in &panel.controls.choices {
        if field.section() == panel.section {
            content = content.child(choice_row(*field, select));
        }
    }
    for (field, stepper) in &panel.controls.ints {
        if field.section() == panel.section {
            content = content.child(int_row(*field, stepper));
        }
    }

    if panel.section.has_defaults() {
        let focus = panel
            .controls
            .restore
            .iter()
            .find(|(section, _)| *section == panel.section)
            .map(|(_, focus)| focus.clone())
            .unwrap_or_else(|| cx.focus_handle());
        let section = panel.section;
        content = content.child(
            div()
                .mt_2()
                .pt_3()
                .border_t_1()
                .border_color(rgb(PANEL_BORDER))
                .child(
                    Button::new(
                        format!("preferences-restore-{}", section.key()),
                        "Restore defaults",
                        focus,
                    )
                    .kind(ButtonKind::Danger)
                    .on_click(cx.listener(move |panel, _, _, cx| {
                        panel.request_restore(section, cx);
                    })),
                ),
        );
    }
    content.into_any_element()
}

fn bool_row(field: BoolField, checkbox: &gpui::Entity<Checkbox>) -> Div {
    div()
        .debug_selector({
            let key = field.key();
            move || format!("preferences-row-{key}")
        })
        .flex()
        .items_center()
        .justify_between()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(TEXT))
                .child(SharedString::from(field.label())),
        )
        .child(checkbox.clone())
}

fn choice_row(field: ChoiceField, select: &gpui::Entity<Select>) -> Div {
    div()
        .debug_selector({
            let key = field.key();
            move || format!("preferences-row-{key}")
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(TEXT))
                .child(SharedString::from(field.label())),
        )
        .child(select.clone())
}

fn int_row(field: IntField, stepper: &gpui::Entity<Stepper>) -> Div {
    div()
        .debug_selector({
            let key = field.key();
            move || format!("preferences-row-{key}")
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(TEXT))
                .child(SharedString::from(field.label())),
        )
        .child(stepper.clone())
}

fn render_read_only(panel: &mut PreferencesPanel) -> AnyElement {
    let mut content = div()
        .id("preferences-content")
        .debug_selector(|| "preferences-content".to_string())
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_4()
        .flex()
        .flex_col()
        .gap_2();

    for field in BoolField::ALL {
        if field.section() == panel.section {
            content = content.child(read_only_row(
                field.label(),
                if field.value(&panel.confirmed) {
                    "On"
                } else {
                    "Off"
                },
                field.key(),
            ));
        }
    }
    for field in ChoiceField::ALL {
        if field.section() == panel.section {
            let value = field.value(&panel.confirmed);
            content = content.child(read_only_row(
                field.label(),
                &choice_label(field, &value),
                field.key(),
            ));
        }
    }
    for field in IntField::ALL {
        if field.section() == panel.section {
            content = content.child(read_only_row(
                field.label(),
                &field.value(&panel.confirmed).to_string(),
                field.key(),
            ));
        }
    }
    content.into_any_element()
}

fn read_only_row(label: &'static str, value: &str, key: &'static str) -> Div {
    div()
        .debug_selector(move || format!("preferences-readonly-{key}"))
        .flex()
        .justify_between()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(DIM))
                .child(SharedString::from(label)),
        )
        .child(div().text_xs().child(SharedString::from(value.to_string())))
}

fn choice_label(field: ChoiceField, value: &str) -> String {
    field
        .options()
        .into_iter()
        .find(|(candidate, _)| *candidate == value)
        .map(|(_, label)| label.to_string())
        .unwrap_or_else(|| value.to_string())
}

fn render_about(panel: &mut PreferencesPanel) -> AnyElement {
    let info = panel.about_info().clone();
    let mut content = div()
        .id("preferences-content")
        .debug_selector(|| "preferences-content".to_string())
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_4()
        .flex()
        .flex_col()
        .gap_2();

    if panel.about.loading {
        content = content.child(
            div()
                .debug_selector(|| "preferences-about-loading".to_string())
                .text_xs()
                .text_color(rgb(DIM))
                .child(SharedString::from("Loading application information…")),
        );
    }
    content = content
        .child(about_row(
            "Application version",
            "version",
            info.app_version(),
        ))
        .child(about_row("Platform", "platform", info.platform()))
        .child(about_row("Git path", "git-path", info.git_path()))
        .child(about_row("Git version", "git-version", info.git_version()));
    if let Some(error) = info.error {
        content = content.child(
            div()
                .debug_selector(|| "preferences-about-error".to_string())
                .text_xs()
                .text_color(rgb(ERROR))
                .child(SharedString::from(error)),
        );
    }
    content.into_any_element()
}

fn about_row(label: &'static str, key: &'static str, value: &str) -> Div {
    let value = value.to_string();
    div()
        .debug_selector({
            let key = key.to_string();
            let value = value.clone();
            move || format!("preferences-about-{key}-{value}")
        })
        .flex()
        .justify_between()
        .gap_4()
        .py_1()
        .child(
            div()
                .text_xs()
                .text_color(rgb(DIM))
                .child(SharedString::from(label)),
        )
        .child(div().text_xs().child(SharedString::from(value)))
}
