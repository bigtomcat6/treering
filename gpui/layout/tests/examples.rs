use treering_graph::{Commit, Layout, LayoutError, NodeId, Row, Segment, SegmentPart, Uncommitted};

type Id = &'static str;

fn c(id: Id, parents: &[Id]) -> Commit<Id> {
    Commit {
        id,
        parents: parents.to_vec(),
    }
}

fn n(id: Id) -> NodeId<Id> {
    NodeId::Commit(id)
}

const U: NodeId<Id> = NodeId::Uncommitted;

fn s(
    part: SegmentPart,
    start_column: usize,
    end_column: usize,
    child: NodeId<Id>,
    parent: Id,
    color_index: usize,
) -> Segment<Id> {
    Segment {
        part,
        start_column,
        end_column,
        child,
        parent,
        color_index,
    }
}

fn incoming(
    start_column: usize,
    end_column: usize,
    child: NodeId<Id>,
    parent: Id,
    color_index: usize,
) -> Segment<Id> {
    s(
        SegmentPart::Incoming,
        start_column,
        end_column,
        child,
        parent,
        color_index,
    )
}

fn through(
    start_column: usize,
    end_column: usize,
    child: NodeId<Id>,
    parent: Id,
    color_index: usize,
) -> Segment<Id> {
    s(
        SegmentPart::Through,
        start_column,
        end_column,
        child,
        parent,
        color_index,
    )
}

fn outgoing(
    start_column: usize,
    end_column: usize,
    child: NodeId<Id>,
    parent: Id,
    color_index: usize,
) -> Segment<Id> {
    s(
        SegmentPart::Outgoing,
        start_column,
        end_column,
        child,
        parent,
        color_index,
    )
}

fn r(node: NodeId<Id>, node_column: usize, segments: Vec<Segment<Id>>) -> Row<Id> {
    Row {
        node,
        node_column,
        segments,
    }
}

#[test]
fn case_01_empty() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(layout.append(&[]).unwrap(), vec![]);
    assert_eq!(
        layout.append(&[c("A", &[])]).unwrap(),
        vec![r(n("A"), 0, vec![])]
    );
    assert_eq!(layout.append(&[]).unwrap(), vec![]);
    assert_eq!(
        layout.append(&[c("B", &[])]).unwrap(),
        vec![r(n("B"), 0, vec![])]
    );
    assert_eq!(layout.append(&[]).unwrap(), vec![]);
}

#[test]
fn case_02_linear() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[c("A", &["B"]), c("B", &["C"]), c("C", &[])])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("A"), 0, vec![outgoing(0, 0, n("A"), "B", 0)]),
            r(
                n("B"),
                0,
                vec![
                    incoming(0, 0, n("A"), "B", 0),
                    outgoing(0, 0, n("B"), "C", 0),
                ],
            ),
            r(n("C"), 0, vec![incoming(0, 0, n("B"), "C", 0)]),
        ]
    );
}

#[test]
fn case_03_fork() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[c("L", &["R"]), c("Q", &["R"]), c("R", &[])])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("L"), 0, vec![outgoing(0, 0, n("L"), "R", 0)]),
            r(
                n("Q"),
                1,
                vec![
                    through(0, 0, n("L"), "R", 0),
                    outgoing(1, 0, n("Q"), "R", 0),
                ],
            ),
            r(
                n("R"),
                0,
                vec![
                    incoming(0, 0, n("L"), "R", 0),
                    incoming(0, 0, n("Q"), "R", 0),
                ],
            ),
        ]
    );
}

#[test]
fn case_04_diamond_merge() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[
            c("M", &["A", "B"]),
            c("A", &["R"]),
            c("B", &["R"]),
            c("R", &[]),
        ])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(
                n("M"),
                0,
                vec![
                    outgoing(0, 0, n("M"), "A", 0),
                    outgoing(0, 1, n("M"), "B", 1),
                ],
            ),
            r(
                n("A"),
                0,
                vec![
                    incoming(0, 0, n("M"), "A", 0),
                    through(1, 1, n("M"), "B", 1),
                    outgoing(0, 0, n("A"), "R", 0),
                ],
            ),
            r(
                n("B"),
                1,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    incoming(1, 1, n("M"), "B", 1),
                    outgoing(1, 0, n("B"), "R", 0),
                ],
            ),
            r(
                n("R"),
                0,
                vec![
                    incoming(0, 0, n("A"), "R", 0),
                    incoming(0, 0, n("B"), "R", 0),
                ],
            ),
        ]
    );
}

