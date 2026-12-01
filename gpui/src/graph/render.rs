//! Graph painting and row markup. Every range comes from budgeted layout
//! queries; nothing here walks all commits or all graph segments.

use treering_graph::{
    BranchStyle, LayoutBranch, Span, branch_paths, graph_window, visible_rows,
};
use gpui::{
    ClickEvent, ContentMask, Context, Div, Hsla, MouseButton, MouseDownEvent, PathBuilder, Point,
    SharedString, canvas, div, point, prelude::*, px, quad, rgb, size,
};

use super::{
    ACCENT, DIM, EDGE_CAP, FOOTER_HEIGHT, GRID, HEADER_HEIGHT, LANE_COLOURS, LIST_BG,
    MAX_VISIBLE_LANES, NODE_SIZE, OVERSCAN, PANEL_BG, ROW_CAP, ROW_HEIGHT, ROW_STEP, RenderReport,
    SELECTED_BG,
};
use crate::app_state::GraphDisplay;
use crate::data::{RefKind, RepoGraph};
use crate::view::WINDOW_TITLE;

pub(super) fn header_view(subtitle: &str, path: &str, ready: bool) -> Div {
    div()
        .h(px(HEADER_HEIGHT))
        .w_full()
        .px_4()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .bg(rgb(PANEL_BG))
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_lg()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(WINDOW_TITLE),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(if ready { rgb(ACCENT) } else { rgb(DIM) })
                        .child(SharedString::from(subtitle.to_string())),
                ),
        )
        .child(
            div()
                .max_w(px(520.0))
                .truncate()
                .text_xs()
                .text_color(rgb(DIM))
                .child(SharedString::from(path.to_string())),
        )
}

pub(super) fn footer_view(left: &str, right: &str) -> Div {
    div()
        .h(px(FOOTER_HEIGHT))
        .w_full()
        .px_4()
        .flex()
        .items_center()
        .justify_between()
        .bg(rgb(PANEL_BG))
        .text_xs()
        .text_color(rgb(DIM))
        .child(SharedString::from(left.to_string()))
        .child(SharedString::from(right.to_string()))
}

pub(super) fn centered_body(message: String, colour: u32, list_height: f32) -> Div {
    div()
        .w_full()
        .h(px(list_height))
        .flex()
        .items_center()
        .justify_center()
        .bg(rgb(LIST_BG))
        .child(
            div()
                .max_w(px(900.0))
                .px_6()
                .text_sm()
                .text_color(rgb(colour))
                .child(SharedString::from(message)),
        )
}

fn graph_width(lanes: usize) -> f32 {
    let visible = lanes.clamp(1, MAX_VISIBLE_LANES) as f32;
    24.0 + (visible - 1.0) * ROW_STEP
}

fn lane_colour(colour: usize) -> Hsla {
    rgb(LANE_COLOURS[colour % LANE_COLOURS.len()]).into()
}

