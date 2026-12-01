//! Behaviour tests adapted from the TypeScript unit tests for the parts the
//! generated golden document does not freeze (selection rebinding, clipping
//! edge cases, invalid insertions).

use treering_core::types::{GraphResult, GraphSelection, RepoState};
use treering_graph::{
    BranchPath, BranchStyle, CommitOrderSetting, DateTypeSetting, GraphGrid, GraphSettings,
    InlineInsertion, LayoutBranch, LayoutCommit, LayoutSegment, Span, UNVERIFIED_CURRENT_BRANCH,
    branch_paths, build_graph_layout, content_height, graph_options, graph_window,
    initial_selection, insertion_row_offset, refresh_selection, row_top,
};
use serde_json::json;

fn settings() -> GraphSettings {
    GraphSettings {
        commit_order: CommitOrderSetting::Date,
        include_reflogs: false,
        only_follow_first_parent: false,
        show_checked_out_branch: false,
        show_specific_branches: Vec::new(),
        show_remote_branches: true,
        show_remote_heads: true,
        show_tags: true,
        show_commits_only_referenced_by_tags: true,
        show_stashes: true,
        show_uncommitted: true,
        show_untracked: true,
        use_mailmap: false,
        date_type: DateTypeSetting::AuthorDate,
    }
}

fn graph_result(head: serde_json::Value, refs: serde_json::Value) -> GraphResult {
    serde_json::from_value(json!({
        "queryId": "q",
        "head": head,
        "refs": refs,
        "branchOptions": [],
        "remotes": [],
        "selection": {"kind": "all"},
        "commits": [],
        "uncommitted": null,
        "requestedCount": 0,
        "moreCommitsAvailable": false,
        "limitReached": false,
        "warnings": [],
        "state": "ready"
    }))
    .expect("valid GraphResult")
}

fn reference(ref_id: &str, name: &str, kind: &str, oid: &str) -> serde_json::Value {
    json!({
        "refId": ref_id,
        "name": name,
        "type": kind,
        "commitOid": oid,
        "objectOid": oid,
        "symbolicTarget": null,
        "annotated": false,
        "remote": if kind == "remote" {
            serde_json::Value::String("origin".into())
        } else {
            serde_json::Value::Null
        }
    })
}

fn branch_selection(selection: &GraphSelection) -> (&[String], &[String], &[String]) {
    match selection {
        GraphSelection::Branches {
            ref_ids,
            names,
            globs,
        } => (ref_ids, names, globs),
        _ => panic!("expected branches selection"),
    }
}

#[test]
fn initial_selection_uses_proven_current_ref_and_request_names() {
    let mut values = settings();
    values.show_checked_out_branch = true;
    values.show_specific_branches = vec![
        "feature/x".to_string(),
        "feature/x".to_string(),
        "missing".to_string(),
    ];
    let result = graph_result(
        json!({"kind": "attached", "oid": "a", "branchName": "main"}),
        json!([
            reference("ref_main", "main", "head", "a"),
            reference("ref_feature", "feature/x", "head", "b")
        ]),
    );
    let selection = initial_selection(&result, &values, None);
    assert_eq!(selection.warning, None);
    let (ids, names, globs) = branch_selection(&selection.selection);
    assert_eq!(ids, ["ref_main"]);
    assert_eq!(names, ["feature/x"]);
    assert!(globs.is_empty());

    // A detached head is valid and never warns.
    let detached = graph_result(
        json!({"kind": "detached", "oid": "a", "branchName": null}),
        json!([reference("ref_feature", "feature/x", "head", "b")]),
    );
    assert_eq!(initial_selection(&detached, &values, None).warning, None);

    // An attached head without exactly one provable ref warns.
    let unproven = graph_result(
        json!({"kind": "attached", "oid": "a", "branchName": "main"}),
        json!([reference("ref_main", "main", "head", "b")]),
    );
    let warned = initial_selection(&unproven, &values, None);
    assert_eq!(warned.warning.as_deref(), Some(UNVERIFIED_CURRENT_BRANCH));

    // A detached head gets only the valid specific names.
    let detached_selection = initial_selection(&detached, &values, None);
    let (ids, names, _) = branch_selection(&detached_selection.selection);
    assert!(ids.is_empty());
    assert_eq!(names, ["feature/x"]);
}

