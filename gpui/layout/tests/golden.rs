//! Golden parity tests against the TypeScript source of truth.
//!
//! `gpui/tests/fixtures/graph-layout-golden.json` is the retained golden
//! fixture exported by the reference implementation's real layout functions.
//! Nothing here re-implements an expected value by hand.

use std::path::PathBuf;

use treering_core::types::{GraphResult, RepoState};
use treering_graph::{
    BranchPath, BranchStyle, GraphGrid, GraphSettings, InlineInsertion, LayoutBranch, LayoutCommit,
    Span, branch_paths, build_graph_layout, build_graph_layout_with_diagnostics, content_height,
    graph_options, graph_rows, graph_window, insertion_bridge, insertion_row_offset,
    layout_graph_rows, row_top, visible_rows,
};
use serde::Deserialize;
use serde_json::Value;

fn golden_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/graph-layout-golden.json")
}

fn load_golden() -> GoldenDocument {
    let text = std::fs::read_to_string(golden_path()).expect("read graph-layout-golden.json");
    serde_json::from_str(&text).expect("parse graph-layout-golden.json")
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoldenDocument {
    graph_grid: GraphGrid,
    cases: Vec<GoldenCase>,
    #[serde(default)]
    edge_cases: Vec<GoldenCase>,
    graph_options_cases: Vec<OptionsCase>,
    virtual_layout: VirtualLayoutGolden,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GoldenCase {
    name: String,
    head: Option<String>,
    commits: Vec<LayoutCommit>,
    layout: Value,
    paths: PathsGolden,
    #[serde(default)]
    windows: Vec<WindowGolden>,
    result: Option<GraphResult>,
    rows: Option<Value>,
    #[serde(default, rename = "layoutDigest")]
    layout_digest: Option<LayoutDigestGolden>,
    #[serde(default)]
    fractional_paths: Option<FractionalPathsGolden>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PathsGolden {
    rounded: Vec<Vec<BranchPath>>,
    angular: Vec<Vec<BranchPath>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FractionalPathsGolden {
    grid: GraphGrid,
    rounded: Vec<Vec<BranchPath>>,
    angular: Vec<Vec<BranchPath>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutDigestGolden {
    algorithm: String,
    hex: String,
    vertices: usize,
    branches: usize,
    segments: usize,
    lanes: usize,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WindowGolden {
    name: String,
    rows: Span,
    lanes: Span,
    branches: Vec<LayoutBranch>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OptionsCase {
    name: String,
    settings: GraphSettings,
    repo: Option<RepoState>,
    include_remote: Option<bool>,
    options: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VirtualLayoutGolden {
    constants: VirtualConstants,
    row_top: Vec<RowTopCase>,
    content_height: Vec<ContentHeightCase>,
    insertion_row_offset: Vec<OffsetCase>,
    visible_rows: Vec<VisibleRowsCase>,
    insertion_bridge: Vec<BridgeCase>,
    wide_span_projection: ProjectionCase,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VirtualConstants {
    row_count: usize,
    row_height: f64,
    gap: InlineInsertion,
    gap_top: f64,
    gap_bottom: f64,
    content_height: f64,
    grid: GraphGrid,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RowTopCase {
    index: usize,
    insertion: Option<InlineInsertion>,
    top: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ContentHeightCase {
    count: usize,
    insertion: Option<InlineInsertion>,
    height: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OffsetCase {
    index: usize,
    first: usize,
    insertion: Option<InlineInsertion>,
    offset: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct VisibleRowsCase {
    top: f64,
    height: f64,
    overscan: f64,
    insertion: Option<InlineInsertion>,
    result: Span,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BridgeCase {
    top: f64,
    height: f64,
    insertion: Option<InlineInsertion>,
    result: Option<Span>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectionCase {
    total: usize,
    tips: usize,
    head: String,
    rows: Span,
    lanes: Span,
    grid: GraphGrid,
    insertion: InlineInsertion,
    bridge: Option<Span>,
    layout_digest: LayoutDigestGolden,
    layout_summary: LayoutSummaryGolden,
    window: Vec<LayoutBranch>,
    projected_path: Vec<BranchPath>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LayoutSummaryGolden {
    lanes: usize,
    branches: usize,
    segments: usize,
}

#[test]
fn layout_cases_match_typescript() {
    let doc = load_golden();
    assert!(!doc.cases.is_empty());
    let mut all_cases: Vec<&GoldenCase> = doc.cases.iter().collect();
    all_cases.extend(doc.edge_cases.iter());
    for case in all_cases {
        let layout = build_graph_layout(&case.commits, case.head.as_deref());
        let actual = serde_json::to_value(&layout).expect("serialize layout");
        assert_eq!(actual, case.layout, "layout differs: {}", case.name);
        assert_eq!(layout.vertices.len(), case.commits.len(), "{}", case.name);

        if let Some(digest) = &case.layout_digest {
            assert_eq!(digest.algorithm, "fnv1a64");
            assert_eq!(digest.vertices, layout.vertices.len());
            assert_eq!(digest.branches, layout.branches.len());
            assert_eq!(digest.segments, layout.segment_count());
            assert_eq!(digest.lanes, layout.lanes);
            assert_eq!(fnv1a64(&layout_wire(&layout)), digest.hex);
        }

        let rounded: Vec<Vec<BranchPath>> = layout
            .branches
            .iter()
            .map(|branch| branch_paths(branch, doc.graph_grid, BranchStyle::Rounded, None))
            .collect();
        let angular: Vec<Vec<BranchPath>> = layout
            .branches
            .iter()
            .map(|branch| branch_paths(branch, doc.graph_grid, BranchStyle::Angular, None))
            .collect();
        assert_eq!(
            rounded, case.paths.rounded,
            "rounded paths differ: {}",
            case.name
        );
        assert_eq!(
            angular, case.paths.angular,
            "angular paths differ: {}",
            case.name
        );

        if let Some(fractional) = &case.fractional_paths {
            let rounded: Vec<Vec<BranchPath>> = layout
                .branches
                .iter()
                .map(|branch| branch_paths(branch, fractional.grid, BranchStyle::Rounded, None))
                .collect();
            let angular: Vec<Vec<BranchPath>> = layout
                .branches
                .iter()
                .map(|branch| branch_paths(branch, fractional.grid, BranchStyle::Angular, None))
                .collect();
            assert_eq!(
                rounded, fractional.rounded,
                "fractional rounded paths differ: {}",
                case.name
            );
            assert_eq!(
                angular, fractional.angular,
                "fractional angular paths differ: {}",
                case.name
            );
        }

        for window in &case.windows {
            let actual = graph_window(&layout, window.rows, window.lanes);
            assert_eq!(
                actual, window.branches,
                "window {} differs: {}",
                window.name, case.name
            );
        }
    }
}

#[test]
fn graph_rows_case_matches_typescript() {
    let doc = load_golden();
    let case = doc
        .cases
        .iter()
        .find(|case| case.result.is_some())
        .expect("golden graph-rows case");
    let result = case.result.as_ref().expect("result");
    let rows = graph_rows(result);
    let actual_rows = serde_json::to_value(&rows).expect("serialize rows");
    assert_eq!(
        actual_rows,
        case.rows.clone().expect("golden rows"),
        "display rows differ: {}",
        case.name
    );

    let commits = layout_graph_rows(&rows);
    assert_eq!(
        commits, case.commits,
        "layout adapter differs: {}",
        case.name
    );
    let layout = build_graph_layout(&commits, case.head.as_deref());
    assert_eq!(
        serde_json::to_value(&layout).expect("serialize layout"),
        case.layout,
        "adapted layout differs: {}",
        case.name
    );
}

#[test]
fn graph_options_cases_match_typescript() {
    let doc = load_golden();
    assert_eq!(doc.graph_options_cases.len(), 4);
    for case in &doc.graph_options_cases {
        let actual = graph_options(&case.settings, case.include_remote, case.repo.as_ref());
        let value = serde_json::to_value(&actual).expect("serialize options");
        assert_eq!(value, case.options, "options differ: {}", case.name);
    }
}

#[test]
fn virtual_layout_golden_matches_typescript() {
    let doc = load_golden();
    let virtual_layout = &doc.virtual_layout;
    let constants = &virtual_layout.constants;
    assert_eq!(
        content_height(
            constants.row_count,
            constants.row_height,
            Some(&constants.gap)
        ),
        constants.content_height
    );
    assert_eq!(
        constants.gap_top,
        (constants.gap.after_index + 1) as f64 * constants.row_height
    );
    assert_eq!(
        constants.gap_bottom,
        constants.gap_top + constants.gap.height
    );

    for case in &virtual_layout.row_top {
        assert_eq!(
            row_top(case.index, constants.row_height, case.insertion.as_ref()),
            case.top,
            "rowTop({})",
            case.index
        );
    }
    for case in &virtual_layout.content_height {
        assert_eq!(
            content_height(case.count, constants.row_height, case.insertion.as_ref()),
            case.height,
            "contentHeight({})",
            case.count
        );
    }
    for case in &virtual_layout.insertion_row_offset {
        assert_eq!(
            insertion_row_offset(case.index, case.first, case.insertion.as_ref()),
            case.offset,
            "insertionRowOffset({}, {})",
            case.index,
            case.first
        );
    }
    for case in &virtual_layout.visible_rows {
        assert_eq!(
            visible_rows(
                case.top,
                case.height,
                constants.row_count,
                constants.row_height,
                case.insertion.as_ref(),
                case.overscan,
            ),
            case.result,
            "visibleRows({}, {})",
            case.top,
            case.height
        );
    }
    for case in &virtual_layout.insertion_bridge {
        assert_eq!(
            insertion_bridge(
                case.top,
                case.height,
                constants.row_count,
                constants.row_height,
                case.insertion.as_ref(),
            ),
            case.result,
            "insertionBridge({}, {})",
            case.top,
            case.height
        );
    }
}

#[test]
fn wide_span_projection_and_work_are_bounded() {
    let doc = load_golden();
    let projection = &doc.virtual_layout.wide_span_projection;
    assert_eq!(doc.virtual_layout.constants.grid, projection.grid);
    let commits = wide_span_commits(projection.total, projection.tips);
    assert_eq!(projection.head, commits[projection.tips].hash);
    let (layout, diagnostics) =
        build_graph_layout_with_diagnostics(&commits, Some(&commits[projection.tips].hash));
    assert_eq!(layout.vertices.len(), projection.total);
    assert_eq!(layout.lanes, projection.tips + 1);
    assert_eq!(layout.branches.len(), projection.tips + 1);
    assert_eq!(diagnostics.emitted_segments, layout.segment_count());

    let digest = &projection.layout_digest;
    assert_eq!(digest.algorithm, "fnv1a64");
    assert_eq!(digest.vertices, projection.total);
    assert_eq!(digest.branches, layout.branches.len());
    assert_eq!(digest.segments, layout.segment_count());
    assert_eq!(digest.lanes, layout.lanes);
    assert_eq!(fnv1a64(&layout_wire(&layout)), digest.hex);
    assert_eq!(digest.hex, "462d569b89516c0e");
    assert_eq!(projection.layout_summary.lanes, layout.lanes);
    assert_eq!(projection.layout_summary.branches, layout.branches.len());
    assert_eq!(projection.layout_summary.segments, layout.segment_count());

    let bridge = insertion_bridge(
        doc.virtual_layout.constants.gap_top,
        doc.virtual_layout.constants.gap.height,
        projection.total,
        doc.virtual_layout.constants.row_height,
        Some(&projection.insertion),
    );
    assert_eq!(bridge, projection.bridge);

    let rows = projection.rows;
    let window = graph_window(&layout, rows, projection.lanes);
    assert_eq!(window, projection.window);
    let gap = projection.insertion;
    let projected: Vec<BranchPath> = window
        .first()
        .map(|branch| {
            branch_paths(
                branch,
                projection.grid,
                BranchStyle::Rounded,
                Some(&|row: usize| {
                    row_top(row, doc.virtual_layout.constants.row_height, Some(&gap))
                        + projection.grid.offset_y
                }),
            )
        })
        .unwrap_or_default();
    assert_eq!(projected, projection.projected_path);

    let edges: usize = commits
        .iter()
        .map(|commit| commit.parent_hashes.len())
        .sum();
    let level = (projection.total as f64).log2().ceil() as usize + 1;
    let budget = projection.total + edges + projection.tips;
    assert!(diagnostics.vertex_visits <= 8 * budget);
    assert!(diagnostics.range_node_visits <= 64 * budget * level);
    assert!(diagnostics.connection_nodes <= 4 * budget * level);
    assert!(diagnostics.emitted_segments <= 4 * (projection.tips + 1));
    assert_eq!(diagnostics.emitted_segments, layout.segment_count());
}

fn layout_wire(layout: &treering_graph::GraphLayout) -> String {
    let mut out = format!("G{}\n", layout.lanes);
    for vertex in &layout.vertices {
        out.push_str(&format!(
            "V{},{},{},{},{}\n",
            vertex.x,
            vertex.colour,
            u8::from(vertex.current),
            u8::from(vertex.committed),
            u8::from(vertex.on_branch)
        ));
    }
    for branch in &layout.branches {
        out.push_str(&format!("B{}\n", branch.colour));
        for segment in &branch.segments {
            match segment {
                treering_graph::LayoutSegment::Run {
                    x,
                    from_row,
                    to_row,
                    locked_first,
                    committed,
                } => out.push_str(&format!(
                    "R{},{},{},{},{}\n",
                    x,
                    from_row,
                    to_row,
                    u8::from(*locked_first),
                    u8::from(*committed)
                )),
                treering_graph::LayoutSegment::Step {
                    p1,
                    p2,
                    locked_first,
                    committed,
                } => {
                    out.push_str(&format!(
                        "S{},{},{},{},{},{}\n",
                        p1.x,
                        p1.y,
                        p2.x,
                        p2.y,
                        u8::from(*locked_first),
                        u8::from(*committed)
                    ));
                }
            }
        }
    }
    out
}

fn fnv1a64(input: &str) -> String {
    let mut hash: u64 = 14695981039346656037;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1099511628211);
    }
    format!("{hash:016x}")
}

fn wide_span_commits(total: usize, tips: usize) -> Vec<LayoutCommit> {
    let last = total - 1;
    let last_hash = format!("commit-{last}");
    (0..total)
        .map(|index| {
            let parents = if index < tips {
                vec![last_hash.clone()]
            } else if index < last {
                vec![format!("commit-{}", index + 1)]
            } else {
                Vec::new()
            };
            LayoutCommit::new(format!("commit-{index}"), parents)
        })
        .collect()
}
