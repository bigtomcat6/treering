//! Pure layout and rendering data for the read-only commit graph.
//!
//! Nothing in this crate depends on GPUI or a windowing system. The input is the
//! wire [`treering_core::types::GraphResult`] (or its `{hash, parentHashes}`
//! projection), and every output is either a plain structure or a `d` path string.
//!
//! The layout is the exact Rust port of the reference TypeScript graph layout:
//! compressed per-branch runs, the lazy next-column/connection range indices,
//! colour reuse and path string formatting all follow that source. The retained
//! golden fixture in `gpui/tests/fixtures` is the source of truth.
//!
//! One intentional difference is input validation: a parent row at or before its
//! child row cannot be drawn in a forward layout. The TS algorithm loops forever
//! on that input; Rust ignores those edges and reports the count through
//! [`GraphLayout::ignored_backward_parents`] without reordering rows.

mod graph_layout;
mod graph_options;
mod graph_rows;
mod virtual_layout;

pub use graph_layout::{
    BranchPath, BranchStyle, GraphGrid, GraphLayout, LayoutBranch, LayoutCommit, LayoutDiagnostics,
    LayoutLine, LayoutPoint, LayoutRun, LayoutSegment, LayoutVertex, branch_paths,
    build_graph_layout, build_graph_layout_with_diagnostics, graph_window,
};
pub use graph_options::{
    CommitOrderSetting, DateTypeSetting, EffectiveRepoOverrides, GraphSettings, InitialSelection,
    UNVERIFIED_CURRENT_BRANCH, effective_repo_overrides, graph_options, initial_selection,
    refresh_selection,
};
pub use graph_rows::{GraphRow, UNCOMMITTED_ROW_KEY, graph_rows, layout_graph_rows};
pub use virtual_layout::{
    InlineInsertion, active_insertion, content_height, insertion_bridge, insertion_row_offset,
    row_top, visible_rows,
};

/// Half-open index range used by windows and virtual layout. `last` is exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Span {
    pub first: usize,
    pub last: usize,
}

impl Span {
    pub const fn new(first: usize, last: usize) -> Self {
        Self { first, last }
    }
}