pub(super) fn render_ready(
    graph: &RepoGraph,
    offset: f32,
    selected: usize,
    frame: u64,
    list_height: f32,
    display: GraphDisplay,
    graph_revision: u64,
    cx: &mut Context<super::GraphView>,
) -> (gpui::AnyElement, RenderReport) {
    let total = graph.commits.len();
    let span = visible_rows(
        offset as f64,
        list_height as f64,
        total,
        ROW_HEIGHT as f64,
        None,
        OVERSCAN,
    );
    let first = span.first.min(total);
    let last = span.last.min(total).min(first + ROW_CAP);
    let visible_lanes = graph.lanes.clamp(1, MAX_VISIBLE_LANES);
    let gutter = graph_width(graph.lanes);

    let project =
        move |row: usize| row as f64 * ROW_HEIGHT as f64 - offset as f64 + GRID.offset_y;
    let visible_branches: Vec<LayoutBranch> = graph_window(
        &graph.layout,
        Span::new(first, last),
        Span::new(0, visible_lanes),
    );
    let mut paths: Vec<(String, Hsla)> = Vec::new();
    'branches: for branch in &visible_branches {
        for path in branch_paths(branch, GRID, BranchStyle::Rounded, Some(&project)) {
            if paths.len() >= EDGE_CAP {
                break 'branches;
            }
            paths.push((path.d, lane_colour(branch.colour)));
        }
    }
    let mut nodes: Vec<(f32, f32, Hsla)> = Vec::new();
    for row in first..last {
        if let Some(vertex) = graph.layout.vertices.get(row) {
            if vertex.x < visible_lanes {
                let x = vertex.x as f32 * ROW_STEP + GRID.offset_x as f32;
                let y = row as f32 * ROW_HEIGHT - offset + ROW_HEIGHT / 2.0;
                nodes.push((x, y, lane_colour(vertex.colour)));
            }
        }
    }
    let edge_paths = paths.len();
    let node_dots = nodes.len();

    let mut list = div()
        .id("treering-list")
        .debug_selector(|| "treering-list".to_string())
        .relative()
        .w_full()
        .h(px(list_height))
        .overflow_hidden()
        .bg(rgb(LIST_BG));
    let mut row_texts = Vec::with_capacity(last.saturating_sub(first));

    for row_index in first..last {
        let row = &graph.commits[row_index];
        let top = row_index as f32 * ROW_HEIGHT - offset;
        let selected_here = row_index == selected;
        let row_oid = row.hash.clone();
        let mut row_div = div()
            .id(("treering-row", row_index))
            .debug_selector(move || format!("treering-row-{row_index}"))
            .absolute()
            .left_0()
            .top(px(top))
            .w_full()
            .h(px(ROW_HEIGHT))
            .flex()
            .items_center()
            .on_click(cx.listener(
                move |this: &mut super::GraphView, _: &ClickEvent, window, cx| {
                    this.focus.focus(window);
                    // The row index belongs to the frame this hook was drawn in.
                    this.select_index(graph_revision, row_index, cx);
                },
            ))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this: &mut super::GraphView, event: &MouseDownEvent, _, cx| {
                    this.emit_context(row_oid.clone(), None, graph_revision, event.position, cx);
                }),
            );

        if selected_here {
            row_div = row_div.child(
                div()
                    .absolute()
                    .left(px(gutter))
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .bg(rgb(SELECTED_BG)),
            );
        }

        row_div = row_div.child(div().w(px(gutter)).flex_shrink_0());
        let mut plain = String::new();

        if !row.refs.is_empty() {
            let shown = row.refs.len().min(4);
            for (badge_index, label) in row.refs.iter().take(shown).enumerate() {
                let text = match label.kind {
                    RefKind::Head => "HEAD".to_string(),
                    RefKind::Branch => label.name.clone(),
                    RefKind::Remote => label.name.clone(),
                    RefKind::Tag => format!("tag:{}", label.name),
                };
                plain.push_str(&text);
                plain.push(' ');
                row_div = row_div.child(ref_badge(
                    &text,
                    &label.kind,
                    label.raw_name.clone(),
                    row_index,
                    badge_index,
                    row.hash.clone(),
                    graph_revision,
                    cx,
                ));
            }
            if row.refs.len() > shown {
                let more = format!("+{}", row.refs.len() - shown);
                plain.push_str(&more);
                plain.push(' ');
                row_div = row_div.child(
                    div()
                        .text_xs()
                        .text_color(rgb(DIM))
                        .mr_2()
                        .child(SharedString::from(more)),
                );
            }
        }

        let subject = if row.subject.trim().is_empty() {
            "(no subject)".to_string()
        } else {
            row.subject.trim().to_string()
        };
        row_div = row_div.child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .child(SharedString::from(subject.clone())),
        );

        let author = row.author.trim().to_string();
        if display.show_author {
            row_div = row_div.child(
                div()
                    .w(px(150.0))
                    .flex_shrink_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(DIM))
                    .child(SharedString::from(author.clone())),
            );
        }
        let date = (display.format_date)(row.date);
        if display.show_date {
            row_div = row_div.child(
                div()
                    .w(px(118.0))
                    .flex_shrink_0()
                    .truncate()
                    .text_xs()
                    .text_color(rgb(DIM))
                    .child(SharedString::from(date.clone())),
            );
        }

        plain.push_str(&subject);
        if display.show_author {
            plain.push_str("  ");
            plain.push_str(&author);
        }
        if display.show_date {
            plain.push_str("  ");
            plain.push_str(&date);
        }
        row_texts.push(plain);
        list = list.child(row_div);
    }

    let canvas = canvas(
        move |bounds, _, _| bounds,
        move |bounds, _, window, _| {
            // A crossing step can end on a lane outside the visible gutter.
            // Clip all graph paint to the gutter rectangle so it can never
            // overdraw the subject/refs columns.
            let mask = ContentMask { bounds };
            window.with_content_mask(Some(mask), |window| {
                for (d, colour) in &paths {
                    if let Some(path) = parse_svg_path(d, bounds.origin) {
                        window.paint_path(path, *colour);
                    }
                }
                for (x, y, colour) in &nodes {
                    let origin = point(bounds.origin.x + px(*x), bounds.origin.y + px(*y));
                    let node_bounds = gpui::Bounds {
                        origin: point(
                            origin.x - px(NODE_SIZE / 2.0),
                            origin.y - px(NODE_SIZE / 2.0),
                        ),
                        size: size(px(NODE_SIZE), px(NODE_SIZE)),
                    };
                    window.paint_quad(quad(
                        node_bounds,
                        px(NODE_SIZE / 2.0),
                        *colour,
                        px(0.0),
                        rgb(0x000000),
                        Default::default(),
                    ));
                }
            });
        },
    )
    .absolute()
    .left_0()
    .top_0()
    .w(px(gutter))
    .h(px(list_height));

    // Paint the gutter above row backgrounds but below text; the canvas has no
    // input handlers, so row clicks still reach the row elements.
    list = list.child(canvas);

    let report = RenderReport {
        frame,
        total_rows: total,
        first,
        last,
        rows: last.saturating_sub(first),
        offset,
        selected,
        row_texts,
        edge_paths,
        node_dots,
    };

    (list.into_any_element(), report)
}

