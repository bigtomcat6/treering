//! Streaming, append-only commit graph layout geometry.

mod layout;

use std::collections::HashSet;

/// A commit row supplied by the caller, with parents in the caller's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Commit<Id> {
    pub id: Id,
    pub parents: Vec<Id>,
}

/// The optional synthetic uncommitted row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uncommitted<Id> {
    pub parent: Option<Id>,
}

/// Identity of a row's node.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NodeId<Id> {
    Commit(Id),
    Uncommitted,
}

/// Vertical portion of a segment within one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentPart {
    Incoming,
    Through,
    Outgoing,
}

/// One line segment, identified by the edge it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment<Id> {
    pub part: SegmentPart,
    pub start_column: usize,
    pub end_column: usize,
    pub child: NodeId<Id>,
    pub parent: Id,
    pub color_index: usize,
}

/// One layout row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row<Id> {
    pub node: NodeId<Id>,
    pub node_column: usize,
    pub segments: Vec<Segment<Id>>,
}

/// A rejected page, with the first offending row in display order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LayoutError<Id> {
    DuplicateCommit { id: Id, row: usize },
    DuplicateParent { child: Id, parent: Id, row: usize },
    SelfParent { id: Id, row: usize },
    ParentAboveChild { child: Id, parent: Id, row: usize },
}

/// Append-only layout state.
pub struct Layout<Id> {
    first_parent_only: bool,
    seen: HashSet<Id>,
    next_row: usize,
    state: layout::State<Id>,
}

impl<Id: Clone + Eq + std::hash::Hash> Layout<Id> {
    /// Start a layout, optionally emitting the synthetic uncommitted row.
    pub fn new(
        first_parent_only: bool,
        uncommitted: Option<Uncommitted<Id>>,
    ) -> (Self, Option<Row<Id>>) {
        let mut state = layout::State::new();
        let mut next_row = 0;
        let first = uncommitted.map(|uncommitted| {
            next_row = 1;
            state.emit_uncommitted(uncommitted.parent)
        });
        (
            Self {
                first_parent_only,
                seen: HashSet::new(),
                next_row,
                state,
            },
            first,
        )
    }

    /// Validate and append a whole page atomically.
    pub fn append(&mut self, page: &[Commit<Id>]) -> Result<Vec<Row<Id>>, LayoutError<Id>> {
        if page.is_empty() {
            return Ok(Vec::new());
        }
        self.validate(page)?;

        let mut rows = Vec::with_capacity(page.len());
        for commit in page {
            rows.push(
                self.state
                    .emit_commit(commit.id.clone(), self.retained_parents(commit)),
            );
        }
        for commit in page {
            self.seen.insert(commit.id.clone());
        }
        self.next_row += page.len();
        Ok(rows)
    }

    fn retained_parents<'a>(&self, commit: &'a Commit<Id>) -> &'a [Id] {
        if self.first_parent_only {
            &commit.parents[..commit.parents.len().min(1)]
        } else {
            &commit.parents
        }
    }

    fn validate(&self, page: &[Commit<Id>]) -> Result<(), LayoutError<Id>> {
        let mut page_seen = HashSet::with_capacity(page.len());
        for (index, commit) in page.iter().enumerate() {
            let row = self.next_row + index;
            if self.seen.contains(&commit.id) || !page_seen.insert(commit.id.clone()) {
                return Err(LayoutError::DuplicateCommit {
                    id: commit.id.clone(),
                    row,
                });
            }

            let mut row_parents: Vec<&Id> = Vec::new();
            for parent in self.retained_parents(commit) {
                if parent == &commit.id {
                    return Err(LayoutError::SelfParent {
                        id: commit.id.clone(),
                        row,
                    });
                }
                if row_parents.contains(&parent) {
                    return Err(LayoutError::DuplicateParent {
                        child: commit.id.clone(),
                        parent: parent.clone(),
                        row,
                    });
                }
                if self.seen.contains(parent) || page_seen.contains(parent) {
                    return Err(LayoutError::ParentAboveChild {
                        child: commit.id.clone(),
                        parent: parent.clone(),
                        row,
                    });
                }
                row_parents.push(parent);
            }
        }
        Ok(())
    }
}
