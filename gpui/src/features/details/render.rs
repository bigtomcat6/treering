//! Painting for the read-only detail pane. Core results only provide values;
//! every range query below is bounded by the visible uniform list.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    div, prelude::*, px, rgb, uniform_list, AnyElement, ClickEvent, Context, Div, FontWeight,
    IntoElement, MouseButton, MouseDownEvent, SharedString, TextStyle,
};

use crate::graph::{ACCENT, DIM, ERROR, LIST_BG, PANEL_BG, SELECTED_BG, TEXT};

use super::model::{
    change_path, diff_note, file_rows, row_label, short_oid, side_meta, signature_status_key,
    signature_view, split_message, status_letter, ChangeIdentity, ChangeView, DetailView, DiffData,
    DiffNote, FileRow, FileView, SignatureTone,
};
use super::{DetailState, DetailTarget, DetailsPanel, DiffState};
use treering_core::types::ChangeStatus;

const HEADER_HEIGHT: f32 = 34.0;
const FILE_ROW_HEIGHT: f32 = 22.0;
const FILE_LIST_HEIGHT: f32 = 168.0;
const SUMMARY_MAX_HEIGHT: f32 = 250.0;
const DIFF_ROW_HEIGHT: f32 = 18.0;

pub(super) fn render_panel(panel: &mut DetailsPanel, cx: &mut Context<DetailsPanel>) -> AnyElement {
    let mut root = div()
        .id("treering-detail")
        .debug_selector(|| "treering-detail".to_string())
        .w_full()
        .h_full()
        .relative()
        .flex()
        .flex_col()
        .overflow_hidden()
        .bg(rgb(PANEL_BG))
        .text_color(rgb(TEXT));

    let view_token = panel.view_token();
    let selected_label = panel
        .selection
        .as_ref()
        .map(|key| key.target.short_label())
        .unwrap_or_else(|| "no selection".to_string());
    let header_title = panel.header_title();
    let header_selector = format!("detail-title-{header_title}");
    let selected_selector = format!(
        "detail-selected-{}",
        panel
            .selection
            .as_ref()
            .map(|key| key.target.short_label())
            .unwrap_or_else(|| "none".to_string())
    );
    root = root.child(
        div()
            .h(px(HEADER_HEIGHT))
            .w_full()
            .px_3()
            .flex()
            .items_center()
            .justify_between()
            .bg(rgb(LIST_BG))
            .child(
                div()
                    .debug_selector(move || header_selector)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(SharedString::from(header_title)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_xs()
                    .text_color(rgb(DIM))
                    .child(
                        div()
                            .debug_selector(move || selected_selector)
                            .child(SharedString::from(selected_label)),
                    )
                    .child(SharedString::from("read-only")),
            ),
    );

    if panel
        .selection
        .as_ref()
        .is_some_and(|key| matches!(key.target, DetailTarget::Compare { .. }))
    {
        root = root.child(render_compare_controls(panel, cx));
    }

    match &panel.details {
        DetailState::Idle => {
            root = root.child(status_text("detail-empty", "No change selected", DIM));
        }
        DetailState::Waiting => {
            root = root.child(status_text(
                "detail-waiting",
                "Waiting for the current graph page…",
                DIM,
            ));
        }
        DetailState::Loading => {
            root = root.child(status_text(
                "detail-loading",
                "Loading change details…",
                DIM,
            ));
        }
        DetailState::Failed(message) => {
            root = root.child(status_text("detail-failed", message, ERROR));
        }
        DetailState::Ready(view) => {
            root = root.child(render_ready(panel, view.clone(), view_token.clone(), cx));
        }
    }
    if panel
        .selection
        .as_ref()
        .is_some_and(|key| matches!(key.target, DetailTarget::Commit { .. }))
        && panel.file_menu.is_some()
    {
        root = root.child(render_file_menu(panel, &view_token, cx));
    }
    root.into_any_element()
}

fn status_text(selector: &'static str, text: &str, colour: u32) -> Div {
    div()
        .debug_selector(move || selector.to_string())
        .flex_1()
        .min_h_0()
        .p_3()
        .text_xs()
        .text_color(rgb(colour))
        .child(SharedString::from(text.to_string()))
}

fn meta_row(label: &'static str, value: String) -> Div {
    div()
        .flex()
        .flex_row()
        .gap_2()
        .py_0p5()
        .text_xs()
        .child(
            div()
                .w(px(72.0))
                .flex_shrink_0()
                .text_color(rgb(DIM))
                .child(SharedString::from(label)),
        )
        .child(div().flex_1().min_w_0().child(SharedString::from(value)))
}

fn warning_block(warnings: &[treering_core::types::Warning]) -> Div {
    div()
        .debug_selector(|| "detail-warnings".to_string())
        .flex()
        .flex_col()
        .gap_1()
        .py_1()
        .text_xs()
        .text_color(rgb(0xfbbf24))
        .children(warnings.iter().map(|warning| {
            div()
                .debug_selector(|| "detail-warning".to_string())
                .child(SharedString::from(warning.message.clone()))
        }))
}

fn signature_colour(tone: SignatureTone) -> u32 {
    match tone {
        SignatureTone::Good => 0x6ee7b7,
        SignatureTone::Warning => 0xfbbf24,
        SignatureTone::Danger => 0xfb7185,
        SignatureTone::Muted => DIM,
    }
}

fn status_colour(change: &ChangeView) -> u32 {
    if change.untracked {
        return 0xc084fc;
    }
    match &change.status {
        treering_core::types::ChangeStatus::A => 0x6ee7b7,
        treering_core::types::ChangeStatus::M => 0xfbbf24,
        treering_core::types::ChangeStatus::D => 0xfb7185,
        treering_core::types::ChangeStatus::R => ACCENT,
        treering_core::types::ChangeStatus::T => 0xc084fc,
    }
}

fn render_summary(view: &DetailView, view_token: &str) -> impl IntoElement {
    let target_label = view.target.short_label();
    let mut summary = div()
        .id("detail-summary-scroll")
        .debug_selector(|| "detail-summary".to_string())
        .max_h(px(SUMMARY_MAX_HEIGHT))
        .overflow_y_scroll()
        .px_3()
        .py_2()
        .flex()
        .flex_col()
        .text_xs()
        .child(
            div()
                .debug_selector(|| "detail-target".to_string())
                .text_color(rgb(DIM))
                .child(SharedString::from(target_label)),
        );

    if let Some(commit) = &view.commit {
        let (title, body) = split_message(&commit.body);
        let title = if title.trim().is_empty() {
            "(no commit message)".to_string()
        } else {
            title
        };
        let oid = commit.hash.clone();
        let commit_token = view_token.to_string();
        let signature = signature_view(view.signature.as_ref());
        let signature_key = signature_status_key(view.signature.as_ref());
        let signature_description = signature.description.clone();
        let signature_error = view.signature_error.clone();
        let signature_failed = signature_error.is_some();
        let signature_selector = if signature_failed {
            format!("detail-signature-error-{view_token}")
        } else {
            format!("detail-signature-{view_token}-{signature_key}")
        };
        summary = summary.child(
            div()
                .debug_selector(move || format!("detail-commit-{commit_token}-{oid}"))
                .text_sm()
                .font_weight(FontWeight::SEMIBOLD)
                .child(SharedString::from(title)),
        );

        if !body.is_empty() {
            let inline = crate::text::InlineText::parse(&body);
            let link_count = inline
                .spans()
                .iter()
                .filter(|span| span.link.is_some())
                .count();
            let link_selector = format!("detail-body-links-{view_token}-{link_count}");
            summary = summary.child(
                div()
                    .debug_selector(|| "detail-body".to_string())
                    .mt_1()
                    .whitespace_nowrap()
                    .child(
                        div()
                            .debug_selector(move || link_selector)
                            .child(inline.element(
                                SharedString::from(format!("detail-body-{view_token}")),
                                &TextStyle {
                                    color: rgb(TEXT).into(),
                                    font_size: px(12.0).into(),
                                    ..TextStyle::default()
                                },
                            )),
                    ),
            );
        }

        summary = summary
            .child(meta_row(
                "Author",
                format!("{} <{}>", commit.author, commit.email),
            ))
            .child(meta_row("Committer", commit.committer.clone()))
            .child(meta_row("Date", crate::data::format_date(commit.date)))
            .child(meta_row("Hash", commit.hash.clone()))
            .child(meta_row(
                "Parents",
                if commit.parents.is_empty() {
                    "None".to_string()
                } else {
                    commit.parents.join(", ")
                },
            ))
            .child(meta_row("Compare", view.comparison_label()))
            .child(
                div()
                    .debug_selector(move || signature_selector)
                    .flex()
                    .flex_row()
                    .gap_2()
                    .py_0p5()
                    .child(
                        div()
                            .w(px(72.0))
                            .flex_shrink_0()
                            .text_color(rgb(DIM))
                            .child(SharedString::from("Signature")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .text_color(rgb(if signature_failed {
                                0xfb7185
                            } else {
                                signature_colour(signature.tone)
                            }))
                            .child(SharedString::from(if signature_failed {
                                "Unavailable"
                            } else {
                                signature.label
                            }))
                            .child(div().text_color(rgb(DIM)).child(SharedString::from(
                                signature_error.unwrap_or(signature_description),
                            ))),
                    ),
            );
    } else {
        summary = summary
            .child(meta_row("Compare", view.comparison_label()))
            .child(meta_row(
                "Files",
                format!("{} changed file(s)", view.changes.len()),
            ));
    }

    if !view.warnings.is_empty() {
        summary = summary.child(warning_block(&view.warnings));
    }
    summary
}

/// Header controls for the retained comparison. For two commits "Swap"
/// inverts the effective direction; for a commit-to-working-tree range the
/// control is absent because core can only read the commit as the old side,
/// and a label says so instead of offering a click that cannot work.
fn render_compare_controls(panel: &DetailsPanel, cx: &mut Context<DetailsPanel>) -> Div {
    let selector = format!(
        "detail-compare-controls-{}",
        panel
            .selection
            .as_ref()
            .map(|key| match &key.target {
                DetailTarget::Compare { from, to } => format!(
                    "{}-{}",
                    short_oid_for_compare_end(from),
                    short_oid_for_compare_end(to)
                ),
                _ => "none".to_string(),
            })
            .unwrap_or_else(|| "none".to_string())
    );
    let reversible = panel
        .selection
        .as_ref()
        .is_some_and(|key| super::compare_can_reverse(&key.target));
    let hint = if reversible {
        "Showing the left endpoint as old and the right endpoint as new."
    } else {
        "The working tree is always the new side; this comparison cannot be reversed."
    };
    let mut controls = div()
        .debug_selector(move || selector)
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .border_t_1()
        .border_color(rgb(0x2b3037))
        .text_xs();
    if reversible {
        controls = controls.child(
            div()
                .id("detail-compare-swap")
                .debug_selector(|| "detail-compare-swap".to_string())
                .px_2()
                .py_0p5()
                .cursor_pointer()
                .rounded_sm()
                .bg(rgb(0x2b3037))
                .hover(|style| style.bg(rgb(0x343b45)))
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.swap_compare(cx);
                }))
                .child(SharedString::from("Swap")),
        );
    }
    controls
        .child(
            div()
                .id("detail-compare-clear")
                .debug_selector(|| "detail-compare-clear".to_string())
                .px_2()
                .py_0p5()
                .cursor_pointer()
                .rounded_sm()
                .bg(rgb(0x2b3037))
                .hover(|style| style.bg(rgb(0x343b45)))
                .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                    panel.clear_compare(cx);
                }))
                .child(SharedString::from("Clear comparison")),
        )
        .child(div().text_color(rgb(DIM)).child(SharedString::from(hint)))
}

