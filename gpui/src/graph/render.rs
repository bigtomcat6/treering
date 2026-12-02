//! Graph painting and row markup. Every range comes from a budgeted viewport
//! window; nothing here walks all commits or all graph segments.

use treering_graph::SegmentPart;
use gpui::{
    ClickEvent, ContentMask, Context, Div, Hsla, MouseButton, MouseDownEvent, PathBuilder,
    SharedString, canvas, div, point, prelude::*, px, quad, rgb, size,
};

use super::{
    ACCENT, DIM, EDGE_CAP, FOOTER_HEIGHT, GRID_OFFSET_X, HEADER_HEIGHT, LANE_COLOURS, LIST_BG,
    MAX_VISIBLE_LANES, NODE_SIZE, PANEL_BG, ROW_CAP, ROW_HEIGHT, ROW_STEP, RenderReport,
    SELECTED_BG,
};
use crate::app_state::GraphDisplay;
use crate::data::{GraphSegment, RefKind, RepoGraph};
use crate::view::WINDOW_TITLE;

const EDGE_WIDTH: f32 = 2.0;

/// Straight GPUI line for one coalesced segment, in list-local pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ProjectedSegment {
    pub start: (f32, f32),
    pub end: (f32, f32),
}

impl ProjectedSegment {
    fn intersects_viewport(self, width: f32, height: f32) -> bool {
        let ((x0, y0), (x1, y1)) = (self.start, self.end);
        let radius = EDGE_WIDTH / 2.0;
        if width <= 0.0 || height <= 0.0 {
            return false;
        }
        if x0 == x1 {
            return x0 + radius > 0.0
                && x0 - radius < width
                && y1 > 0.0
                && y0 < height
                && y1 > y0;
        }

        // A butt-capped stroke is a rectangle. Test both viewport axes and
        // both stroke axes; viewport axes alone accept corner misses.
        let (x0, y0) = (f64::from(x0), f64::from(y0));
        let (x1, y1) = (f64::from(x1), f64::from(y1));
        let (dx, dy) = (x1 - x0, y1 - y0);
        let length = dx.hypot(dy);
        let (ux, uy) = (dx / length, dy / length);
        let (half_w, half_h) = (f64::from(width) / 2.0, f64::from(height) / 2.0);
        let (cx, cy) = (x0 + dx / 2.0 - half_w, y0 + dy / 2.0 - half_h);
        let radius = f64::from(radius);
        let overlaps = |ax: f64, ay: f64, stroke_extent: f64| {
            (ax * cx + ay * cy).abs() < ax.abs() * half_w + ay.abs() * half_h + stroke_extent
        };
        overlaps(1.0, 0.0, dx.abs() / 2.0 + uy.abs() * radius)
            && overlaps(0.0, 1.0, dy.abs() / 2.0 + ux.abs() * radius)
            && overlaps(ux, uy, length / 2.0)
            && overlaps(-uy, ux, radius)
    }
}

