use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::{NodeId, Row, Segment, SegmentPart};

pub(crate) struct State<Id> {
    lanes: BTreeMap<usize, Lane<Id>>,
    lane_of: HashMap<Id, usize>,
    free_columns: BTreeSet<usize>,
    next_unused_column: usize,
    next_color: usize,
}

struct Lane<Id> {
    parent: Id,
    color: usize,
    edges: Vec<NodeId<Id>>,
}

impl<Id: Clone + Eq + std::hash::Hash> State<Id> {
    pub(crate) fn new() -> Self {
        Self {
            lanes: BTreeMap::new(),
            lane_of: HashMap::new(),
            free_columns: BTreeSet::new(),
            next_unused_column: 0,
            next_color: 0,
        }
    }

    pub(crate) fn emit_uncommitted(&mut self, parent: Option<Id>) -> Row<Id> {
        let parents: Vec<Id> = parent.into_iter().collect();
        self.emit_row(NodeId::Uncommitted, None, &parents)
    }

    pub(crate) fn emit_commit(&mut self, id: Id, parents: &[Id]) -> Row<Id> {
        self.emit_row(NodeId::Commit(id.clone()), Some(&id), parents)
    }

    fn emit_row(&mut self, node: NodeId<Id>, arriving_id: Option<&Id>, parents: &[Id]) -> Row<Id> {
        let arriving = arriving_id.and_then(|id| self.lane_of.get(id).copied());
        let node_column = match arriving {
            Some(column) => column,
            None => self.smallest_free_column(),
        };

        let mut segments = Vec::new();
        let mut retired_color = None;

        for (&column, lane) in &self.lanes {
            let (part, end_column) = if Some(column) == arriving {
                (SegmentPart::Incoming, node_column)
            } else {
                (SegmentPart::Through, column)
            };
            for child in &lane.edges {
                segments.push(Segment {
                    part,
                    start_column: column,
                    end_column,
                    child: child.clone(),
                    parent: lane.parent.clone(),
                    color_index: lane.color,
                });
            }
        }

        if let Some(column) = arriving {
            let lane = self
                .lanes
                .remove(&column)
                .expect("lane map and column map stay in sync");
            retired_color = Some(lane.color);
            self.lane_of.remove(&lane.parent);
            self.release_column(column);
        }

        for (index, parent) in parents.iter().enumerate() {
            if let Some(&column) = self.lane_of.get(parent) {
                let lane = self
                    .lanes
                    .get_mut(&column)
                    .expect("lane map and column map stay in sync");
                let color_index = lane.color;
                lane.edges.push(node.clone());
                segments.push(Segment {
                    part: SegmentPart::Outgoing,
                    start_column: node_column,
                    end_column: column,
                    child: node.clone(),
                    parent: parent.clone(),
                    color_index,
                });
            } else {
                let column = if index == 0 {
                    node_column
                } else {
                    self.smallest_free_column()
                };
                let color_index = if index == 0 {
                    retired_color.take().unwrap_or_else(|| self.fresh_color())
                } else {
                    self.fresh_color()
                };
                self.allocate_column(column);
                self.lanes.insert(
                    column,
                    Lane {
                        parent: parent.clone(),
                        color: color_index,
                        edges: vec![node.clone()],
                    },
                );
                self.lane_of.insert(parent.clone(), column);
                segments.push(Segment {
                    part: SegmentPart::Outgoing,
                    start_column: node_column,
                    end_column: column,
                    child: node.clone(),
                    parent: parent.clone(),
                    color_index,
                });
            }
        }

        Row {
            node,
            node_column,
            segments,
        }
    }

    fn smallest_free_column(&self) -> usize {
        self.free_columns
            .first()
            .copied()
            .unwrap_or(self.next_unused_column)
    }

    fn allocate_column(&mut self, column: usize) {
        if !self.free_columns.remove(&column) {
            debug_assert_eq!(column, self.next_unused_column);
            self.next_unused_column += 1;
        }
    }

    fn release_column(&mut self, column: usize) {
        self.free_columns.insert(column);
    }

    fn fresh_color(&mut self) -> usize {
        let color = self.next_color;
        self.next_color += 1;
        color
    }
}