fn short_oid_for_compare_end(end: &treering_core::types::CompareEnd) -> String {
    match end {
        treering_core::types::CompareEnd::Commit { oid } => short_oid(oid).to_string(),
        treering_core::types::CompareEnd::Uncommitted => "worktree".to_string(),
    }
}

fn render_file_header(
    panel: &DetailsPanel,
    view: &DetailView,
    view_token: &str,
    cx: &mut Context<DetailsPanel>,
) -> Div {
    let view_key = match panel.file_view {
        FileView::Tree => "tree",
        FileView::List => "list",
    };
    let view_selector = format!("detail-file-view-{view_token}-{view_key}");
    let compact_selector = format!(
        "detail-compact-folders-{view_token}-{}",
        if panel.compact_folders { "on" } else { "off" }
    );
    div()
        .debug_selector(|| "detail-files".to_string())
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .px_3()
        .py_1()
        .border_t_1()
        .border_color(rgb(0x2b3037))
        .text_xs()
        .child(
            div()
                .debug_selector(move || view_selector)
                .text_color(rgb(DIM))
                .child(SharedString::from(format!(
                    "Files ({})",
                    view.changes.len()
                ))),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    div()
                        .id("detail-compact-toggle")
                        .debug_selector(move || compact_selector)
                        .px_2()
                        .py_0p5()
                        .cursor_pointer()
                        .rounded_sm()
                        .bg(rgb(0x2b3037))
                        .hover(|style| style.bg(rgb(0x343b45)))
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.toggle_compact_folders(cx);
                        }))
                        .child(SharedString::from(if panel.compact_folders {
                            "Compact folders: on"
                        } else {
                            "Compact folders: off"
                        })),
                )
                .child(
                    div()
                        .id("detail-view-toggle")
                        .debug_selector(|| "detail-view-toggle".to_string())
                        .px_2()
                        .py_0p5()
                        .cursor_pointer()
                        .rounded_sm()
                        .bg(rgb(0x2b3037))
                        .hover(|style| style.bg(rgb(0x343b45)))
                        .on_click(cx.listener(|panel, _: &ClickEvent, _, cx| {
                            panel.toggle_file_view(cx);
                        }))
                        .child(SharedString::from(match panel.file_view {
                            FileView::Tree => "Tree",
                            FileView::List => "List",
                        })),
                ),
        )
}