#[test]
fn case_05_merge_of_a_merge() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[
            c("N", &["M", "Y"]),
            c("M", &["A", "X"]),
            c("A", &["R"]),
            c("Y", &["R"]),
            c("X", &["R"]),
            c("R", &[]),
        ])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(
                n("N"),
                0,
                vec![
                    outgoing(0, 0, n("N"), "M", 0),
                    outgoing(0, 1, n("N"), "Y", 1),
                ],
            ),
            r(
                n("M"),
                0,
                vec![
                    incoming(0, 0, n("N"), "M", 0),
                    through(1, 1, n("N"), "Y", 1),
                    outgoing(0, 0, n("M"), "A", 0),
                    outgoing(0, 2, n("M"), "X", 2),
                ],
            ),
            r(
                n("A"),
                0,
                vec![
                    incoming(0, 0, n("M"), "A", 0),
                    through(1, 1, n("N"), "Y", 1),
                    through(2, 2, n("M"), "X", 2),
                    outgoing(0, 0, n("A"), "R", 0),
                ],
            ),
            r(
                n("Y"),
                1,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    incoming(1, 1, n("N"), "Y", 1),
                    through(2, 2, n("M"), "X", 2),
                    outgoing(1, 0, n("Y"), "R", 0),
                ],
            ),
            r(
                n("X"),
                2,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    through(0, 0, n("Y"), "R", 0),
                    incoming(2, 2, n("M"), "X", 2),
                    outgoing(2, 0, n("X"), "R", 0),
                ],
            ),
            r(
                n("R"),
                0,
                vec![
                    incoming(0, 0, n("A"), "R", 0),
                    incoming(0, 0, n("Y"), "R", 0),
                    incoming(0, 0, n("X"), "R", 0),
                ],
            ),
        ]
    );
}

#[test]
fn case_06_octopus() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[
            c("O", &["A", "B", "C", "D"]),
            c("A", &["R"]),
            c("B", &["R"]),
            c("C", &["R"]),
            c("D", &["R"]),
            c("R", &[]),
        ])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(
                n("O"),
                0,
                vec![
                    outgoing(0, 0, n("O"), "A", 0),
                    outgoing(0, 1, n("O"), "B", 1),
                    outgoing(0, 2, n("O"), "C", 2),
                    outgoing(0, 3, n("O"), "D", 3),
                ],
            ),
            r(
                n("A"),
                0,
                vec![
                    incoming(0, 0, n("O"), "A", 0),
                    through(1, 1, n("O"), "B", 1),
                    through(2, 2, n("O"), "C", 2),
                    through(3, 3, n("O"), "D", 3),
                    outgoing(0, 0, n("A"), "R", 0),
                ],
            ),
            r(
                n("B"),
                1,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    incoming(1, 1, n("O"), "B", 1),
                    through(2, 2, n("O"), "C", 2),
                    through(3, 3, n("O"), "D", 3),
                    outgoing(1, 0, n("B"), "R", 0),
                ],
            ),
            r(
                n("C"),
                2,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    through(0, 0, n("B"), "R", 0),
                    incoming(2, 2, n("O"), "C", 2),
                    through(3, 3, n("O"), "D", 3),
                    outgoing(2, 0, n("C"), "R", 0),
                ],
            ),
            r(
                n("D"),
                3,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    through(0, 0, n("B"), "R", 0),
                    through(0, 0, n("C"), "R", 0),
                    incoming(3, 3, n("O"), "D", 3),
                    outgoing(3, 0, n("D"), "R", 0),
                ],
            ),
            r(
                n("R"),
                0,
                vec![
                    incoming(0, 0, n("A"), "R", 0),
                    incoming(0, 0, n("B"), "R", 0),
                    incoming(0, 0, n("C"), "R", 0),
                    incoming(0, 0, n("D"), "R", 0),
                ],
            ),
        ]
    );
}

#[test]
fn case_07_multiple_roots() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[c("H", &["A"]), c("X", &[]), c("A", &[]), c("Y", &[])])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("H"), 0, vec![outgoing(0, 0, n("H"), "A", 0)]),
            r(n("X"), 1, vec![through(0, 0, n("H"), "A", 0)]),
            r(n("A"), 0, vec![incoming(0, 0, n("H"), "A", 0)]),
            r(n("Y"), 0, vec![]),
        ]
    );
}

