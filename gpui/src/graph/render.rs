//! Graph painting and row markup. Every range comes from a budgeted viewport
//! window; nothing here walks all commits or all graph segments.

use gpui::{
    ClickEvent, ContentMask, Context, Div, Hsla, MouseButton, MouseDownEvent, PathBuilder,
    SharedString, StyledText, TextStyle, canvas, div, point, prelude::*, px, quad, rgb, size,
};
use std::collections::HashSet;
use treering_graph::SegmentPart;

use super::rows::{DisplayRow, PagingRow};
use super::{
    ACCENT, Column, ColumnWidths, DIM, EDGE_CAP, FOOTER_HEIGHT, GRID_OFFSET_X, HEADER_HEIGHT,
    LANE_COLOURS, LIST_BG, MAX_VISIBLE_LANES, NODE_SIZE, PANEL_BG, ROW_HEIGHT, ROW_STEP,
    RenderReport, SELECTED_BG,
};
use crate::app_state::{GraphDisplay, RowTarget};
use crate::data::{GraphSegment, RefKind, RepoGraph};
use crate::text::InlineText;
use crate::view::WINDOW_TITLE;

/// Background tint shared by both rows in an active comparison.
const COMPARE_BG: u32 = 0x1e3a5f;
/// Text colour for muted (merge / non-ancestor) commit rows.
const MUTED_TEXT: u32 = 0x6b7280;
/// Paging failure text, matching the load-error tone.
const ERROR_TEXT: u32 = super::ERROR;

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
            return x0 + radius > 0.0 && x0 - radius < width && y1 > 0.0 && y0 < height && y1 > y0;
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
pub(crate) fn project_segment(segment: &GraphSegment, row: usize, offset: f32) -> ProjectedSegment {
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

pub(super) fn header_view(subtitle: &str, path: &str, ready: bool, reserved_right: f32) -> Div {
    div()
        .relative()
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
                .pr(px(reserved_right))
                .truncate()
                .text_xs()
                .text_color(rgb(DIM))
                .child(SharedString::from(path.to_string())),
        )
}

/// The right-aligned Author/Date/Hash column labels. Each divider starts a
/// width drag handled by the graph view; widths live there and are never
/// persisted by this task.
pub(super) fn column_header_strip(
    columns: ColumnWidths,
    cx: &mut Context<super::GraphView>,
) -> Div {
    let cell = |label: &'static str, column: Column, width: f32| {
        let selector = match column {
            Column::Author => "treering-col-author",
            Column::Date => "treering-col-date",
            Column::Hash => "treering-col-hash",
        };
        div()
            .relative()
            .h_full()
            .w(px(width))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_end()
            .pr_1()
            .text_xs()
            .text_color(rgb(DIM))
            .child(SharedString::from(label))
            .child(
                div()
                    .debug_selector(move || selector.to_string())
                    .absolute()
                    .left_0()
                    .top_0()
                    .bottom_0()
                    .w(px(7.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(
                            move |this: &mut super::GraphView, event: &MouseDownEvent, _, cx| {
                                this.on_column_mouse_down(column, event, cx);
                                cx.stop_propagation();
                            },
                        ),
                    ),
            )
    };
    div()
        .absolute()
        .right_0()
        .top_0()
        .h_full()
        .flex()
        .items_center()
        .child(cell("Author", Column::Author, columns.author))
        .child(cell("Date", Column::Date, columns.date))
        .child(cell("Hash", Column::Hash, columns.hash))
}