fn render_files(
    panel: &mut DetailsPanel,
    view: Arc<DetailView>,
    view_token: &str,
    cx: &mut Context<DetailsPanel>,
) -> Div {
    let rows = file_rows(
        &view,
        panel.file_view,
        panel.compact_folders,
        &panel.closed_folders,
    );
    if rows.is_empty() {
        return div()
            .debug_selector(|| "detail-files-empty".to_string())
            .px_3()
            .py_2()
            .text_xs()
            .text_color(rgb(DIM))
            .child(SharedString::from(
                "No changed files against the comparison base.",
            ));
    }
    let selected_file = panel.selected_file;
    let action_key = panel.selection.clone();
    let commit_oid = match panel.selection.as_ref().map(|key| &key.target) {
        Some(DetailTarget::Commit { oid }) => Some(oid.clone()),
        _ => None,
    };
    let file_token = view_token.to_string();
    let file_view = match panel.file_view {
        FileView::Tree => "tree",
        FileView::List => "list",
    };
    let count = rows.len();
    let list = uniform_list(
        "detail-files-list",
        count,
        cx.processor(
            move |panel: &mut DetailsPanel, range: Range<usize>, _window, cx| {
                let mut items: Vec<AnyElement> = Vec::new();
                for index in range {
                    let Some(row) = rows.get(index).cloned() else {
                        continue;
                    };
                    match row {
                        FileRow::Folder {
                            key,
                            name,
                            depth,
                            open,
                        } => {
                            let selector_key = format!(
                                "detail-folder-{file_token}-{key}-{}",
                                if open { "open" } else { "closed" }
                            );
                            let click_key = key.clone();
                            items.push(
                                div()
                                    .id(("detail-folder-row", index))
                                    .debug_selector(move || selector_key)
                                    .h(px(FILE_ROW_HEIGHT))
                                    .w_full()
                                    .flex()
                                    .items_center()
                                    .pl(px(6.0 + depth as f32 * 14.0))
                                    .text_xs()
                                    .cursor_pointer()
                                    .hover(|style| style.bg(rgb(0x262b32)))
                                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                        panel.toggle_folder(click_key.clone(), cx);
                                    }))
                                    .child(SharedString::from(format!(
                                        "{} {name}",
                                        if open { "▾" } else { "▸" }
                                    )))
                                    .into_any_element(),
                            );
                        }
                        FileRow::File {
                            index: change_index,
                            name,
                            depth,
                        } => {
                            let Some(change) = view.changes.get(change_index) else {
                                continue;
                            };
                            let status = status_letter(change);
                            let path = change_path(change).to_string();
                            let selector = format!("detail-file-{file_token}-{status}-{path}");
                            let identity = change.identity.clone();
                            let action_key = action_key.clone();
                            let commit_oid = commit_oid.clone();
                            let selected = selected_file == Some(change_index);
                            let label = row_label(change, &name);
                            let label_selector =
                                format!("detail-file-label-{file_token}-{file_view}-{label}");
                            let stats = file_stats(change);
                            let colour = status_colour(change);
                            let context_identity = match &change.identity {
                                ChangeIdentity::Bound {
                                    details_id,
                                    file_id,
                                } => Some((details_id.clone(), file_id.clone())),
                                ChangeIdentity::Native(_) => None,
                            };
                            // A reset needs a commit, the exact bound details/file
                            // identity and a destination side; a deletion has no
                            // revision to restore and must never offer it.
                            let can_reset = change.status != ChangeStatus::D
                                && change.to.is_some()
                                && context_identity.is_some();
                            let context_identity = context_identity.filter(|_| can_reset);
                            let context_path = path.clone();
                            let context_key = action_key.clone();
                            let _ = panel;
                            items.push(
                                div()
                                    .id(("detail-file-row", change_index))
                                    .debug_selector(move || selector)
                                    .h(px(FILE_ROW_HEIGHT))
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .pl(px(6.0 + depth as f32 * 14.0))
                                    .pr_2()
                                    .text_xs()
                                    .cursor_pointer()
                                    .when(selected, |style| style.bg(rgb(SELECTED_BG)))
                                    .hover(|style| style.bg(rgb(0x262b32)))
                                    .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                                        if let Some(key) = action_key.clone() {
                                            panel.select_file(
                                                change_index,
                                                identity.clone(),
                                                key,
                                                cx,
                                            );
                                        }
                                    }))
                                    .on_mouse_down(
                                        MouseButton::Right,
                                        cx.listener(
                                            move |panel: &mut DetailsPanel,
                                                  _: &MouseDownEvent,
                                                  _,
                                                  cx| {
                                                let Some(oid) = commit_oid.clone() else {
                                                    return;
                                                };
                                                let Some((details_id, file_id)) =
                                                    context_identity.clone()
                                                else {
                                                    return;
                                                };
                                                let Some(key) = context_key.clone() else {
                                                    return;
                                                };
                                                panel.open_file_menu(
                                                    oid,
                                                    details_id,
                                                    file_id,
                                                    context_path.clone(),
                                                    key,
                                                    cx,
                                                );
                                                // The row is the menu target; consume the bubble.
                                                cx.stop_propagation();
                                            },
                                        ),
                                    )
                                    .child(
                                        div()
                                            .w(px(12.0))
                                            .flex_shrink_0()
                                            .text_color(rgb(colour))
                                            .child(SharedString::from(status)),
                                    )
                                    .child(
                                        div()
                                            .debug_selector(move || label_selector)
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(SharedString::from(label)),
                                    )
                                    .children(stats)
                                    .into_any_element(),
                            );
                        }
                    }
                }
                items
            },
        ),
    )
    .h(px(FILE_LIST_HEIGHT))
    .w_full();
    div().w_full().child(list)
}