#[allow(clippy::too_many_arguments)]
fn ref_badge(
    text: &str,
    kind: &RefKind,
    raw_name: Option<Vec<u8>>,
    row_index: usize,
    badge_index: usize,
    commit_oid: String,
    graph_revision: u64,
    cx: &mut Context<super::GraphView>,
) -> Div {
    let (background, foreground) = match kind {
        RefKind::Head => (0x14532d, 0x86efac),
        RefKind::Branch => (0x1e3a5f, 0x93c5fd),
        RefKind::Remote => (0x374151, 0xd1d5db),
        RefKind::Tag => (0x4a3a12, 0xfcd34d),
    };
    div()
        .flex()
        .items_center()
        .h(px(16.0))
        .px_1()
        .mr_1()
        .rounded_sm()
        .bg(rgb(background))
        .text_color(rgb(foreground))
        .text_xs()
        .max_w(px(190.0))
        .truncate()
        .debug_selector(move || format!("treering-ref-{row_index}-{badge_index}"))
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this: &mut super::GraphView, event: &MouseDownEvent, _, cx| {
                this.emit_context(
                    commit_oid.clone(),
                    raw_name.clone(),
                    graph_revision,
                    event.position,
                    cx,
                );
                // The row has its own right-mouse hook at the commit level.
                // A badge target is the leaf identity, so consume the bubble.
                cx.stop_propagation();
            }),
        )
        .child(SharedString::from(text.to_string()))
}