#[test]
fn case_08_missing_parent_and_page_join() {
    let page = [c("M", &["Z"]), c("A", &[])];
    let expected_prefix = vec![
        r(n("M"), 0, vec![outgoing(0, 0, n("M"), "Z", 0)]),
        r(n("A"), 1, vec![through(0, 0, n("M"), "Z", 0)]),
    ];

    let (mut stopped, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(stopped.append(&page).unwrap(), expected_prefix);
    assert_eq!(stopped.append(&[]).unwrap(), vec![]);

    let (mut joined, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(joined.append(&page).unwrap(), expected_prefix);
    assert_eq!(
        joined.append(&[c("Z", &[])]).unwrap(),
        vec![r(n("Z"), 0, vec![incoming(0, 0, n("M"), "Z", 0)])]
    );
}

#[test]
fn case_09_uncommitted_with_head() {
    let (mut layout, first) = Layout::new(false, Some(Uncommitted { parent: Some("H") }));
    assert_eq!(first, Some(r(U, 0, vec![outgoing(0, 0, U, "H", 0)])));
    let rows = layout
        .append(&[c("X", &[]), c("H", &["R"]), c("R", &[])])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("X"), 1, vec![through(0, 0, U, "H", 0)]),
            r(
                n("H"),
                0,
                vec![incoming(0, 0, U, "H", 0), outgoing(0, 0, n("H"), "R", 0),],
            ),
            r(n("R"), 0, vec![incoming(0, 0, n("H"), "R", 0)]),
        ]
    );
}

#[test]
fn case_10_unborn_no_head() {
    let (mut layout, first) = Layout::new(false, Some(Uncommitted { parent: None }));
    assert_eq!(first, Some(r(U, 0, vec![])));
    assert_eq!(layout.append(&[]).unwrap(), vec![]);
    assert_eq!(
        layout.append(&[c("A", &[])]).unwrap(),
        vec![r(n("A"), 0, vec![])]
    );
    assert_eq!(
        layout.append(&[c("B", &[])]).unwrap(),
        vec![r(n("B"), 0, vec![])]
    );
}

#[test]
fn case_11_first_parent_only() {
    let (mut layout, first) = Layout::new(true, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[
            c("M", &["A", "B"]),
            c("A", &["R"]),
            c("B", &["R"]),
            c("R", &[]),
        ])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("M"), 0, vec![outgoing(0, 0, n("M"), "A", 0)]),
            r(
                n("A"),
                0,
                vec![
                    incoming(0, 0, n("M"), "A", 0),
                    outgoing(0, 0, n("A"), "R", 0),
                ],
            ),
            r(
                n("B"),
                1,
                vec![
                    through(0, 0, n("A"), "R", 0),
                    outgoing(1, 0, n("B"), "R", 0),
                ],
            ),
            r(
                n("R"),
                0,
                vec![
                    incoming(0, 0, n("A"), "R", 0),
                    incoming(0, 0, n("B"), "R", 0),
                ],
            ),
        ]
    );
}

#[test]
fn case_12_color_on_lane_reuse() {
    let (mut layout, first) = Layout::new(false, None);
    assert!(first.is_none());
    let rows = layout
        .append(&[c("H", &["A"]), c("A", &[]), c("X", &["Y"]), c("Y", &[])])
        .unwrap();
    assert_eq!(
        rows,
        vec![
            r(n("H"), 0, vec![outgoing(0, 0, n("H"), "A", 0)]),
            r(n("A"), 0, vec![incoming(0, 0, n("H"), "A", 0)]),
            r(n("X"), 0, vec![outgoing(0, 0, n("X"), "Y", 1)]),
            r(n("Y"), 0, vec![incoming(0, 0, n("X"), "Y", 1)]),
        ]
    );
}