fn file_stats(change: &ChangeView) -> Vec<Div> {
    let mut stats = Vec::new();
    if let Some(additions) = change.additions {
        stats.push(
            div()
                .text_color(rgb(0x6ee7b7))
                .child(SharedString::from(format!("+{additions}"))),
        );
    }
    if let Some(deletions) = change.deletions {
        stats.push(
            div()
                .text_color(rgb(0xfb7185))
                .child(SharedString::from(format!("-{deletions}"))),
        );
    }
    stats
}

fn render_ready(
    panel: &mut DetailsPanel,
    view: Arc<DetailView>,
    view_token: String,
    cx: &mut Context<DetailsPanel>,
) -> Div {
    div()
        .debug_selector(|| "detail-ready".to_string())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .child(render_summary(&view, &view_token))
        .child(render_file_header(panel, &view, &view_token, cx))
        .child(render_files(panel, view.clone(), &view_token, cx))
        .child(render_diff(panel, view, &view_token, cx))
}

fn render_file_menu(
    panel: &mut DetailsPanel,
    view_token: &str,
    cx: &mut Context<DetailsPanel>,
) -> AnyElement {
    let Some(menu) = panel.file_menu.clone() else {
        return div().into_any_element();
    };
    let menu_key = format!("detail-file-menu-{view_token}");
    div()
        .debug_selector(move || menu_key)
        .absolute()
        .inset_0()
        .child(
            div()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|panel: &mut DetailsPanel, _: &MouseDownEvent, _, cx| {
                        panel.close_file_menu(cx);
                    }),
                )
                .into_any_element(),
        )
        .child(
            div()
                .absolute()
                .right_2()
                .top_2()
                .w(px(236.0))
                .bg(rgb(0x23272d))
                .border_1()
                .border_color(rgb(0x3b414a))
                .rounded_md()
                .occlude()
                .child(
                    div()
                        .id("detail-file-menu-item")
                        .debug_selector(|| "detail-file-menu-item".to_string())
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .text_color(rgb(TEXT))
                        .cursor_pointer()
                        .on_click(cx.listener(move |panel, _: &ClickEvent, _, cx| {
                            panel.request_file_reset(cx);
                        }))
                        .child(SharedString::from("Reset file to this revision…"))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .child(SharedString::from(menu.path)),
                        )
                        .into_any_element(),
                )
                .into_any_element(),
        )
        .into_any_element()
}