fn parse_svg_path(d: &str, origin: Point<gpui::Pixels>) -> Option<gpui::Path<gpui::Pixels>> {
    let bytes = d.as_bytes();
    let mut builder = PathBuilder::stroke(px(2.0));
    let mut index = 0usize;
    let mut command = 0u8;
    while index < bytes.len() {
        while index < bytes.len()
            && (bytes[index] == b' ' || bytes[index] == b',' || bytes[index] == b'\n')
        {
            index += 1;
        }
        if index >= bytes.len() {
            break;
        }
        if bytes[index].is_ascii_alphabetic() {
            command = bytes[index];
            index += 1;
        }
        let pairs = match command {
            b'M' | b'L' => 1,
            b'C' => 3,
            _ => return None,
        };
        let mut values = [0f32; 6];
        for value in values.iter_mut().take(pairs * 2) {
            *value = read_number(bytes, &mut index)?;
        }
        let at = |slot: usize| {
            point(
                origin.x + px(values[slot * 2]),
                origin.y + px(values[slot * 2 + 1]),
            )
        };
        match command {
            b'M' => builder.move_to(at(0)),
            b'L' => builder.line_to(at(0)),
            b'C' => builder.cubic_bezier_to(at(2), at(0), at(1)),
            _ => return None,
        }
    }
    builder.build().ok()
}

fn read_number(bytes: &[u8], index: &mut usize) -> Option<f32> {
    while *index < bytes.len()
        && (bytes[*index] == b' '
            || bytes[*index] == b','
            || bytes[*index] == b'\n'
            || bytes[*index] == b'\t')
    {
        *index += 1;
    }
    let start = *index;
    if *index < bytes.len() && (bytes[*index] == b'-' || bytes[*index] == b'+') {
        *index += 1;
    }
    while *index < bytes.len()
        && (bytes[*index].is_ascii_digit() || bytes[*index] == b'.')
    {
        *index += 1;
    }
    if start == *index {
        return None;
    }
    std::str::from_utf8(&bytes[start..*index]).ok()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use treering_graph::{
        LayoutCommit, LayoutPoint, LayoutSegment, build_graph_layout,
    };

    #[test]
    fn generated_rounded_paths_parse_for_paint() {
        let path = parse_svg_path(
            "M0,0L0,12.0C0,19.2 16.0,4.8 16.0,12.0",
            point(px(10.0), px(20.0)),
        );
        assert!(path.is_some());
        assert!(
            parse_svg_path("nope", point(px(0.0), px(0.0))).is_none(),
            "unknown commands must be rejected instead of painting garbage"
        );
    }

    #[test]
    fn crossing_step_can_exceed_gutter_so_paint_is_clipped() {
        let branch = LayoutBranch {
            colour: 0,
            segments: vec![LayoutSegment::Step {
                p1: LayoutPoint { x: 1, y: 0 },
                p2: LayoutPoint { x: 30, y: 10 },
                locked_first: false,
                committed: true,
            }],
        };
        let paths = branch_paths(&branch, GRID, BranchStyle::Rounded, None);
        assert_eq!(paths.len(), 1);
        assert!(
            paths[0].d.contains("492"),
            "far-lane path should reach x=30*16+12: {}",
            paths[0].d
        );
        assert!(
            graph_width(MAX_VISIBLE_LANES) < 492.0,
            "the gutter mask is required for legs ending outside the visible lanes"
        );
    }

    #[test]
    fn linear_history_still_has_visible_edges() {
        let commits: Vec<LayoutCommit> = (0..20)
            .map(|row| LayoutCommit {
                hash: format!("c{row}"),
                parent_hashes: if row + 1 < 20 {
                    vec![format!("c{}", row + 1)]
                } else {
                    Vec::new()
                },
            })
            .collect();
        let layout = build_graph_layout(&commits, Some("c0"));
        let branches = graph_window(
            &layout,
            Span::new(0, commits.len()),
            Span::new(0, layout.lanes.max(1)),
        );
        assert!(!branches.is_empty(), "linear history must expose a lane");
        let paths = branch_paths(&branches[0], GRID, BranchStyle::Rounded, None);
        assert!(
            paths.iter().any(|path| path.d.contains('L')),
            "linear history must paint a vertical edge, got {:?}",
            paths.iter().map(|path| &path.d).collect::<Vec<_>>()
        );
    }

    #[test]
    fn gutter_width_tracks_lanes_up_to_the_cap() {
        assert_eq!(graph_width(0), 24.0);
        assert!(graph_width(3) < graph_width(4));
        assert_eq!(
            graph_width(MAX_VISIBLE_LANES),
            graph_width(MAX_VISIBLE_LANES + 20)
        );
    }
}
