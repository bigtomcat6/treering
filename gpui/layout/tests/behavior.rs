//! Behaviour tests adapted from the TypeScript unit tests for the parts the
//! generated golden document does not freeze (clipping edge cases, invalid
//! insertions and path formatting).

use treering_graph::{
    BranchPath, BranchStyle, GraphGrid, InlineInsertion, LayoutBranch, LayoutCommit,
    LayoutSegment, Span, branch_paths, build_graph_layout, content_height, graph_window,
    insertion_row_offset, row_top,
};

#[test]
fn graph_window_clips_runs_and_keeps_steps_whole() {
    let linear = vec![
        LayoutCommit::new("a", vec!["b".into()]),
        LayoutCommit::new("b", vec!["c".into()]),
        LayoutCommit::new("c", vec!["d".into()]),
        LayoutCommit::new("d", vec!["e".into()]),
        LayoutCommit::new("e", vec![]),
    ];
    let layout = build_graph_layout(&linear, Some("a"));
    let window = graph_window(&layout, Span::new(1, 3), Span::new(0, 1));
    assert_eq!(window.len(), 1);
    assert_eq!(window[0].colour, 0);
    assert_eq!(window[0].segments.len(), 1);
    match window[0].segments[0] {
        treering_graph::LayoutSegment::Run {
            x,
            from_row,
            to_row,
            locked_first,
            committed,
        } => {
            assert_eq!(
                (x, from_row, to_row, locked_first, committed),
                (0, 1, 3, false, true)
            );
        }
        _ => panic!("expected clipped run"),
    }
    let grid = GraphGrid {
        x: 16.0,
        y: 24.0,
        offset_x: 8.0,
        offset_y: 12.0,
    };
    assert_eq!(
        branch_paths(&window[0], grid, BranchStyle::Rounded, None),
        vec![BranchPath {
            d: "M8,36.0L8,84.0".to_string(),
            committed: Some(true)
        }]
    );

    // A step crossing the lane window is returned whole.
    let merge = vec![
        LayoutCommit::new("m", vec!["a".into(), "b".into()]),
        LayoutCommit::new("a", vec!["c".into()]),
        LayoutCommit::new("b", vec!["c".into()]),
        LayoutCommit::new("c", vec![]),
    ];
    let layout = build_graph_layout(&merge, Some("m"));
    let window = graph_window(&layout, Span::new(0, 1), Span::new(0, 2));
    let crossing = window
        .iter()
        .find(|branch| branch.colour == 1)
        .expect("merge branch");
    assert_eq!(crossing.segments.len(), 1);
    assert!(matches!(
        crossing.segments[0],
        treering_graph::LayoutSegment::Step { .. }
    ));
}

#[test]
fn colours_reuse_the_lowest_free_number_only_after_the_end_row() {
    let commits = vec![
        LayoutCommit::new("a", vec!["d".into()]),
        LayoutCommit::new("b", vec!["d".into()]),
        LayoutCommit::new("c", vec!["d".into()]),
        LayoutCommit::new("d", vec![]),
        LayoutCommit::new("e", vec![]),
    ];
    let layout = build_graph_layout(&commits, Some("a"));
    let colours: Vec<usize> = layout.branches.iter().map(|branch| branch.colour).collect();
    assert_eq!(colours, [0, 1, 2, 1]);
}

#[test]
fn invalid_insertions_are_ignored_without_creating_a_second_gap() {
    let row_height = 32.0;
    let invalid = [
        InlineInsertion {
            after_index: -1,
            height: 320.0,
        },
        InlineInsertion {
            after_index: 100_000,
            height: 320.0,
        },
        InlineInsertion {
            after_index: 50_000,
            height: 0.0,
        },
        InlineInsertion {
            after_index: 50_000,
            height: f64::NAN,
        },
    ];
    for insertion in invalid {
        assert_eq!(
            row_top(50_001, row_height, Some(&insertion)),
            50_001.0 * row_height
        );
        assert_eq!(
            content_height(100_000, row_height, Some(&insertion)),
            100_000.0 * row_height
        );
        assert_eq!(insertion_row_offset(50_001, 0, Some(&insertion)), 0.0);
    }
    // rowTop does not require afterIndex < count (matching TS); contentHeight does.
    let trailing_anchor = InlineInsertion {
        after_index: 100_000,
        height: 320.0,
    };
    assert_eq!(
        row_top(100_001, row_height, Some(&trailing_anchor)),
        100_001.0 * row_height + 320.0
    );
    assert_eq!(
        content_height(100_000, row_height, Some(&trailing_anchor)),
        100_000.0 * row_height
    );
}

#[test]
fn path_formatting_matches_javascript_to_fixed_rounding() {
    let branch = LayoutBranch {
        colour: 0,
        segments: vec![LayoutSegment::Run {
            x: 0,
            from_row: 0,
            to_row: 1,
            locked_first: false,
            committed: true,
        }],
    };
    let grid = GraphGrid {
        x: 16.0,
        y: 24.0,
        offset_x: 8.5,
        offset_y: 12.25,
    };
    assert_eq!(
        branch_paths(&branch, grid, BranchStyle::Rounded, None),
        vec![BranchPath {
            d: "M9,12.3L9,36.3".to_string(),
            committed: Some(true)
        }]
    );
}

#[test]
fn empty_branch_path_keeps_typescript_null_committed() {
    // A single commit with no parents produces one branch with no segments; TS
    // pushes { d: '', committed: null } rather than inventing false.
    let layout = build_graph_layout(&[LayoutCommit::new("a", vec![])], None);
    assert_eq!(layout.branches.len(), 1);
    assert!(layout.branches[0].segments.is_empty());
    let grid = GraphGrid {
        x: 16.0,
        y: 24.0,
        offset_x: 8.0,
        offset_y: 12.0,
    };
    assert_eq!(
        branch_paths(&layout.branches[0], grid, BranchStyle::Rounded, None),
        vec![BranchPath {
            d: String::new(),
            committed: None
        }]
    );
}

#[test]
fn backward_parent_is_ignored_instead_of_hanging() {
    // Frozen TS processes C at row 1 with parent P at row 0 forever. Rust keeps
    // the forward layout and records the non-drawable edge.
    let commits = vec![
        LayoutCommit::new("P", vec![]),
        LayoutCommit::new("C", vec!["P".into()]),
    ];
    let (layout, _) = treering_graph::build_graph_layout_with_diagnostics(&commits, None);
    assert_eq!(layout.vertices.len(), 2);
    assert_eq!(layout.ignored_backward_parents(), 1);
    assert!(layout.branches.len() <= 2);
    assert!(layout.segment_count() <= 1);
    assert_eq!(layout.vertices[1].colour, 1);
}

#[test]
fn repository_topo_log_backward_parent_terminates() {
    let fixture = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/backward-parent-log34.txt");
    let text = std::fs::read_to_string(fixture).expect("log fixture");
    let commits: Vec<LayoutCommit> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next().expect("hash").to_string();
            LayoutCommit::new(hash, fields.map(str::to_string).collect())
        })
        .collect();
    assert_eq!(commits.len(), 34);

    // Run in a worker so a future regression fails instead of hanging the suite.
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let layout = build_graph_layout(&commits, None);
        let _ = sender.send((
            layout.vertices.len(),
            layout.ignored_backward_parents(),
            layout.segment_count(),
        ));
    });
    let (vertices, ignored, segments) = receiver
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("layout must terminate");
    assert_eq!(vertices, 34);
    assert_eq!(ignored, 1);
    assert!(segments > 0);
}