fn side_row(
    selector: &'static str,
    label: &'static str,
    side: Option<&treering_core::types::FileSide>,
) -> Div {
    let value = match side {
        None => "absent".to_string(),
        Some(side) => format!("{} · {}", side.display_path, side_meta(side)),
    };
    div()
        .debug_selector(move || selector.to_string())
        .flex()
        .flex_row()
        .gap_1()
        .text_xs()
        .text_color(rgb(DIM))
        .child(SharedString::from(label))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(rgb(TEXT))
                .child(SharedString::from(value)),
        )
}

fn render_diff(
    panel: &mut DetailsPanel,
    view: Arc<DetailView>,
    view_token: &str,
    cx: &mut Context<DetailsPanel>,
) -> impl IntoElement {
    let mut section = div()
        .id("detail-diff")
        .debug_selector(|| "detail-diff".to_string())
        .flex_1()
        .min_h_0()
        .flex()
        .flex_col()
        .border_t_1()
        .border_color(rgb(0x2b3037))
        .px_3()
        .py_1()
        .text_xs();
    let Some(file_index) = panel.selected_file else {
        return section.child(status_text(
            "detail-diff-empty",
            "Select a file to view its diff.",
            DIM,
        ));
    };
    let Some(change) = view.changes.get(file_index) else {
        return section.child(status_text(
            "detail-diff-empty",
            "Select a file to view its diff.",
            DIM,
        ));
    };
    let path = change_path(change).to_string();
    let path_selector = format!("detail-diff-file-{view_token}-{path}");
    section = section.child(
        div()
            .debug_selector(move || path_selector)
            .truncate()
            .font_weight(FontWeight::MEDIUM)
            .child(SharedString::from(path.clone())),
    );
    let (state_key, body): (&str, AnyElement) = match &panel.diff {
        DiffState::Idle => (
            "idle",
            status_text("detail-diff-idle", "No diff loaded.", DIM).into_any_element(),
        ),
        DiffState::Loading => (
            "loading",
            status_text("detail-diff-loading", "Loading file diff…", DIM).into_any_element(),
        ),
        DiffState::Failed(message) => (
            "failed",
            status_text("detail-diff-failed", message, ERROR).into_any_element(),
        ),
        DiffState::Ready(diff) => {
            section = section.child(render_diff_header(diff.as_ref()));
            if let Some(note) = diff_note(diff.as_ref()) {
                let key = note.key;
                (key, render_diff_note(&note).into_any_element())
            } else {
                (
                    "text",
                    render_patch(diff.clone(), view_token, cx).into_any_element(),
                )
            }
        }
    };
    let result_selector = format!("detail-diff-result-{view_token}-{path}-{state_key}");
    section.child(
        div()
            .debug_selector(move || result_selector)
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(body),
    )
}