#[test]
fn case_13_parent_above_child() {
    let (mut same_page, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        same_page
            .append(&[c("P", &[]), c("C", &["P"])])
            .unwrap_err(),
        LayoutError::ParentAboveChild {
            child: "C",
            parent: "P",
            row: 1,
        }
    );

    let (mut later_page, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        later_page.append(&[c("P", &[])]).unwrap(),
        vec![r(n("P"), 0, vec![])]
    );
    assert_eq!(
        later_page.append(&[c("C", &["P"])]).unwrap_err(),
        LayoutError::ParentAboveChild {
            child: "C",
            parent: "P",
            row: 1,
        }
    );

    let (mut full, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        full.append(&[c("P", &[]), c("C", &["F", "P"]), c("F", &[])])
            .unwrap_err(),
        LayoutError::ParentAboveChild {
            child: "C",
            parent: "P",
            row: 1,
        }
    );

    let (mut first_only, first) = Layout::new(true, None);
    assert!(first.is_none());
    assert_eq!(
        first_only
            .append(&[c("P", &[]), c("C", &["F", "P"]), c("F", &[])])
            .unwrap(),
        vec![
            r(n("P"), 0, vec![]),
            r(n("C"), 0, vec![outgoing(0, 0, n("C"), "F", 0)]),
            r(n("F"), 0, vec![incoming(0, 0, n("C"), "F", 0)]),
        ]
    );

    let (mut after_uncommitted, uncommitted) =
        Layout::new(false, Some(Uncommitted { parent: None }));
    assert_eq!(uncommitted, Some(r(U, 0, vec![])));
    assert_eq!(
        after_uncommitted.append(&[c("P", &[])]).unwrap(),
        vec![r(n("P"), 0, vec![])]
    );
    assert_eq!(
        after_uncommitted.append(&[c("C", &["P"])]).unwrap_err(),
        LayoutError::ParentAboveChild {
            child: "C",
            parent: "P",
            row: 2,
        }
    );
}

#[test]
fn case_14_duplicate_and_self_ids() {
    let (mut same_page, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        same_page.append(&[c("A", &[]), c("A", &[])]).unwrap_err(),
        LayoutError::DuplicateCommit { id: "A", row: 1 }
    );

    let (mut across_pages, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        across_pages.append(&[c("A", &[])]).unwrap(),
        vec![r(n("A"), 0, vec![])]
    );
    assert_eq!(
        across_pages.append(&[c("A", &[])]).unwrap_err(),
        LayoutError::DuplicateCommit { id: "A", row: 1 }
    );

    let (mut duplicate_parent, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        duplicate_parent
            .append(&[c("A", &["B", "B"]), c("B", &[])])
            .unwrap_err(),
        LayoutError::DuplicateParent {
            child: "A",
            parent: "B",
            row: 0,
        }
    );

    let (mut duplicate_parent_first_only, first) = Layout::new(true, None);
    assert!(first.is_none());
    assert_eq!(
        duplicate_parent_first_only
            .append(&[c("A", &["B", "B"]), c("B", &[])])
            .unwrap(),
        vec![
            r(n("A"), 0, vec![outgoing(0, 0, n("A"), "B", 0)]),
            r(n("B"), 0, vec![incoming(0, 0, n("A"), "B", 0)]),
        ]
    );

    let (mut self_parent, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        self_parent.append(&[c("A", &["A"])]).unwrap_err(),
        LayoutError::SelfParent { id: "A", row: 0 }
    );

    let (mut discarded_self, first) = Layout::new(false, None);
    assert!(first.is_none());
    assert_eq!(
        discarded_self
            .append(&[c("A", &["B", "A"]), c("B", &[])])
            .unwrap_err(),
        LayoutError::SelfParent { id: "A", row: 0 }
    );

    let (mut discarded_self_first_only, first) = Layout::new(true, None);
    assert!(first.is_none());
    assert_eq!(
        discarded_self_first_only
            .append(&[c("A", &["B", "A"]), c("B", &[])])
            .unwrap(),
        vec![
            r(n("A"), 0, vec![outgoing(0, 0, n("A"), "B", 0)]),
            r(n("B"), 0, vec![incoming(0, 0, n("A"), "B", 0)]),
        ]
    );

    let (mut self_first_only, first) = Layout::new(true, None);
    assert!(first.is_none());
    assert_eq!(
        self_first_only.append(&[c("A", &["A"])]).unwrap_err(),
        LayoutError::SelfParent { id: "A", row: 0 }
    );
}

#[test]
fn case_15_atomic_rejection() {
    let full_input = [c("A", &["B"]), c("B", &["C"]), c("C", &[])];

    let (mut one_shot, first) = Layout::new(false, None);
    assert!(first.is_none());
    let expected = one_shot.append(&full_input).unwrap();

    let (mut paged, first) = Layout::new(false, None);
    assert!(first.is_none());
    let mut actual = paged.append(&[c("A", &["B"])]).unwrap();
    assert_eq!(
        paged.append(&[c("B", &["C"]), c("X", &["A"])]).unwrap_err(),
        LayoutError::ParentAboveChild {
            child: "X",
            parent: "A",
            row: 2,
        }
    );
    assert_eq!(paged.append(&[]).unwrap(), vec![]);
    actual.extend(paged.append(&[c("B", &["C"]), c("C", &[])]).unwrap());

    assert_eq!(actual, expected);
}