/// Incoming is top-to-centre, Through is top-to-bottom and Outgoing is
/// centre-to-bottom. Only Outgoing can bend; all three paint as one line.
pub(crate) fn project_segment(
    segment: &GraphSegment,
    row: usize,
    offset: f32,
) -> ProjectedSegment {
    let x = |column: usize| GRID_OFFSET_X + column as f32 * ROW_STEP;
    let top = row as f32 * ROW_HEIGHT - offset;
    let centre = top + ROW_HEIGHT / 2.0;
    let bottom = top + ROW_HEIGHT;
    let (start_y, end_y) = match segment.part {
        SegmentPart::Incoming => (top, centre),
        SegmentPart::Through => (top, bottom),
        SegmentPart::Outgoing => (centre, bottom),
    };
    ProjectedSegment {
        start: (x(segment.start_column), start_y),
        end: (x(segment.end_column), end_y),
    }
}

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
    let (first, last) = super::visible_row_span(offset, list_height, total);
    let first = first.min(total);
    let last = last.min(total).min(first + ROW_CAP);
    let visible_lanes = graph.layout.lanes.clamp(1, MAX_VISIBLE_LANES);
    let gutter = graph_width(graph.layout.lanes);

    let mut paths: Vec<(ProjectedSegment, Hsla)> = Vec::new();
    'rows: for row in first..last {
        if let Some(graph_row) = graph.layout.rows.get(row) {
            for segment in &graph_row.segments {
                if paths.len() >= EDGE_CAP {
                    break 'rows;
                }
                let projected = project_segment(segment, row, offset);
                if projected.intersects_viewport(gutter, list_height) {
                    paths.push((projected, lane_colour(segment.color_index)));
                }
            }
        }
    }
    let mut nodes: Vec<(f32, f32, Hsla)> = Vec::new();
    for row in first..last {
        if let Some(graph_row) = graph.layout.rows.get(row) {
            if graph_row.node_column < visible_lanes {
                let x = graph_row.node_column as f32 * ROW_STEP + GRID_OFFSET_X;
                let y = row as f32 * ROW_HEIGHT - offset + ROW_HEIGHT / 2.0;
                nodes.push((x, y, lane_colour(graph_row.node_color)));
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
                for (segment, colour) in &paths {
                    let mut path = PathBuilder::stroke(px(EDGE_WIDTH));
                    path.move_to(point(
                        bounds.origin.x + px(segment.start.0),
                        bounds.origin.y + px(segment.start.1),
                    ));
                    path.line_to(point(
                        bounds.origin.x + px(segment.end.0),
                        bounds.origin.y + px(segment.end.1),
                    ));
                    if let Ok(path) = path.build() {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn segment(part: SegmentPart, start_column: usize, end_column: usize) -> GraphSegment {
        GraphSegment {
            part,
            start_column,
            end_column,
            color_index: 0,
        }
    }

    #[test]
    fn straight_segments_project_incoming_through_and_outgoing() {
        let incoming = project_segment(&segment(SegmentPart::Incoming, 2, 2), 3, 10.0);
        assert_eq!(
            incoming,
            ProjectedSegment {
                start: (GRID_OFFSET_X + 32.0, 62.0),
                end: (GRID_OFFSET_X + 32.0, 74.0),
            }
        );

        let through = project_segment(&segment(SegmentPart::Through, 1, 1), 2, 4.0);
        assert_eq!(
            through,
            ProjectedSegment {
                start: (GRID_OFFSET_X + 16.0, 44.0),
                end: (GRID_OFFSET_X + 16.0, 68.0),
            }
        );

        let outgoing = project_segment(&segment(SegmentPart::Outgoing, 0, 3), 1, 0.0);
        assert_eq!(
            outgoing,
            ProjectedSegment {
                start: (GRID_OFFSET_X, 36.0),
                end: (GRID_OFFSET_X + 48.0, 48.0),
            }
        );
    }

    #[test]
    fn crossing_step_can_exceed_gutter_so_paint_is_clipped() {
        let path = project_segment(&segment(SegmentPart::Outgoing, 1, 30), 0, 0.0);
        assert!(path.end.0 > graph_width(MAX_VISIBLE_LANES));
        assert!(
            graph_width(MAX_VISIBLE_LANES) < GRID_OFFSET_X + 30.0 * ROW_STEP,
            "the gutter mask is required for legs ending outside the visible lanes"
        );
    }

    #[test]
    fn linear_history_still_has_visible_edges() {
        let layout = crate::data::GraphLayout::from_commits(
            (0..20).map(|row| {
                (
                    format!("c{row}"),
                    if row + 1 < 20 {
                        vec![format!("c{}", row + 1)]
                    } else {
                        Vec::new()
                    },
                )
            }),
            false,
        )
        .unwrap();
        assert!(
            layout
                .rows
                .iter()
                .flat_map(|row| &row.segments)
                .any(|segment| segment.part == SegmentPart::Outgoing),
            "linear history must paint a vertical edge"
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