fn render_diff_header(diff: &DiffData) -> Div {
    let mut header = div()
        .py_1()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_color(rgb(DIM))
                .child(SharedString::from(diff.label.clone())),
        )
        .child(side_row(
            "detail-diff-from",
            "Old",
            diff.result.from.as_ref(),
        ))
        .child(side_row("detail-diff-to", "New", diff.result.to.as_ref()));
    if !diff.result.warnings.is_empty() {
        header = header.child(warning_block(&diff.result.warnings));
    }
    header
}

fn render_diff_note(note: &DiffNote) -> Div {
    let key = note.key;
    let text = note.text;
    div()
        .debug_selector(move || format!("detail-diff-note-{key}"))
        .flex_1()
        .min_h_0()
        .py_2()
        .text_color(rgb(DIM))
        .child(SharedString::from(text))
}

fn render_patch(diff: Arc<DiffData>, view_token: &str, cx: &mut Context<DetailsPanel>) -> Div {
    let lines = diff.lines.clone();
    let line_token = view_token.to_string();
    let count = lines.len();
    div()
        .debug_selector(|| "detail-diff-text".to_string())
        .flex_1()
        .min_h_0()
        .child(
            uniform_list(
                "detail-diff-lines",
                count,
                cx.processor(
                    move |_panel: &mut DetailsPanel, range: Range<usize>, _window, _cx| {
                        let mut items: Vec<AnyElement> = Vec::new();
                        for index in range {
                            let Some(line) = lines.get(index).cloned() else {
                                continue;
                            };
                            let (colour, prefix, kind) = match line.kind {
                                super::patch::LineKind::Add => (0x6ee7b7, "+", "add"),
                                super::patch::LineKind::Del => (0xfb7185, "-", "del"),
                                super::patch::LineKind::Hunk => (ACCENT, "", "hunk"),
                                super::patch::LineKind::Context => (TEXT, "", "context"),
                                super::patch::LineKind::NoNewline => (DIM, "", "noNewline"),
                                super::patch::LineKind::Meta => (DIM, "", "meta"),
                            };
                            let text = if prefix.is_empty() {
                                line.text.clone()
                            } else {
                                line.text
                                    .strip_prefix(prefix)
                                    .unwrap_or(&line.text)
                                    .to_string()
                            };
                            let display = format!("{prefix}{text}");
                            let selector =
                                format!("detail-diff-line-{line_token}-{kind}-{display}");
                            let old = line
                                .old_no
                                .map(|number| number.to_string())
                                .unwrap_or_default();
                            let new = line
                                .new_no
                                .map(|number| number.to_string())
                                .unwrap_or_default();
                            items.push(
                                div()
                                    .id(("detail-diff-line", index))
                                    .debug_selector(move || selector)
                                    .h(px(DIFF_ROW_HEIGHT))
                                    .w_full()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .font_family("Menlo")
                                    .text_color(rgb(colour))
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .flex_shrink_0()
                                            .text_color(rgb(DIM))
                                            .child(SharedString::from(old)),
                                    )
                                    .child(
                                        div()
                                            .w(px(34.0))
                                            .flex_shrink_0()
                                            .text_color(rgb(DIM))
                                            .child(SharedString::from(new)),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .truncate()
                                            .child(SharedString::from(display)),
                                    )
                                    .into_any_element(),
                            );
                        }
                        items
                    },
                ),
            )
            .size_full()
            .debug_selector(|| "detail-diff-patch".to_string()),
        )
}
