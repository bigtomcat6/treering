use std::collections::{BTreeMap, HashMap, HashSet};

use proptest::prelude::*;
use treering_graph::{Commit, Layout, LayoutError, NodeId, Row, Segment, SegmentPart, Uncommitted};

#[derive(Clone, Debug)]
struct Input {
    n: usize,
    absent_count: usize,
    parents: Vec<Vec<usize>>,
    has_u: bool,
    u_parent: Option<usize>,
    first_parent_only: bool,
    cuts: Vec<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct EdgeKey {
    child: NodeId<usize>,
    parent: usize,
}

#[derive(Clone, Debug)]
struct ExpectedEdge {
    key: EdgeKey,
    child_row: usize,
    parent_row: Option<usize>,
}

fn input_strategy() -> impl Strategy<Value = Input> {
    (0usize..=30, 0usize..=4).prop_flat_map(|(n, absent_count)| {
        (
            prop::collection::vec(prop::collection::vec(0usize..40, 0..=4), n),
            prop::collection::vec(0usize..=n, 0..=35),
            0u8..=2,
            0usize..40,
            any::<bool>(),
        )
            .prop_map(
                move |(raw_parents, mut cuts, u_mode, u_raw, first_parent_only)| {
                    cuts.push(0);
                    cuts.push(n);
                    cuts.sort_unstable();

                    let parents: Vec<Vec<usize>> = raw_parents
                        .into_iter()
                        .enumerate()
                        .map(|(row, raws)| {
                            let mut candidates: Vec<usize> = (row + 1..n).collect();
                            candidates.extend(n..n + absent_count);
                            let mut parents = Vec::new();
                            for raw in raws {
                                if candidates.is_empty() {
                                    break;
                                }
                                let candidate = candidates[raw % candidates.len()];
                                if !parents.contains(&candidate) {
                                    parents.push(candidate);
                                }
                                if parents.len() == 4 {
                                    break;
                                }
                            }
                            parents
                        })
                        .collect();
                    let (has_u, u_parent) = match u_mode {
                        0 => (false, None),
                        1 => (true, None),
                        _ => {
                            let total = n + absent_count;
                            if total == 0 {
                                (true, None)
                            } else {
                                (true, Some(u_raw % total))
                            }
                        }
                    };
                    Input {
                        n,
                        absent_count,
                        parents,
                        has_u,
                        u_parent,
                        first_parent_only,
                        cuts,
                    }
                },
            )
    })
}

fn commits(input: &Input) -> Vec<Commit<usize>> {
    (0..input.n)
        .map(|id| Commit {
            id,
            parents: input.parents[id].clone(),
        })
        .collect()
}

fn make_layout(input: &Input) -> (Layout<usize>, Option<Row<usize>>) {
    Layout::new(
        input.first_parent_only,
        input.has_u.then_some(Uncommitted {
            parent: input.u_parent,
        }),
    )
}

fn retained_parents(input: &Input, row: usize) -> Vec<usize> {
    if input.first_parent_only {
        input.parents[row].iter().take(1).copied().collect()
    } else {
        input.parents[row].clone()
    }
}

fn row_parents(input: &Input, row: usize) -> Vec<usize> {
    let offset = usize::from(input.has_u);
    if input.has_u && row == 0 {
        input.u_parent.into_iter().collect()
    } else {
        retained_parents(input, row - offset)
    }
}

fn run_one_shot(input: &Input) -> Vec<Row<usize>> {
    let (mut layout, first) = make_layout(input);
    let mut rows = Vec::new();
    if let Some(first) = first {
        rows.push(first);
    }
    rows.extend(layout.append(&commits(input)).unwrap());
    rows
}

fn run_paged(input: &Input) -> Vec<Row<usize>> {
    let (mut layout, first) = make_layout(input);
    let mut rows = Vec::new();
    if let Some(first) = first {
        rows.push(first);
    }
    let commits = commits(input);
    let mut position = 0;
    for cut in &input.cuts {
        assert!(*cut <= input.n);
        assert!(*cut >= position);
        rows.extend(layout.append(&commits[position..*cut]).unwrap());
        position = *cut;
    }
    assert_eq!(position, input.n);
    rows.extend(layout.append(&[]).unwrap());
    rows
}

fn run_prefix(input: &Input, rows: usize) -> Vec<Row<usize>> {
    let (mut layout, first) = make_layout(input);
    let mut output = Vec::new();
    if let Some(first) = first {
        output.push(first);
    }
    output.extend(layout.append(&commits(input)[..rows]).unwrap());
    output
}

fn smallest_free(columns: impl Iterator<Item = usize>) -> usize {
    let used: HashSet<usize> = columns.collect();
    (0..).find(|column| !used.contains(column)).unwrap()
}

fn assert_distinct_columns(boundary: &BTreeMap<usize, usize>) {
    let mut by_column = HashMap::new();
    for (&parent, &column) in boundary {
        if let Some(other) = by_column.insert(column, parent) {
            assert_eq!(other, parent, "two targets share column {column}");
        }
    }
}

fn check_rows(input: &Input, rows: &[Row<usize>]) {
    let offset = usize::from(input.has_u);
    assert_eq!(rows.len(), offset + input.n);

    if input.has_u {
        assert_eq!(rows[0].node, NodeId::Uncommitted);
    } else {
        assert!(rows
            .iter()
            .all(|row| matches!(&row.node, NodeId::Commit(_))));
    }
    for id in 0..input.n {
        assert_eq!(rows[offset + id].node, NodeId::Commit(id));
    }

    let mut edges = Vec::new();
    for id in 0..input.n {
        for parent in retained_parents(input, id) {
            let parent_row = (parent < input.n).then_some(offset + parent);
            assert!(parent_row.is_none_or(|row| row > offset + id));
            edges.push(ExpectedEdge {
                key: EdgeKey {
                    child: NodeId::Commit(id),
                    parent,
                },
                child_row: offset + id,
                parent_row,
            });
        }
    }
    if let Some(parent) = input.u_parent {
        let parent_row = (parent < input.n).then_some(offset + parent);
        assert!(parent_row.is_none_or(|row| row > 0));
        edges.push(ExpectedEdge {
            key: EdgeKey {
                child: NodeId::Uncommitted,
                parent,
            },
            child_row: 0,
            parent_row,
        });
    }

    let mut keys = HashSet::new();
    for edge in &edges {
        assert!(keys.insert(edge.key.clone()), "duplicate expected edge");
    }

    let last_row = rows.len().saturating_sub(1);
    let mut groups: HashMap<EdgeKey, Vec<(usize, Segment<usize>)>> = HashMap::new();
    for (row_index, row) in rows.iter().enumerate() {
        for segment in &row.segments {
            groups
                .entry(EdgeKey {
                    child: segment.child.clone(),
                    parent: segment.parent,
                })
                .or_default()
                .push((row_index, segment.clone()));
        }
    }
    assert_eq!(groups.len(), edges.len());
    for edge in &edges {
        assert!(
            groups.contains_key(&edge.key),
            "missing edge {:?}",
            edge.key
        );
    }

    let mut parent_colors: HashMap<usize, usize> = HashMap::new();
    for row in rows {
        for segment in &row.segments {
            if let Some(previous) = parent_colors.insert(segment.parent, segment.color_index) {
                assert_eq!(
                    previous, segment.color_index,
                    "lane {} changed color",
                    segment.parent
                );
            }
        }
    }

    for edge in &edges {
        let segments = groups.get(&edge.key).unwrap();
        let end = edge.parent_row.unwrap_or(last_row);
        let rows_touched: Vec<usize> = segments.iter().map(|(row, _)| *row).collect();
        assert_eq!(
            rows_touched,
            (edge.child_row..=end).collect::<Vec<_>>(),
            "edge {:?} is not contiguous",
            edge.key
        );

        let lane_column = segments[0].1.end_column;
        let color = segments[0].1.color_index;
        for (position, (row_index, segment)) in segments.iter().enumerate() {
            assert_eq!(segment.child, edge.key.child);
            assert_eq!(segment.parent, edge.key.parent);
            assert_eq!(segment.color_index, color);
            assert_eq!(segment.end_column, lane_column);

            if position == 0 {
                assert_eq!(segment.part, SegmentPart::Outgoing);
                assert_eq!(segment.start_column, rows[edge.child_row].node_column);
            } else if Some(*row_index) == edge.parent_row {
                assert_eq!(segment.part, SegmentPart::Incoming);
                assert_eq!(rows[*row_index].node, NodeId::Commit(edge.key.parent));
                assert_eq!(segment.start_column, rows[*row_index].node_column);
                assert_eq!(segment.end_column, rows[*row_index].node_column);
            } else {
                assert_eq!(segment.part, SegmentPart::Through);
                assert_eq!(segment.start_column, lane_column);
            }
        }

        if edge.parent_row.is_none() {
            assert_eq!(end, last_row);
            assert!(segments
                .iter()
                .all(|(_, segment)| segment.part != SegmentPart::Incoming));
        } else {
            assert!(segments
                .iter()
                .any(|(_, segment)| segment.part == SegmentPart::Incoming));
        }
    }

    let mut expected_top: BTreeMap<usize, usize> = BTreeMap::new();
    for (row_index, row) in rows.iter().enumerate() {
        let mut observed_top: BTreeMap<usize, usize> = BTreeMap::new();
        for segment in &row.segments {
            if matches!(segment.part, SegmentPart::Incoming | SegmentPart::Through) {
                if let Some(previous) = observed_top.insert(segment.parent, segment.start_column) {
                    assert_eq!(previous, segment.start_column);
                }
            }
        }
        assert_eq!(
            observed_top, expected_top,
            "top boundary at row {row_index}"
        );
        assert_distinct_columns(&observed_top);

        let node_id = match &row.node {
            NodeId::Commit(id) => Some(*id),
            NodeId::Uncommitted => None,
        };
        let node_lane = node_id.and_then(|id| expected_top.get(&id).copied());
        match node_lane {
            Some(column) => assert_eq!(row.node_column, column),
            None => assert_eq!(
                row.node_column,
                smallest_free(expected_top.values().copied())
            ),
        }

        let mut incoming_count = 0;
        for segment in &row.segments {
            if segment.part == SegmentPart::Incoming {
                incoming_count += 1;
                assert_eq!(Some(segment.parent), node_id);
                assert_eq!(segment.start_column, row.node_column);
                assert_eq!(segment.end_column, row.node_column);
            }
            if segment.part == SegmentPart::Through {
                assert_ne!(
                    segment.start_column, row.node_column,
                    "unrelated through segment in node column"
                );
            }
        }
        if node_lane.is_some() {
            assert!(incoming_count > 0);
        } else {
            assert_eq!(incoming_count, 0);
        }

        let mut observed_bottom: BTreeMap<usize, usize> = BTreeMap::new();
        for segment in &row.segments {
            if segment.part != SegmentPart::Incoming {
                if let Some(previous) = observed_bottom.insert(segment.parent, segment.end_column) {
                    assert_eq!(previous, segment.end_column);
                }
            }
        }
        assert_distinct_columns(&observed_bottom);

        let mut expected_bottom = expected_top.clone();
        if let Some(id) = node_id {
            expected_bottom.remove(&id);
        }
        let mut outgoing = Vec::new();
        for (index, parent) in row_parents(input, row_index).into_iter().enumerate() {
            let column = if let Some(&column) = expected_bottom.get(&parent) {
                column
            } else {
                let column = if index == 0 {
                    row.node_column
                } else {
                    smallest_free(expected_bottom.values().copied())
                };
                expected_bottom.insert(parent, column);
                column
            };
            outgoing.push((
                SegmentPart::Outgoing,
                row.node_column,
                column,
                row.node.clone(),
                parent,
            ));
        }
        assert_eq!(
            observed_bottom, expected_bottom,
            "bottom boundary at row {row_index}"
        );

        let mut expected_segments = Vec::new();
        let mut top_lanes: Vec<(usize, usize)> = expected_top
            .iter()
            .map(|(&parent, &column)| (column, parent))
            .collect();
        top_lanes.sort_unstable();
        for (column, parent) in top_lanes {
            let mut lane_edges: Vec<&ExpectedEdge> = edges
                .iter()
                .filter(|edge| {
                    edge.key.parent == parent
                        && edge.child_row < row_index
                        && edge
                            .parent_row
                            .is_none_or(|parent_row| parent_row >= row_index)
                })
                .collect();
            lane_edges.sort_by_key(|edge| edge.child_row);
            for edge in lane_edges {
                let part = if Some(parent) == node_id {
                    SegmentPart::Incoming
                } else {
                    SegmentPart::Through
                };
                let end_column = if part == SegmentPart::Incoming {
                    row.node_column
                } else {
                    column
                };
                expected_segments.push((part, column, end_column, edge.key.child.clone(), parent));
            }
        }
        expected_segments.extend(outgoing);

        let actual_segments: Vec<_> = row
            .segments
            .iter()
            .map(|segment| {
                (
                    segment.part,
                    segment.start_column,
                    segment.end_column,
                    segment.child.clone(),
                    segment.parent,
                )
            })
            .collect();
        assert_eq!(
            actual_segments, expected_segments,
            "segment order at row {row_index}"
        );

        expected_top = expected_bottom;
    }
}

fn check_invalid_pages(input: &Input) {
    if input.n == 0 {
        return;
    }
    let offset = usize::from(input.has_u);
    let prefix_commits = input.n / 2 + 1;
    let prefix_rows = offset + prefix_commits;
    let commits = commits(input);
    let baseline = run_one_shot(input);

    let (mut duplicate_layout, first) = make_layout(input);
    let mut duplicate_rows = Vec::new();
    if let Some(first) = first {
        duplicate_rows.push(first);
    }
    duplicate_rows.extend(duplicate_layout.append(&commits[..prefix_commits]).unwrap());
    let error = duplicate_layout
        .append(&[Commit {
            id: 0,
            parents: Vec::new(),
        }])
        .unwrap_err();
    assert_eq!(
        error,
        LayoutError::DuplicateCommit {
            id: 0,
            row: prefix_rows,
        }
    );
    duplicate_rows.extend(duplicate_layout.append(&commits[prefix_commits..]).unwrap());
    assert_eq!(duplicate_rows, baseline);

    let (mut upward_layout, first) = make_layout(input);
    let mut upward_rows = Vec::new();
    if let Some(first) = first {
        upward_rows.push(first);
    }
    upward_rows.extend(upward_layout.append(&commits[..prefix_commits]).unwrap());
    let invalid_id = input.n + input.absent_count + 100;
    let error = upward_layout
        .append(&[Commit {
            id: invalid_id,
            parents: vec![0],
        }])
        .unwrap_err();
    assert_eq!(
        error,
        LayoutError::ParentAboveChild {
            child: invalid_id,
            parent: 0,
            row: prefix_rows,
        }
    );
    upward_rows.extend(upward_layout.append(&commits[prefix_commits..]).unwrap());
    assert_eq!(upward_rows, baseline);
}

#[test]
fn twenty_row_partition_and_zero_row_cuts() {
    let parents: Vec<Vec<usize>> = (0..20)
        .map(|row| {
            if row + 1 < 20 {
                vec![row + 1]
            } else {
                Vec::new()
            }
        })
        .collect();
    for cuts in [vec![0, 10, 20], vec![0, 0, 10, 10, 20, 20]] {
        let input = Input {
            n: 20,
            absent_count: 0,
            parents: parents.clone(),
            has_u: false,
            u_parent: None,
            first_parent_only: false,
            cuts,
        };
        let one_shot = run_one_shot(&input);
        check_rows(&input, &one_shot);
        assert_eq!(run_paged(&input), one_shot);
    }
}

proptest! {
    #[test]
    fn layout_invariants_partitions_and_prefix(input in input_strategy()) {
        let one_shot = run_one_shot(&input);
        check_rows(&input, &one_shot);
        prop_assert_eq!(run_one_shot(&input), one_shot.clone());
        prop_assert_eq!(run_paged(&input), one_shot.clone());

        let prefix_rows = input.n / 2;
        let prefix = run_prefix(&input, prefix_rows);
        prop_assert_eq!(&prefix[..], &one_shot[..prefix.len()]);
    }

    #[test]
    fn invalid_pages_are_atomic(input in input_strategy()) {
        check_invalid_pages(&input);
    }
}
