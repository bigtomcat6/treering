//! Pure graph layout ported from the reference TypeScript implementation.
//!
//! The TypeScript source is the source of truth. This module keeps the same
//! compressed segment representation, lazy range indices, colour reuse and path
//! string formatting; only the object graph is replaced by indices so the borrow
//! checker can see the mutations.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutPoint {
    pub x: usize,
    pub y: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutLine {
    pub p1: LayoutPoint,
    pub p2: LayoutPoint,
    pub locked_first: bool,
    pub committed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutRun {
    pub x: usize,
    pub from_row: usize,
    pub to_row: usize,
    pub locked_first: bool,
    pub committed: bool,
}

/// One compressed segment. `Run` is one vertical line per row from `from_row`
/// (inclusive) to `to_row` (exclusive); `Step` is one diagonal/angular segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum LayoutSegment {
    Run {
        x: usize,
        from_row: usize,
        to_row: usize,
        locked_first: bool,
        committed: bool,
    },
    Step {
        p1: LayoutPoint,
        p2: LayoutPoint,
        locked_first: bool,
        committed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutBranch {
    pub colour: usize,
    pub segments: Vec<LayoutSegment>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutVertex {
    pub x: usize,
    pub colour: usize,
    pub current: bool,
    pub committed: bool,
    pub on_branch: bool,
}

/// Layout input: one display row's key plus the parent keys it points at.
/// Unknown parent keys are ignored, exactly like the TypeScript lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutCommit {
    pub hash: String,
    pub parent_hashes: Vec<String>,
}

impl LayoutCommit {
    pub fn new(hash: impl Into<String>, parent_hashes: Vec<String>) -> Self {
        Self {
            hash: hash.into(),
            parent_hashes,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayoutDiagnostics {
    pub vertex_visits: usize,
    pub range_node_visits: usize,
    pub connection_nodes: usize,
    pub emitted_segments: usize,
}

/// Public layout. `segment_index` is an opaque row-range index; it is skipped by
/// serde because golden data freezes only the observable layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphLayout {
    pub vertices: Vec<LayoutVertex>,
    pub branches: Vec<LayoutBranch>,
    pub lanes: usize,
    #[serde(skip)]
    segment_index: SegmentIndex,
    /// Parent edges whose parent row is earlier than (or equal to) the child
    /// row. They are not drawable in a forward layout; the TS source instead
    /// loops forever on them. Serialized output stays TS-compatible.
    #[serde(skip)]
    ignored_backward_parents: usize,
}

impl GraphLayout {
    /// Number of compressed segments across all branches.
    pub fn segment_count(&self) -> usize {
        self.branches
            .iter()
            .map(|branch| branch.segments.len())
            .sum()
    }

    /// Number of parent edges skipped because the parent row was not after the
    /// child row. A non-zero count means the input was not in forward display
    /// order; the layout still terminates with the drawable forward edges.
    pub fn ignored_backward_parents(&self) -> usize {
        self.ignored_backward_parents
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphGrid {
    pub x: f64,
    pub y: f64,
    pub offset_x: f64,
    pub offset_y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BranchStyle {
    Rounded,
    Angular,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BranchPath {
    pub d: String,
    /// `None` only for an empty branch: TypeScript pushes `{ d: '', committed: null }`
    /// when no segment emitted a line.
    pub committed: Option<bool>,
}

/// Build the layout and return the observable result only.
pub fn build_graph_layout(commits: &[LayoutCommit], head_oid: Option<&str>) -> GraphLayout {
    build_graph_layout_with_diagnostics(commits, head_oid).0
}

/// Build the layout and report the exact compressed-work counters.
pub fn build_graph_layout_with_diagnostics(
    commits: &[LayoutCommit],
    head_oid: Option<&str>,
) -> (GraphLayout, LayoutDiagnostics) {
    let mut layout = Layout::new(commits, head_oid);
    layout.load_commits();
    let branches = layout.finalize_branches();
    let vertices: Vec<LayoutVertex> = layout
        .vertices
        .iter()
        .map(|vertex| LayoutVertex {
            x: vertex.x,
            colour: vertex.on_branch.map_or(0, |branch| branches[branch].colour),
            current: vertex.is_current,
            committed: vertex.is_committed,
            on_branch: vertex.on_branch.is_some(),
        })
        .collect();
    let lanes = if vertices.is_empty() {
        0
    } else {
        layout.next_x.max_value().max(0) as usize
    };
    let diagnostics = LayoutDiagnostics {
        vertex_visits: layout.vertex_visits,
        range_node_visits: layout.next_x.range_visits + layout.connections.range_visits,
        connection_nodes: layout.connections.connection_nodes,
        emitted_segments: layout.emitted_segments,
    };
    let segment_index = SegmentIndex::build(&branches, commits.len());
    (
        GraphLayout {
            vertices,
            branches,
            lanes,
            segment_index,
            ignored_backward_parents: layout.ignored_backward_parents,
        },
        diagnostics,
    )
}

/// Visible branches for a half-open row window and lane window. The segment
/// index is queried first, so a frame never scans the whole history.
pub fn graph_window(layout: &GraphLayout, rows: Span, lanes: Span) -> Vec<LayoutBranch> {
    let row_first = rows.first.min(layout.vertices.len());
    let row_last = rows.last.min(layout.vertices.len());
    if row_first >= row_last || lanes.first >= lanes.last {
        return Vec::new();
    }
    let found = layout.segment_index.query(row_first, row_last);
    let mut out: Vec<LayoutBranch> = Vec::new();
    let mut current_branch: Option<usize> = None;
    for (branch_index, segment_index) in found {
        let source = &layout.branches[branch_index];
        let segment = &source.segments[segment_index];
        let visible = match segment {
            LayoutSegment::Run { x, .. } => *x >= lanes.first && *x < lanes.last,
            LayoutSegment::Step { p1, p2, .. } => {
                p1.x.min(p2.x) < lanes.last && p1.x.max(p2.x) >= lanes.first
            }
        };
        if !visible {
            continue;
        }
        if current_branch != Some(branch_index) {
            out.push(LayoutBranch {
                colour: source.colour,
                segments: Vec::new(),
            });
            current_branch = Some(branch_index);
        }
        let Some(target) = out.last_mut() else {
            continue;
        };
        match segment {
            LayoutSegment::Run {
                x,
                from_row,
                to_row,
                locked_first,
                committed,
            } => {
                let first = (*from_row).max(row_first);
                let last = (*to_row).min(row_last);
                if first < last {
                    target.segments.push(LayoutSegment::Run {
                        x: *x,
                        from_row: first,
                        to_row: last,
                        locked_first: *locked_first,
                        committed: *committed,
                    });
                }
            }
            LayoutSegment::Step { .. } => target.segments.push(*segment),
        }
    }
    out.retain(|branch| !branch.segments.is_empty());
    out
}

/// SVG path data for one branch. `project_y` replaces the default row projection
/// (`row * grid.y + grid.offset_y`) without changing path topology.
pub fn branch_paths(
    branch: &LayoutBranch,
    grid: GraphGrid,
    style: BranchStyle,
    project_y: Option<&dyn Fn(usize) -> f64>,
) -> Vec<BranchPath> {
    let d = grid.y
        * if style == BranchStyle::Angular {
            0.38
        } else {
            0.8
        };
    let mut builder = PathBuilder {
        grid,
        style,
        d,
        out: Vec::new(),
        cur_path: String::new(),
        cur_committed: None,
        has_previous: false,
        previous_x: 0.0,
        previous_y: 0.0,
        previous_committed: false,
        project_y,
    };
    let mut pending: Option<(usize, usize, usize, bool, bool)> = None;
    for segment in &branch.segments {
        match *segment {
            LayoutSegment::Step {
                p1,
                p2,
                locked_first,
                committed,
            } => {
                if let Some((x, from, to, locked, committed)) = pending.take() {
                    builder.emit_line(x, from, x, to, locked, committed);
                }
                builder.emit_line(p1.x, p1.y, p2.x, p2.y, locked_first, committed);
            }
            LayoutSegment::Run {
                x,
                from_row,
                to_row,
                locked_first,
                committed,
            } => {
                if let Some((pending_x, from, mut to, locked, pending_committed)) = pending {
                    if pending_x == x && pending_committed == committed && to == from_row {
                        to = to_row;
                        pending = Some((pending_x, from, to, locked, pending_committed));
                        continue;
                    }
                    builder.emit_line(pending_x, from, pending_x, to, locked, pending_committed);
                }
                pending = Some((x, from_row, to_row, locked_first, committed));
            }
        }
    }
    if let Some((x, from, to, locked, committed)) = pending {
        builder.emit_line(x, from, x, to, locked, committed);
    }
    let path = std::mem::take(&mut builder.cur_path);
    builder.out.push(BranchPath {
        d: path,
        committed: builder.cur_committed,
    });
    builder.out
}

/// JavaScript `Number.prototype.toFixed` for the finite coordinate ranges the
/// graph uses. Negative values round away from zero on exact decimal ties, while
/// Rust's formatter rounds to even; an exact decimal expansion decides the tie
/// the same way V8 does. `-0` prints without a sign.
fn js_to_fixed(value: f64, digits: usize) -> String {
    if value == 0.0 {
        return zero_fixed(digits);
    }
    // Degenerate exponential form is outside graph coordinates; keep the helper
    // finite and deterministic for the ranges the layout can produce.
    if !value.is_finite() || value.abs() >= 1e21 {
        return format!("{value}");
    }
    // 20 decimal places are beyond f64's ~17 significant digits for these small
    // coordinate magnitudes, so this is the exact binary value's decimal
    // expansion at a precision fine enough to decide the requested rounding.
    const PRECISION: usize = 20;
    let absolute = format!("{:.*}", PRECISION, value.abs());
    let (integer, fraction) = absolute
        .split_once('.')
        .expect("fixed formatting has a point");
    let mut integer = integer.to_string();
    let mut kept: String = fraction.chars().take(digits).collect();
    let round_up = fraction
        .as_bytes()
        .get(digits)
        .is_some_and(|digit| *digit >= b'5');
    if round_up {
        increment_decimal(&mut kept, &mut integer);
    }
    let mut out = integer;
    if digits > 0 {
        out.push('.');
        out.push_str(&kept);
    }
    if value.is_sign_negative() {
        out.insert(0, '-');
    }
    out
}

fn increment_decimal(fraction: &mut String, integer: &mut String) {
    let length = fraction.len();
    let index = fraction.as_bytes().iter().rposition(|digit| *digit != b'9');
    let Some(index) = index else {
        fraction.clear();
        fraction.push_str(&"0".repeat(length));
        increment_integer(integer);
        return;
    };
    let mut digits: Vec<u8> = fraction.as_bytes().to_vec();
    digits[index] += 1;
    for digit in &mut digits[index + 1..] {
        *digit = b'0';
    }
    *fraction = String::from_utf8(digits).expect("ascii digits");
}

fn increment_integer(integer: &mut String) {
    let mut digits: Vec<u8> = integer.as_bytes().to_vec();
    for digit in digits.iter_mut().rev() {
        if *digit == b'9' {
            *digit = b'0';
        } else {
            *digit += 1;
            *integer = String::from_utf8(digits).expect("ascii digits");
            return;
        }
    }
    let mut out = String::from("1");
    out.push_str(&String::from_utf8(digits).expect("ascii digits"));
    *integer = out;
}

fn zero_fixed(digits: usize) -> String {
    if digits == 0 {
        "0".to_string()
    } else {
        format!("0.{}", "0".repeat(digits))
    }
}

struct PathBuilder<'a> {
    grid: GraphGrid,
    style: BranchStyle,
    d: f64,
    out: Vec<BranchPath>,
    cur_path: String,
    cur_committed: Option<bool>,
    has_previous: bool,
    previous_x: f64,
    previous_y: f64,
    previous_committed: bool,
    project_y: Option<&'a dyn Fn(usize) -> f64>,
}

impl PathBuilder<'_> {
    fn row_y(&self, row: usize) -> f64 {
        self.project_y
            .map_or(row as f64 * self.grid.y + self.grid.offset_y, |f| f(row))
    }

    fn emit_line(
        &mut self,
        x1: usize,
        y1: usize,
        x2: usize,
        y2: usize,
        locked_first: bool,
        committed: bool,
    ) {
        let x1 = x1 as f64 * self.grid.x + self.grid.offset_x;
        let y1 = self.row_y(y1);
        let x2 = x2 as f64 * self.grid.x + self.grid.offset_x;
        let y2 = self.row_y(y2);
        if !self.cur_path.is_empty() && self.has_previous && committed != self.previous_committed {
            let path = std::mem::take(&mut self.cur_path);
            self.out.push(BranchPath {
                d: path,
                committed: self.cur_committed,
            });
            self.cur_committed = None;
        }
        if self.cur_path.is_empty()
            || (self.has_previous && (x1 != self.previous_x || y1 != self.previous_y))
        {
            self.cur_path.push('M');
            self.cur_path.push_str(&js_to_fixed(x1, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y1, 1));
        }
        if self.cur_committed.is_none() {
            self.cur_committed = Some(committed);
        }
        if x1 == x2 {
            self.cur_path.push('L');
            self.cur_path.push_str(&js_to_fixed(x2, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y2, 1));
        } else if self.style == BranchStyle::Angular {
            self.cur_path.push('L');
            if locked_first {
                self.cur_path.push_str(&js_to_fixed(x2, 0));
                self.cur_path.push(',');
                self.cur_path.push_str(&js_to_fixed(y2 - self.d, 1));
            } else {
                self.cur_path.push_str(&js_to_fixed(x1, 0));
                self.cur_path.push(',');
                self.cur_path.push_str(&js_to_fixed(y1 + self.d, 1));
            }
            self.cur_path.push('L');
            self.cur_path.push_str(&js_to_fixed(x2, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y2, 1));
        } else {
            self.cur_path.push('C');
            self.cur_path.push_str(&js_to_fixed(x1, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y1 + self.d, 1));
            self.cur_path.push(' ');
            self.cur_path.push_str(&js_to_fixed(x2, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y2 - self.d, 1));
            self.cur_path.push(' ');
            self.cur_path.push_str(&js_to_fixed(x2, 0));
            self.cur_path.push(',');
            self.cur_path.push_str(&js_to_fixed(y2, 1));
        }
        self.has_previous = true;
        self.previous_x = x2;
        self.previous_y = y2;
        self.previous_committed = committed;
    }
}

#[derive(Debug)]
struct Vertex {
    x: usize,
    y: usize,
    parents: Vec<usize>,
    next_parent: usize,
    on_branch: Option<usize>,
    is_committed: bool,
    is_current: bool,
}

impl Vertex {
    fn new(y: usize) -> Self {
        Self {
            x: 0,
            y,
            parents: Vec::new(),
            next_parent: 0,
            on_branch: None,
            is_committed: true,
            is_current: false,
        }
    }

    fn next_parent(&self) -> Option<usize> {
        self.parents.get(self.next_parent).copied()
    }

    fn register_parent_processed(&mut self) {
        self.next_parent += 1;
    }

    fn is_merge(&self) -> bool {
        self.parents.len() > 1
    }

    fn add_to_branch(&mut self, branch: usize, x: usize) {
        if self.on_branch.is_none() {
            self.on_branch = Some(branch);
            self.x = x;
        }
    }
}

#[derive(Debug)]
struct Branch {
    colour: usize,
    segments: Vec<LayoutSegment>,
    num_uncommitted: usize,
}

impl Branch {
    fn new(colour: usize) -> Self {
        Self {
            colour,
            segments: Vec::new(),
            num_uncommitted: 0,
        }
    }
}

struct Layout<'a> {
    commits: &'a [LayoutCommit],
    head_oid: Option<&'a str>,
    vertices: Vec<Vertex>,
    branches: Vec<Branch>,
    colours: ColourAllocator,
    next_x: NextXIndex,
    connections: ConnectionIndex,
    lookup: HashMap<&'a str, usize>,
    start_cursor: usize,
    vertex_visits: usize,
    emitted_segments: usize,
    ignored_backward_parents: usize,
}

impl<'a> Layout<'a> {
    fn new(commits: &'a [LayoutCommit], head_oid: Option<&'a str>) -> Self {
        Self {
            commits,
            head_oid,
            vertices: Vec::new(),
            branches: Vec::new(),
            colours: ColourAllocator::default(),
            next_x: NextXIndex::new(commits.len()),
            connections: ConnectionIndex::new(commits.len()),
            lookup: HashMap::new(),
            start_cursor: 0,
            vertex_visits: 0,
            emitted_segments: 0,
            ignored_backward_parents: 0,
        }
    }

    fn bump_vertex(&mut self) {
        self.vertex_visits += 1;
    }

    fn bump_emitted(&mut self) {
        self.emitted_segments += 1;
    }

    fn load_commits(&mut self) {
        let count = self.commits.len();
        self.vertices = (0..count).map(Vertex::new).collect();
        self.vertex_visits += count;
        self.lookup.clear();
        for (index, commit) in self.commits.iter().enumerate() {
            self.lookup.insert(commit.hash.as_str(), index);
        }
        for index in 0..count {
            for parent_hash in &self.commits[index].parent_hashes {
                self.vertex_visits += 1;
                if let Some(&parent) = self.lookup.get(parent_hash.as_str()) {
                    // The frozen TS algorithm only draws forward edges. Keeping a
                    // backward edge as an unprocessed parent makes findStart/
                    // determinePath cycle forever (and grow branches), so the
                    // narrow fallback treats it as non-drawable input instead.
                    if parent > index {
                        self.vertices[index].parents.push(parent);
                    } else {
                        self.ignored_backward_parents += 1;
                    }
                }
            }
        }
        if count > 0 {
            if self.commits[0].hash == "*" {
                self.vertices[0].is_current = true;
                self.vertices[0].is_committed = false;
            } else if let Some(head) = self.head_oid
                && let Some(&index) = self.lookup.get(head)
            {
                self.vertices[index].is_current = true;
            }
        }
        while let Some(start) = self.find_start() {
            self.determine_path(start);
        }
    }

    fn determine_path(&mut self, start_at: usize) {
        self.bump_vertex();
        let is_not_on_branch = self.vertices[start_at].on_branch.is_none();
        let mut vertex_index = start_at;
        let mut parent_index = self.vertices[vertex_index].next_parent();
        let (mut last_x, mut last_y) = if is_not_on_branch {
            (self.next_x.get(start_at).max(0) as usize, start_at)
        } else {
            (self.vertices[start_at].x, self.vertices[start_at].y)
        };
        if let Some(parent) = parent_index
            && self.vertices[vertex_index].is_merge()
            && !is_not_on_branch
            && self.vertices[parent].on_branch.is_some()
        {
            self.trace_merge(start_at, vertex_index, parent, last_x, last_y);
            return;
        }
        let colour = self.colours.acquire(start_at);
        let branch_index = self.branches.len();
        let mut branch = Branch::new(colour);
        self.vertices[vertex_index].add_to_branch(branch_index, last_x);
        self.register_point(start_at, last_x, Some(vertex_index), branch_index);
        let count = self.vertices.len();
        let mut end_row = count;
        let mut row = start_at + 1;
        while row < count {
            if let Some(parent) = parent_index
                && self.vertices[parent].y == row
            {
                // Following the real parent row is vertex work even when rows were skipped.
                self.bump_vertex();
                let current_x = if self.vertices[parent].on_branch.is_none() {
                    self.next_x.get(row).max(0) as usize
                } else {
                    self.vertices[parent].x
                };
                let committed = self.vertices[vertex_index].is_committed;
                self.append_line(
                    &mut branch,
                    last_x,
                    last_y,
                    current_x,
                    row,
                    last_x < current_x,
                    committed,
                );
                self.register_point(row, current_x, Some(parent), branch_index);
                last_x = current_x;
                last_y = row;
                self.vertices[vertex_index].register_parent_processed();
                let parent_was_on_branch = self.vertices[parent].on_branch.is_some();
                self.vertices[parent].add_to_branch(branch_index, current_x);
                vertex_index = parent;
                parent_index = self.vertices[vertex_index].next_parent();
                if parent_was_on_branch {
                    end_row = row;
                    break;
                }
                row += 1;
                continue;
            }
            let current_x = self.next_x.get(row).max(0) as usize;
            let parent_row = parent_index.map_or(count, |parent| self.vertices[parent].y);
            let limit = if parent_row > row { parent_row } else { count };
            let change = self
                .next_x
                .first_different(row + 1, limit, current_x as i32);
            let next_row = if change == -1 { limit } else { change as usize };
            let committed = self.vertices[vertex_index].is_committed;
            self.append_skipped_run(
                &mut branch,
                last_x,
                last_y,
                current_x,
                row,
                next_row - 1,
                committed,
            );
            self.next_x.add_range(row, next_row, 1);
            self.connections.add_range(
                parent_index.map(|parent| self.vertices[parent].y),
                branch_index,
                row,
                next_row - 1,
                current_x as i32,
            );
            last_x = current_x;
            last_y = next_row - 1;
            row = next_row;
        }
        self.branches.push(branch);
        self.colours.release(colour, end_row);
    }

    fn trace_merge(
        &mut self,
        start_at: usize,
        vertex_index: usize,
        parent_index: usize,
        mut last_x: usize,
        mut last_y: usize,
    ) {
        self.bump_vertex();
        let parent_y = self.vertices[parent_index].y;
        let parent_branch = self.vertices[parent_index]
            .on_branch
            .expect("merge guard proves the parent is on a branch");
        let found = self
            .connections
            .query_first(Some(parent_y), parent_branch, start_at + 1);
        let limit = found.map_or(self.vertices.len(), |point| point.row);
        let mut row = start_at + 1;
        while row < limit {
            let current_x = self.next_x.get(row).max(0) as usize;
            let change = self
                .next_x
                .first_different(row + 1, limit, current_x as i32);
            let next_row = if change == -1 { limit } else { change as usize };
            let committed = self.vertices[vertex_index].is_committed;
            self.append_skipped_run_indexed(
                parent_branch,
                last_x,
                last_y,
                current_x,
                row,
                next_row - 1,
                committed,
            );
            self.next_x.add_range(row, next_row, 1);
            self.connections.add_range(
                Some(parent_y),
                parent_branch,
                row,
                next_row - 1,
                current_x as i32,
            );
            last_x = current_x;
            last_y = next_row - 1;
            row = next_row;
        }
        if let Some(point) = found
            && row == point.row
        {
            let committed = self.vertices[vertex_index].is_committed;
            self.append_line_indexed(
                parent_branch,
                last_x,
                last_y,
                point.lane,
                point.row,
                true,
                committed,
            );
            self.register_point(point.row, point.lane, Some(parent_index), parent_branch);
            self.vertices[vertex_index].register_parent_processed();
        }
    }

    fn find_start(&mut self) -> Option<usize> {
        while self.start_cursor < self.vertices.len() {
            let index = self.start_cursor;
            self.bump_vertex();
            if self.vertices[index].next_parent().is_some()
                || self.vertices[index].on_branch.is_none()
            {
                return Some(index);
            }
            self.start_cursor += 1;
        }
        None
    }

    fn register_point(&mut self, row: usize, x: usize, connects_to: Option<usize>, branch: usize) {
        if !self.next_x.try_add(row, x as i32) {
            return;
        }
        self.connections.add_range(
            connects_to.map(|vertex| self.vertices[vertex].y),
            branch,
            row,
            row,
            x as i32,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn append_line(
        &mut self,
        branch: &mut Branch,
        x1: usize,
        y1: usize,
        x2: usize,
        y2: usize,
        locked_first: bool,
        committed: bool,
    ) {
        if x1 == x2 {
            self.append_vertical_run(branch, x1, y1, y2, locked_first, committed);
            return;
        }
        branch.segments.push(LayoutSegment::Step {
            p1: LayoutPoint { x: x1, y: y1 },
            p2: LayoutPoint { x: x2, y: y2 },
            locked_first,
            committed,
        });
        note_lines(branch, committed, y2, 1);
        self.bump_emitted();
    }

    #[allow(clippy::too_many_arguments)]
    fn append_line_indexed(
        &mut self,
        branch_index: usize,
        x1: usize,
        y1: usize,
        x2: usize,
        y2: usize,
        locked_first: bool,
        committed: bool,
    ) {
        if x1 == x2 {
            self.append_vertical_run_indexed(branch_index, x1, y1, y2, locked_first, committed);
            return;
        }
        self.branches[branch_index]
            .segments
            .push(LayoutSegment::Step {
                p1: LayoutPoint { x: x1, y: y1 },
                p2: LayoutPoint { x: x2, y: y2 },
                locked_first,
                committed,
            });
        note_lines(&mut self.branches[branch_index], committed, y2, 1);
        self.bump_emitted();
    }

    fn append_vertical_run(
        &mut self,
        branch: &mut Branch,
        x: usize,
        from_row: usize,
        to_row: usize,
        locked_first: bool,
        committed: bool,
    ) {
        if from_row >= to_row {
            return;
        }
        note_lines(branch, committed, from_row + 1, to_row - from_row);
        let merged = if let Some(LayoutSegment::Run {
            x: last_x,
            to_row: last_to,
            locked_first: last_locked,
            committed: last_committed,
            ..
        }) = branch.segments.last_mut()
        {
            if *last_x == x
                && *last_to == from_row
                && *last_locked == locked_first
                && *last_committed == committed
            {
                *last_to = to_row;
                true
            } else {
                false
            }
        } else {
            false
        };
        if !merged {
            branch.segments.push(LayoutSegment::Run {
                x,
                from_row,
                to_row,
                locked_first,
                committed,
            });
            self.bump_emitted();
        }
    }

    fn append_vertical_run_indexed(
        &mut self,
        branch: usize,
        x: usize,
        from_row: usize,
        to_row: usize,
        locked_first: bool,
        committed: bool,
    ) {
        if from_row >= to_row {
            return;
        }
        note_lines(
            &mut self.branches[branch],
            committed,
            from_row + 1,
            to_row - from_row,
        );
        let merged = if let Some(LayoutSegment::Run {
            x: last_x,
            to_row: last_to,
            locked_first: last_locked,
            committed: last_committed,
            ..
        }) = self.branches[branch].segments.last_mut()
        {
            if *last_x == x
                && *last_to == from_row
                && *last_locked == locked_first
                && *last_committed == committed
            {
                *last_to = to_row;
                true
            } else {
                false
            }
        } else {
            false
        };
        if !merged {
            self.branches[branch].segments.push(LayoutSegment::Run {
                x,
                from_row,
                to_row,
                locked_first,
                committed,
            });
            self.bump_emitted();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_skipped_run(
        &mut self,
        branch: &mut Branch,
        last_x: usize,
        last_y: usize,
        lane: usize,
        first_row: usize,
        last_row: usize,
        committed: bool,
    ) {
        if last_x == lane {
            self.append_vertical_run(branch, lane, last_y, last_row, false, committed);
            return;
        }
        self.append_line(
            branch,
            last_x,
            last_y,
            lane,
            first_row,
            last_x < lane,
            committed,
        );
        if last_row > first_row {
            self.append_vertical_run(branch, lane, first_row, last_row, false, committed);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn append_skipped_run_indexed(
        &mut self,
        branch: usize,
        last_x: usize,
        last_y: usize,
        lane: usize,
        first_row: usize,
        last_row: usize,
        committed: bool,
    ) {
        if last_x == lane {
            self.append_vertical_run_indexed(branch, lane, last_y, last_row, false, committed);
            return;
        }
        self.append_line_indexed(
            branch,
            last_x,
            last_y,
            lane,
            first_row,
            last_x < lane,
            committed,
        );
        if last_row > first_row {
            self.append_vertical_run_indexed(branch, lane, first_row, last_row, false, committed);
        }
    }

    /// Mirrors the old Branch.addLine committed counter; rows are destination row indices.
    fn finalize_branches(&mut self) -> Vec<LayoutBranch> {
        let branches = std::mem::take(&mut self.branches);
        let mut out = Vec::with_capacity(branches.len());
        for branch in branches {
            let raw = branch.segments;
            let raw_len = raw.len();
            let mut segments = Vec::new();
            let mut line_index = 0usize;
            let prefix = branch.num_uncommitted;
            for segment in raw {
                match segment {
                    LayoutSegment::Step {
                        p1,
                        p2,
                        locked_first,
                        ..
                    } => {
                        segments.push(LayoutSegment::Step {
                            p1,
                            p2,
                            locked_first,
                            committed: line_index >= prefix,
                        });
                        line_index += 1;
                    }
                    LayoutSegment::Run {
                        x,
                        from_row,
                        to_row,
                        locked_first,
                        ..
                    } => {
                        let count = to_row - from_row;
                        if line_index >= prefix {
                            segments.push(LayoutSegment::Run {
                                x,
                                from_row,
                                to_row,
                                locked_first,
                                committed: true,
                            });
                        } else if line_index + count <= prefix {
                            segments.push(LayoutSegment::Run {
                                x,
                                from_row,
                                to_row,
                                locked_first,
                                committed: false,
                            });
                        } else {
                            let first_count = prefix - line_index;
                            segments.push(LayoutSegment::Run {
                                x,
                                from_row,
                                to_row: from_row + first_count,
                                locked_first,
                                committed: false,
                            });
                            segments.push(LayoutSegment::Run {
                                x,
                                from_row: from_row + first_count,
                                to_row,
                                locked_first,
                                committed: true,
                            });
                        }
                        line_index += count;
                    }
                }
            }
            self.emitted_segments += segments.len() - raw_len;
            out.push(LayoutBranch {
                colour: branch.colour,
                segments,
            });
        }
        out
    }
}

/// Mirrors the old Branch.addLine committed counter.
fn note_lines(branch: &mut Branch, committed: bool, first_destination_row: usize, count: usize) {
    if !committed {
        branch.num_uncommitted += count;
    } else if first_destination_row < branch.num_uncommitted {
        branch.num_uncommitted = first_destination_row;
    }
}

/// Segment tree of per-row "next free column" values with lazy range increments.
struct NextXIndex {
    size: usize,
    minimum: Vec<i32>,
    maximum: Vec<i32>,
    lazy: Vec<i32>,
    range_visits: usize,
}

impl NextXIndex {
    fn new(count: usize) -> Self {
        let mut size = 1;
        while size < count {
            size *= 2;
        }
        Self {
            size,
            minimum: vec![0; size * 2],
            maximum: vec![0; size * 2],
            lazy: vec![0; size * 2],
            range_visits: 0,
        }
    }

    fn bump(&mut self) {
        self.range_visits += 1;
    }

    fn get(&mut self, index: usize) -> i32 {
        self.get_node(1, 0, self.size, index)
    }

    fn try_add(&mut self, index: usize, x: i32) -> bool {
        if self.get(index) != x {
            return false;
        }
        self.add_range(index, index + 1, 1);
        true
    }

    fn add_range(&mut self, left: usize, right: usize, delta: i32) {
        if left >= right {
            return;
        }
        self.add_node(1, 0, self.size, left, right, delta);
    }

    fn first_different(&mut self, from: usize, limit: usize, x: i32) -> i32 {
        if from >= limit {
            return -1;
        }
        self.find_different(1, 0, self.size, from, limit, x)
    }

    fn max_value(&self) -> i32 {
        self.maximum[1]
    }

    fn get_node(&mut self, node: usize, left: usize, right: usize, index: usize) -> i32 {
        self.bump();
        if right - left == 1 {
            return self.minimum[node];
        }
        self.push(node);
        let middle = (left + right) >> 1;
        if index < middle {
            self.get_node(node * 2, left, middle, index)
        } else {
            self.get_node(node * 2 + 1, middle, right, index)
        }
    }

    fn add_node(
        &mut self,
        node: usize,
        left: usize,
        right: usize,
        query_left: usize,
        query_right: usize,
        delta: i32,
    ) {
        self.bump();
        if query_left <= left && right <= query_right {
            self.minimum[node] += delta;
            self.maximum[node] += delta;
            self.lazy[node] += delta;
            return;
        }
        self.push(node);
        let middle = (left + right) >> 1;
        if query_left < middle {
            self.add_node(node * 2, left, middle, query_left, query_right, delta);
        }
        if query_right > middle {
            self.add_node(node * 2 + 1, middle, right, query_left, query_right, delta);
        }
        self.minimum[node] = self.minimum[node * 2].min(self.minimum[node * 2 + 1]);
        self.maximum[node] = self.maximum[node * 2].max(self.maximum[node * 2 + 1]);
    }

    fn find_different(
        &mut self,
        node: usize,
        left: usize,
        right: usize,
        query_left: usize,
        query_right: usize,
        x: i32,
    ) -> i32 {
        self.bump();
        if right <= query_left || left >= query_right {
            return -1;
        }
        if self.minimum[node] == x && self.maximum[node] == x {
            return -1;
        }
        if right - left == 1 {
            return left as i32;
        }
        self.push(node);
        let middle = (left + right) >> 1;
        let found_left = self.find_different(node * 2, left, middle, query_left, query_right, x);
        if found_left != -1 {
            return found_left;
        }
        self.find_different(node * 2 + 1, middle, right, query_left, query_right, x)
    }

    fn push(&mut self, node: usize) {
        let delta = self.lazy[node];
        if delta == 0 {
            return;
        }
        // Lazy propagation touches both child nodes; count those real node visits.
        self.bump();
        self.bump();
        let left = node * 2;
        let right = left + 1;
        self.minimum[left] += delta;
        self.maximum[left] += delta;
        self.lazy[left] += delta;
        self.minimum[right] += delta;
        self.maximum[right] += delta;
        self.lazy[right] += delta;
        self.lazy[node] = 0;
    }
}

/// Event-based colour reuse. Completed branches wait in an end-row min-heap;
/// colours whose end row is strictly before the next start move to a free heap.
#[derive(Default)]
struct ColourAllocator {
    end_rows: Vec<usize>,
    end_colours: Vec<usize>,
    free_colours: Vec<usize>,
    next_colour: usize,
}

impl ColourAllocator {
    fn acquire(&mut self, start_at: usize) -> usize {
        while self.end_rows.first().is_some_and(|&row| row < start_at) {
            let colour = self.pop_end();
            self.push_free(colour);
        }
        if !self.free_colours.is_empty() {
            self.pop_free()
        } else {
            let colour = self.next_colour;
            self.next_colour += 1;
            colour
        }
    }

    fn release(&mut self, colour: usize, end_row: usize) {
        self.push_end(end_row, colour);
    }

    fn push_end(&mut self, end_row: usize, colour: usize) {
        let mut index = self.end_rows.len();
        self.end_rows.push(end_row);
        self.end_colours.push(colour);
        while index > 0 {
            let parent = (index - 1) >> 1;
            if self.end_rows[parent] <= end_row {
                break;
            }
            self.end_rows[index] = self.end_rows[parent];
            self.end_colours[index] = self.end_colours[parent];
            index = parent;
        }
        self.end_rows[index] = end_row;
        self.end_colours[index] = colour;
    }

    fn pop_end(&mut self) -> usize {
        let colour = self.end_colours[0];
        let last_row = self.end_rows.pop().expect("heap is non-empty");
        let last_colour = self.end_colours.pop().expect("heap is non-empty");
        if !self.end_rows.is_empty() {
            let mut index = 0;
            let length = self.end_rows.len();
            loop {
                let mut child = index * 2 + 1;
                if child >= length {
                    break;
                }
                if child + 1 < length && self.end_rows[child + 1] < self.end_rows[child] {
                    child += 1;
                }
                if self.end_rows[child] >= last_row {
                    break;
                }
                self.end_rows[index] = self.end_rows[child];
                self.end_colours[index] = self.end_colours[child];
                index = child;
            }
            self.end_rows[index] = last_row;
            self.end_colours[index] = last_colour;
        }
        colour
    }

    fn push_free(&mut self, colour: usize) {
        let mut index = self.free_colours.len();
        self.free_colours.push(colour);
        while index > 0 {
            let parent = (index - 1) >> 1;
            if self.free_colours[parent] <= colour {
                break;
            }
            self.free_colours[index] = self.free_colours[parent];
            index = parent;
        }
        self.free_colours[index] = colour;
    }

    fn pop_free(&mut self) -> usize {
        let colour = self.free_colours[0];
        let last = self.free_colours.pop().expect("heap is non-empty");
        if !self.free_colours.is_empty() {
            let mut index = 0;
            let length = self.free_colours.len();
            loop {
                let mut child = index * 2 + 1;
                if child >= length {
                    break;
                }
                if child + 1 < length && self.free_colours[child + 1] < self.free_colours[child] {
                    child += 1;
                }
                if self.free_colours[child] >= last {
                    break;
                }
                self.free_colours[index] = self.free_colours[child];
                index = child;
            }
            self.free_colours[index] = last;
        }
        colour
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct ConnectionPoint {
    row: usize,
    lane: usize,
}

/// Sparse range trees grouped by (connects-to row | null, branch id). Each
/// registered interval stores the minimum lane used; a query returns the first
/// covered row at or after `from` and the minimum lane on that row.
struct ConnectionIndex {
    row_count: usize,
    roots: HashMap<usize, i32>,
    cover: Vec<f64>,
    minimum: Vec<f64>,
    left_child: Vec<i32>,
    right_child: Vec<i32>,
    range_visits: usize,
    connection_nodes: usize,
}

impl ConnectionIndex {
    fn new(row_count: usize) -> Self {
        Self {
            row_count,
            roots: HashMap::new(),
            cover: Vec::new(),
            minimum: Vec::new(),
            left_child: Vec::new(),
            right_child: Vec::new(),
            range_visits: 0,
            connection_nodes: 0,
        }
    }

    fn bump(&mut self) {
        self.range_visits += 1;
    }

    fn add_range(
        &mut self,
        connects_to_row: Option<usize>,
        branch_id: usize,
        left: usize,
        right: usize,
        lane: i32,
    ) {
        if left > right {
            return;
        }
        let key = self.key(connects_to_row, branch_id);
        let root = self.roots.get(&key).copied().unwrap_or(-1);
        let new_root = self.insert(root, 0, self.row_count, left, right, lane as f64);
        self.roots.insert(key, new_root);
    }

    fn query_first(
        &mut self,
        connects_to_row: Option<usize>,
        branch_id: usize,
        from: usize,
    ) -> Option<ConnectionPoint> {
        let key = self.key(connects_to_row, branch_id);
        let root = self.roots.get(&key).copied()?;
        if from >= self.row_count {
            return None;
        }
        let row = self.first_covered_row(root, 0, self.row_count, from, false);
        if row == usize::MAX {
            return None;
        }
        let lane = self.lane_at(root, 0, self.row_count, row, f64::INFINITY);
        Some(ConnectionPoint {
            row,
            lane: lane as usize,
        })
    }

    fn key(&self, connects_to_row: Option<usize>, branch_id: usize) -> usize {
        branch_id * (self.row_count + 1) + connects_to_row.map_or(0, |row| row + 1)
    }

    fn new_node(&mut self) -> usize {
        let node = self.cover.len();
        self.cover.push(f64::INFINITY);
        self.minimum.push(f64::INFINITY);
        self.left_child.push(-1);
        self.right_child.push(-1);
        self.connection_nodes += 1;
        node
    }

    fn insert(
        &mut self,
        node: i32,
        left: usize,
        right: usize,
        query_left: usize,
        query_right: usize,
        lane: f64,
    ) -> i32 {
        let current = if node == -1 {
            self.new_node() as i32
        } else {
            node
        };
        self.bump();
        if query_left <= left && right - 1 <= query_right {
            let index = current as usize;
            if lane < self.cover[index] {
                self.cover[index] = lane;
            }
            if lane < self.minimum[index] {
                self.minimum[index] = lane;
            }
            return current;
        }
        let middle = (left + right) >> 1;
        let index = current as usize;
        if query_left < middle {
            let child = self.insert(
                self.left_child[index],
                left,
                middle,
                query_left,
                query_right,
                lane,
            );
            self.left_child[index] = child;
        }
        if query_right >= middle {
            let child = self.insert(
                self.right_child[index],
                middle,
                right,
                query_left,
                query_right,
                lane,
            );
            self.right_child[index] = child;
        }
        let left_min = if self.left_child[index] == -1 {
            f64::INFINITY
        } else {
            self.minimum[self.left_child[index] as usize]
        };
        let right_min = if self.right_child[index] == -1 {
            f64::INFINITY
        } else {
            self.minimum[self.right_child[index] as usize]
        };
        self.minimum[index] = self.cover[index].min(left_min).min(right_min);
        current
    }

    fn first_covered_row(
        &mut self,
        node: i32,
        left: usize,
        right: usize,
        from: usize,
        inherited_cover: bool,
    ) -> usize {
        if node == -1 || right <= from {
            return usize::MAX;
        }
        self.bump();
        let index = node as usize;
        if !inherited_cover && self.minimum[index] == f64::INFINITY {
            return usize::MAX;
        }
        let covered = inherited_cover || self.cover[index] != f64::INFINITY;
        if covered {
            let row = left.max(from);
            if row < right {
                return row;
            }
        }
        if right - left == 1 {
            return usize::MAX;
        }
        let middle = (left + right) >> 1;
        let in_left = self.first_covered_row(self.left_child[index], left, middle, from, covered);
        if in_left != usize::MAX {
            return in_left;
        }
        self.first_covered_row(self.right_child[index], middle, right, from, covered)
    }

    fn lane_at(&mut self, node: i32, left: usize, right: usize, row: usize, inherited: f64) -> f64 {
        if node == -1 {
            return inherited;
        }
        self.bump();
        let index = node as usize;
        let lane = inherited.min(self.cover[index]);
        if right - left == 1 {
            return lane;
        }
        let middle = (left + right) >> 1;
        if row < middle {
            self.lane_at(self.left_child[index], left, middle, row, lane)
        } else {
            self.lane_at(self.right_child[index], middle, right, row, lane)
        }
    }
}

/// Row-range tree over compressed segments. Only segments whose row interval
/// intersects a window are collected; a frame never scans every row.
#[derive(Debug, Clone, Default, PartialEq)]
struct SegmentIndex {
    row_count: usize,
    child_left: Vec<i32>,
    child_right: Vec<i32>,
    item_head: Vec<i32>,
    item_next: Vec<i32>,
    item_branch: Vec<usize>,
    item_segment: Vec<usize>,
    item_order: Vec<usize>,
    root: i32,
    next_order: usize,
}

impl SegmentIndex {
    fn build(branches: &[LayoutBranch], row_count: usize) -> Self {
        let mut index = Self {
            row_count,
            child_left: Vec::new(),
            child_right: Vec::new(),
            item_head: Vec::new(),
            item_next: Vec::new(),
            item_branch: Vec::new(),
            item_segment: Vec::new(),
            item_order: Vec::new(),
            root: -1,
            next_order: 0,
        };
        for (branch_index, branch) in branches.iter().enumerate() {
            for (segment_index, segment) in branch.segments.iter().enumerate() {
                let (start, end) = match segment {
                    LayoutSegment::Run {
                        from_row, to_row, ..
                    } => (*from_row, *to_row),
                    LayoutSegment::Step { p1, p2, .. } => (p1.y.min(p2.y), p1.y.max(p2.y)),
                };
                if start < end {
                    let order = index.next_order;
                    index.next_order += 1;
                    index.root = index.add(
                        index.root,
                        0,
                        index.row_count,
                        start,
                        end,
                        branch_index,
                        segment_index,
                        order,
                    );
                }
            }
        }
        index
    }

    fn query(&self, first: usize, last: usize) -> Vec<(usize, usize)> {
        if first >= last || self.row_count == 0 || self.root == -1 {
            return Vec::new();
        }
        let mut found = Vec::new();
        self.collect(self.root, 0, self.row_count, first, last, &mut found);
        found.sort_by_key(|&item| self.item_order[item]);
        let mut out = Vec::new();
        let mut last_order = None;
        for item in found {
            let order = self.item_order[item];
            if last_order == Some(order) {
                continue;
            }
            last_order = Some(order);
            out.push((self.item_branch[item], self.item_segment[item]));
        }
        out
    }

    fn new_node(&mut self) -> i32 {
        let node = self.child_left.len();
        self.child_left.push(-1);
        self.child_right.push(-1);
        self.item_head.push(-1);
        node as i32
    }

    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        node: i32,
        left: usize,
        right: usize,
        query_left: usize,
        query_right: usize,
        branch: usize,
        segment: usize,
        order: usize,
    ) -> i32 {
        let current = if node == -1 { self.new_node() } else { node };
        if query_left <= left && right <= query_right {
            let index = current as usize;
            let item = self.item_branch.len();
            self.item_branch.push(branch);
            self.item_segment.push(segment);
            self.item_order.push(order);
            self.item_next.push(self.item_head[index]);
            self.item_head[index] = item as i32;
            return current;
        }
        let middle = (left + right) >> 1;
        let index = current as usize;
        if query_left < middle {
            let child = self.add(
                self.child_left[index],
                left,
                middle,
                query_left,
                query_right,
                branch,
                segment,
                order,
            );
            self.child_left[index] = child;
        }
        if query_right > middle {
            let child = self.add(
                self.child_right[index],
                middle,
                right,
                query_left,
                query_right,
                branch,
                segment,
                order,
            );
            self.child_right[index] = child;
        }
        current
    }

    fn collect(
        &self,
        node: i32,
        left: usize,
        right: usize,
        first: usize,
        last: usize,
        out: &mut Vec<usize>,
    ) {
        if node == -1 || right <= first || left >= last {
            return;
        }
        let index = node as usize;
        let mut item = self.item_head[index];
        while item != -1 {
            out.push(item as usize);
            item = self.item_next[item as usize];
        }
        if right - left == 1 {
            return;
        }
        let middle = (left + right) >> 1;
        self.collect(self.child_left[index], left, middle, first, last, out);
        self.collect(self.child_right[index], middle, right, first, last, out);
    }
}