#[test]
fn initial_selection_follows_repo_overrides_and_escapes_names() {
    let mut values = settings();
    values.show_checked_out_branch = true;
    values.show_specific_branches = vec!["global/feature".to_string()];
    let result = graph_result(
        json!({"kind": "attached", "oid": "a", "branchName": "main"}),
        json!([
            reference("ref_main", "main", "head", "a"),
            reference("ref_global", "global/feature", "head", "c"),
            reference("ref_escape", "a\\\\b", "head", "d")
        ]),
    );
    let repo = serde_json::from_value(json!({
        "name": null,
        "commitOrdering": "authorDate",
        "fileViewType": "list",
        "hideRemotes": [],
        "includeCommitsMentionedByReflogs": "default",
        "onlyFollowFirstParent": "default",
        "onRepoLoadShowCheckedOutBranch": "enabled",
        "onRepoLoadShowSpecificBranches": ["a\\b"],
        "showRemoteBranches": "default",
        "showStashes": "default",
        "showTags": "default",
        "issueLinkingConfig": null,
        "pullRequestConfig": null,
        "view": {}
    }))
    .expect("valid RepoState");
    let selection = initial_selection(&result, &values, Some(&repo));
    let (ids, names, _) = branch_selection(&selection.selection);
    assert_eq!(ids, ["ref_main"]);
    assert_eq!(names, ["a\\b"]);

    // The same repo commit ordering/file view feed the request composition.
    let options = graph_options(&values, None, Some(&repo));
    assert_eq!(
        options.order,
        treering_core::types::GraphOrder::AuthorDate
    );
    assert!(!options.first_parent);
    assert!(options.show_remote_branches);
    assert_eq!(options.hidden_remotes, Vec::<String>::new());

    // Disabling the current branch via the repo drops both intents.
    let repo_disabled: RepoState = serde_json::from_value(json!({
        "name": null,
        "commitOrdering": "default",
        "fileViewType": "default",
        "hideRemotes": [],
        "includeCommitsMentionedByReflogs": "default",
        "onlyFollowFirstParent": "default",
        "onRepoLoadShowCheckedOutBranch": "disabled",
        "onRepoLoadShowSpecificBranches": [],
        "showRemoteBranches": "default",
        "showStashes": "default",
        "showTags": "default",
        "issueLinkingConfig": null,
        "pullRequestConfig": null,
        "view": {}
    }))
    .expect("valid RepoState");
    assert_eq!(
        initial_selection(&result, &values, Some(&repo_disabled)).selection,
        GraphSelection::All
    );
}

#[test]
fn refresh_selection_rebinds_identity_and_keeps_original_intent() {
    let previous = graph_result(
        json!({"kind": "attached", "oid": "a", "branchName": "main"}),
        json!([
            reference("old_main", "main", "head", "a"),
            reference("old_feature", "feature/x", "head", "b")
        ]),
    );
    let next = graph_result(
        json!({"kind": "attached", "oid": "a", "branchName": "main"}),
        json!([
            reference("new_main", "main", "head", "a"),
            reference("new_feature", "feature/x", "head", "b")
        ]),
    );
    let sent = GraphSelection::Branches {
        ref_ids: vec!["old_main".into(), "old_feature".into(), "missing".into()],
        names: vec!["keep/name".into()],
        globs: vec!["heads/*".into()],
    };
    let rebound = refresh_selection(&sent, &previous.refs, &next).expect("rebound");
    let (ids, names, globs) = branch_selection(&rebound);
    assert_eq!(ids, ["new_main", "new_feature"]);
    assert_eq!(names, ["keep/name"]);
    assert_eq!(globs, ["heads/*"]);

    // No identity and no names/globs is the "nothing left" result.
    let empty = GraphSelection::Branches {
        ref_ids: vec!["missing".into()],
        names: Vec::new(),
        globs: Vec::new(),
    };
    assert_eq!(refresh_selection(&empty, &previous.refs, &next), None);
    assert_eq!(
        refresh_selection(&GraphSelection::All, &[], &next),
        Some(GraphSelection::All)
    );
    assert_eq!(
        refresh_selection(&GraphSelection::Head, &[], &next),
        Some(GraphSelection::Head)
    );
}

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