pub(super) fn column_strip_width(columns: ColumnWidths) -> f32 {
    columns.author + columns.date + columns.hash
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

/// One painted node. Stash rows use a square instead of the commit circle so
/// the shape differs without changing the lane geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
struct PaintedNode {
    x: f32,
    y: f32,
    colour: Hsla,
    square: bool,
    hollow: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct DashedSegment {
    start: (f32, f32),
    end: (f32, f32),
    colour: Hsla,
}

/// Paint geometry for the synthetic uncommitted row inserted above its parent.
#[derive(Clone, Debug, PartialEq)]
struct UncommittedGeometry {
    node: PaintedNode,
    dashed: DashedSegment,
    /// Active lanes that must continue visually across the inserted row. Without
    /// them the synthetic row cuts every edge that passes through this span.
    carried: Vec<(ProjectedSegment, Hsla)>,
}

/// Build the uncommitted row's node, dashed parent edge and carried lane lines.
/// The dashed edge ends exactly where the parent node's own incoming edge
/// begins (the parent centre minus one node radius), so the connection is
/// geometrically continuous instead of stopping at a row boundary.
///
/// Carried lanes include every non-outgoing segment that crosses this span,
/// including the parent column's own through/incoming leg when it exists. This
/// keeps stash-to-HEAD (or any other solid edge on the parent column) visually
/// continuous through the inserted dirty row, independent of the dashed
/// connector that links the uncommitted node to its parent.
fn uncommitted_geometry(
    rows: &[DisplayRow],
    graph: &RepoGraph,
    row_index: usize,
    offset: f32,
) -> UncommittedGeometry {
    let parent = rows
        .get(row_index + 1)
        .and_then(|next| next.commit_index())
        .and_then(|index| graph.layout.rows.get(index));
    let parent_column = parent.map_or(0, |row| row.node_column);
    let top = row_index as f32 * ROW_HEIGHT - offset;
    let centre = top + ROW_HEIGHT / 2.0;
    let x = parent_column as f32 * ROW_STEP + GRID_OFFSET_X;
    let colour = lane_colour(0);
    let node = PaintedNode {
        x,
        y: centre,
        colour,
        square: false,
        hollow: true,
    };
    let parent_centre = (row_index + 1) as f32 * ROW_HEIGHT - offset + ROW_HEIGHT / 2.0;
    let dashed = DashedSegment {
        start: (x, centre + NODE_SIZE / 2.0),
        end: (x, parent_centre - NODE_SIZE / 2.0),
        colour,
    };
    let mut seen = HashSet::new();
    let carried = parent
        .into_iter()
        .flat_map(|parent| &parent.segments)
        // Outgoing segments originate at the parent node itself and are drawn
        // by the parent row; carrying them here would double-paint that leg.
        // Every other segment (through, incoming) must continue across the
        // synthetic row so solid edges like stash→HEAD stay connected.
        .filter(|segment| segment.part != SegmentPart::Outgoing)
        .filter(|segment| seen.insert(segment.start_column))
        .map(|segment| {
            let lane_x = GRID_OFFSET_X + segment.start_column as f32 * ROW_STEP;
            (
                ProjectedSegment {
                    start: (lane_x, top),
                    end: (lane_x, top + ROW_HEIGHT),
                },
                lane_colour(segment.color_index),
            )
        })
        .collect();
    UncommittedGeometry {
        node,
        dashed,
        carried,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_ready(
    graph: &RepoGraph,
    rows: &[DisplayRow],
    offset: f32,
    selected: usize,
    frame: u64,
    list_height: f32,
    display: GraphDisplay,
    graph_revision: u64,
    columns: ColumnWidths,
    compare: Option<(RowTarget, RowTarget)>,
    paging: Option<&PagingRow>,
    cx: &mut Context<super::GraphView>,
) -> (gpui::AnyElement, RenderReport) {
    let total = rows.len() + usize::from(paging.is_some());
    let (first, last) = super::visible_row_span(offset, list_height, total);
    let visible_lanes = graph.layout.lanes.clamp(1, MAX_VISIBLE_LANES);
    let gutter = graph_width(graph.layout.lanes);

    let mut paths: Vec<(ProjectedSegment, Hsla)> = Vec::new();
    let mut nodes: Vec<PaintedNode> = Vec::new();
    let mut dashed: Vec<DashedSegment> = Vec::new();

    'rows: for row_index in first..last {
        let Some(row) = rows.get(row_index) else {
            continue;
        };
        match row {
            DisplayRow::Commit { commit_index, .. } | DisplayRow::Stash { commit_index, .. } => {
                let stash = matches!(row, DisplayRow::Stash { .. });
                if let Some(graph_row) = graph.layout.rows.get(*commit_index) {
                    let colour = lane_colour(graph_row.node_color);
                    let colour = if row.muted() {
                        colour.opacity(0.4)
                    } else {
                        colour
                    };
                    for segment in &graph_row.segments {
                        if paths.len() >= EDGE_CAP {
                            break 'rows;
                        }
                        let projected = project_segment(segment, row_index, offset);
                        if projected.intersects_viewport(gutter, list_height) {
                            paths.push((projected, colour));
                        }
                    }
                    if graph_row.node_column < visible_lanes {
                        let x = graph_row.node_column as f32 * ROW_STEP + GRID_OFFSET_X;
                        let y = row_index as f32 * ROW_HEIGHT - offset + ROW_HEIGHT / 2.0;
                        nodes.push(PaintedNode {
                            x,
                            y,
                            colour,
                            square: stash,
                            hollow: false,
                        });
                    }
                }
            }
            DisplayRow::Uncommitted { .. } => {
                // The uncommitted row is inserted above its parent, so the
                // parent is the next display row when it is loaded.
                let geometry = uncommitted_geometry(rows, graph, row_index, offset);
                if geometry.node.x <= graph_width(visible_lanes) {
                    nodes.push(geometry.node);
                    dashed.push(geometry.dashed);
                    paths.extend(geometry.carried);
                }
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

    let mut count_stash = 0usize;
    let mut count_uncommitted = 0usize;
    let mut count_muted = 0usize;
    for row_index in first..last {
        let Some(display_row) = rows.get(row_index) else {
            let Some(paging) = paging else { continue };
            let top = row_index as f32 * ROW_HEIGHT - offset;
            let label = paging.label();
            let mut paging_div = div()
                .id("treering-paging-row")
                .debug_selector(|| "treering-paging-row".to_string())
                .absolute()
                .left_0()
                .top(px(top))
                .w_full()
                .h(px(ROW_HEIGHT))
                .flex()
                .items_center()
                .px_4()
                .text_xs()
                .text_color(rgb(if paging.is_retry() {
                    ERROR_TEXT
                } else {
                    ACCENT
                }))
                .child(SharedString::from(label.clone()));
            if paging.is_retry() || matches!(paging, PagingRow::More) {
                paging_div = paging_div.on_click(cx.listener(
                    move |this: &mut super::GraphView, _: &ClickEvent, window, cx| {
                        this.focus.focus(window);
                        this.request_more(cx);
                    },
                ));
            }
            row_texts.push(label);
            list = list.child(paging_div);
            continue;
        };
        let top = row_index as f32 * ROW_HEIGHT - offset;
        let selected_here = row_index == selected;
        let target = display_row.target(graph);
        let compared = target.as_ref().is_some_and(|target| {
            compare
                .as_ref()
                .is_some_and(|(from, to)| from == target || to == target)
        });
        let mut row_div = div()
            .id(("treering-row", row_index))
            .debug_selector(move || format!("treering-row-{row_index}"))
            .absolute()
            .left_0()
            .top(px(top))
            .w_full()
            .h(px(ROW_HEIGHT))
            .flex()
            .items_center();
        if let Some(target) = target.clone() {
            // Both a commit row and the retained uncommitted row are valid
            // comparison endpoints; a stash row is not.
            let compare_click = matches!(
                target,
                RowTarget::Commit { .. } | RowTarget::Uncommitted
            );
            let emit_raw = None;
            let click_target = target.clone();
            row_div = row_div
                .on_click(cx.listener(
                    move |this: &mut super::GraphView, event: &ClickEvent, window, cx| {
                        this.focus.focus(window);
                        // The painted identity and its index belong to the
                        // frame this hook was drawn in. Selection resolves by
                        // identity, so a same-revision append that shifted
                        // rows cannot make this click land on another commit.
                        let secondary = event.modifiers().secondary();
                        this.click_painted(
                            graph_revision,
                            click_target.clone(),
                            row_index,
                            secondary && compare_click,
                            cx,
                        );
                    },
                ))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(
                        move |this: &mut super::GraphView, event: &MouseDownEvent, _, cx| {
                            this.emit_context(
                                target.clone(),
                                emit_raw.clone(),
                                graph_revision,
                                event.position,
                                cx,
                            );
                        },
                    ),
                );
        }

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
        } else if compared {
            row_div = row_div.child(
                div()
                    .absolute()
                    .left(px(gutter))
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .bg(rgb(COMPARE_BG)),
            );
        }

        row_div = row_div.child(div().w(px(gutter)).flex_shrink_0());
        let mut plain = String::new();
        let mut text_colour = if display_row.muted() {
            MUTED_TEXT
        } else {
            super::TEXT
        };

        match display_row {
            DisplayRow::Stash {
                label,
                commit_index,
                ..
            } => {
                count_stash += 1;
                let icon_text = "≡";
                plain.push_str(icon_text);
                plain.push(' ');
                row_div = row_div.child(
                    div()
                        .text_xs()
                        .text_color(rgb(ACCENT))
                        .mr_1()
                        .child(SharedString::from(icon_text)),
                );
                let commit = graph.commits.get(*commit_index);
                let subject = format!(
                    "{label} · {}",
                    commit.map(|c| c.author.as_str()).unwrap_or("")
                );
                plain.push_str(label);
                row_div = row_div.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(super::TEXT))
                        .child(SharedString::from(subject)),
                );
            }
            DisplayRow::Uncommitted { count } => {
                count_uncommitted += 1;
                let label = DisplayRow::uncommitted_label(*count);
                plain.push_str(&label);
                row_div = row_div.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(ACCENT))
                        .child(SharedString::from(label)),
                );
            }
            DisplayRow::Commit { commit_index, .. } => {
                if display_row.muted() {
                    count_muted += 1;
                }
                let commit = &graph.commits[*commit_index];
                if !commit.refs.is_empty() {
                    let shown = commit.refs.len().min(4);
                    for (badge_index, label) in commit.refs.iter().take(shown).enumerate() {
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
                            Some(commit.hash.clone()),
                            graph_revision,
                            cx,
                        ));
                    }
                    if commit.refs.len() > shown {
                        let more = format!("+{}", commit.refs.len() - shown);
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
                let subject = if commit.subject.trim().is_empty() {
                    "(no subject)".to_string()
                } else {
                    commit.subject.trim().to_string()
                };
                let inline = InlineText::parse(&subject);
                let style = TextStyle {
                    color: rgb(text_colour).into(),
                    ..Default::default()
                };
                let styled: StyledText = inline.styled_text(&style);
                row_div =
                    row_div.child(div().flex_1().min_w_0().truncate().text_xs().child(styled));

                let author = commit.author.trim().to_string();
                if display.show_author {
                    row_div = row_div.child(
                        div()
                            .w(px(columns.author))
                            .flex_shrink_0()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(DIM))
                            .child(SharedString::from(author.clone())),
                    );
                }
                let date = (display.format_date)(commit.date);
                if display.show_date {
                    row_div = row_div.child(
                        div()
                            .w(px(columns.date))
                            .flex_shrink_0()
                            .truncate()
                            .text_xs()
                            .text_color(rgb(DIM))
                            .child(SharedString::from(date.clone())),
                    );
                }
                row_div = row_div.child(
                    div()
                        .w(px(columns.hash))
                        .flex_shrink_0()
                        .truncate()
                        .text_xs()
                        .text_color(rgb(DIM))
                        .child(SharedString::from(
                            commit.hash.chars().take(10).collect::<String>(),
                        )),
                );

                plain.push_str(&subject);
                if display.show_author {
                    plain.push_str("  ");
                    plain.push_str(&author);
                }
                if display.show_date {
                    plain.push_str("  ");
                    plain.push_str(&date);
                }
                plain.push_str("  ");
                plain.push_str(&commit.hash.chars().take(10).collect::<String>());
                text_colour = if display_row.muted() {
                    MUTED_TEXT
                } else {
                    super::TEXT
                };
            }
        }
        let _ = text_colour;
        row_texts.push(plain);
        list = list.child(row_div);
    }
    // `count_stash`, `count_uncommitted` and `count_muted` are filled by the
    // row loop above and reported below.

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
                for segment in &dashed {
                    let mut path =
                        PathBuilder::stroke(px(EDGE_WIDTH)).dash_array(&[px(3.0), px(3.0)]);
                    path.move_to(point(
                        bounds.origin.x + px(segment.start.0),
                        bounds.origin.y + px(segment.start.1),
                    ));
                    path.line_to(point(
                        bounds.origin.x + px(segment.end.0),
                        bounds.origin.y + px(segment.end.1),
                    ));
                    if let Ok(path) = path.build() {
                        window.paint_path(path, segment.colour);
                    }
                }
                for node in &nodes {
                    let origin = point(bounds.origin.x + px(node.x), bounds.origin.y + px(node.y));
                    let node_bounds = gpui::Bounds {
                        origin: point(
                            origin.x - px(NODE_SIZE / 2.0),
                            origin.y - px(NODE_SIZE / 2.0),
                        ),
                        size: size(px(NODE_SIZE), px(NODE_SIZE)),
                    };
                    window.paint_quad(quad(
                        node_bounds,
                        px(if node.square { 1.0 } else { NODE_SIZE / 2.0 }),
                        if node.hollow {
                            rgb(LIST_BG)
                        } else {
                            node.colour.into()
                        },
                        px(if node.hollow { 1.0 } else { 0.0 }),
                        node.colour,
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
        muted_rows: count_muted,
        stash_rows: count_stash,
        uncommitted_rows: count_uncommitted,
        paging: paging.map(PagingRow::label),
        columns,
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
    commit_oid: Option<String>,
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
            cx.listener(
                move |this: &mut super::GraphView, event: &MouseDownEvent, _, cx| {
                    let Some(oid) = commit_oid.as_ref() else {
                        return;
                    };
                    this.emit_context(
                        RowTarget::Commit { oid: oid.clone() },
                        raw_name.clone(),
                        graph_revision,
                        event.position,
                        cx,
                    );
                    // The row has its own right-mouse hook at the commit level.
                    // A badge target is the leaf identity, so consume the bubble.
                    cx.stop_propagation();
                },
            ),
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

    #[test]
    fn stash_edge_continues_through_the_inserted_dirty_row() {
        use crate::data::{CommitRow, GraphLayout, RefLabel};

        // A stash commit `s` sits above HEAD `a`; the synthetic dirty row is
        // inserted between them. The solid stash→HEAD lane must continue
        // through that row independently of the dashed uncommitted connector.
        let layout = GraphLayout::from_commits(
            [
                ("s".to_string(), vec!["a".to_string()]),
                ("a".to_string(), vec!["b".to_string()]),
                ("b".to_string(), Vec::new()),
            ],
            false,
        )
        .unwrap();
        let graph = RepoGraph {
            repo_label: "stash".into(),
            path: "stash".into(),
            head: Some("a".into()),
            commits: vec![
                CommitRow {
                    hash: "s".into(),
                    parents: vec!["a".into()],
                    subject: "stash".into(),
                    author: "Fixture".into(),
                    date: 1,
                    refs: Vec::<RefLabel>::new(),
                },
                CommitRow {
                    hash: "a".into(),
                    parents: vec!["b".into()],
                    subject: "head".into(),
                    author: "Fixture".into(),
                    date: 2,
                    refs: Vec::<RefLabel>::new(),
                },
                CommitRow {
                    hash: "b".into(),
                    parents: Vec::new(),
                    subject: "base".into(),
                    author: "Fixture".into(),
                    date: 3,
                    refs: Vec::<RefLabel>::new(),
                },
            ],
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        };
        let rows = vec![
            DisplayRow::Stash {
                stash_id: "stash-0".into(),
                commit_index: 0,
                label: "stash@{0} stash".into(),
            },
            DisplayRow::Uncommitted { count: Some(1) },
            DisplayRow::Commit {
                commit_index: 1,
                muted: false,
            },
            DisplayRow::Commit {
                commit_index: 2,
                muted: false,
            },
        ];

        let geometry = uncommitted_geometry(&rows, &graph, 1, 0.0);
        let x = GRID_OFFSET_X;
        let carried = geometry
            .carried
            .iter()
            .find(|(segment, _)| segment.start == (x, ROW_HEIGHT))
            .map(|pair| pair.0)
            .expect("the parent lane must not be dropped through the inserted row");
        assert_eq!(carried.end, (x, ROW_HEIGHT * 2.0));

        let stash_edge = graph.layout.rows[0]
            .segments
            .iter()
            .find(|segment| segment.part == SegmentPart::Outgoing)
            .map(|segment| project_segment(segment, 0, 0.0))
            .expect("stash→HEAD outgoing edge");
        let head_edge = graph.layout.rows[1]
            .segments
            .iter()
            .find(|segment| segment.part == SegmentPart::Incoming)
            .map(|segment| project_segment(segment, 2, 0.0))
            .expect("HEAD incoming edge");
        assert_eq!(
            stash_edge.end.1, carried.start.1,
            "no gap below the stash row"
        );
        assert_eq!(
            carried.end.1, head_edge.start.1,
            "no gap above the HEAD row"
        );
        assert_eq!(stash_edge.end.0, carried.start.0);
        assert_eq!(carried.end.0, head_edge.start.0);

        // The dashed connector remains a separate visual for the uncommitted
        // node; it is not what carries the solid stash lane.
        assert_eq!(geometry.dashed.start.0, x);
        assert_eq!(geometry.dashed.end.0, x);
        assert!(geometry.dashed.start.1 > carried.start.1);
    }
}
