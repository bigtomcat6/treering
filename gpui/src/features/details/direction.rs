//! Pure comparison-direction rules.
//!
//! Core reads a range only as `commit → commit` or `commit → working tree`;
//! it rejects a working-tree endpoint as the old side. This module decides the
//! one direction a retained pair may be read in, so a title, file sides and
//! diff cannot disagree. It has no GPUI, state or repository dependency.

/// One endpoint of a retained comparison. `Unsupported` is a stash or any
/// other endpoint the details range cannot represent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum End {
    Commit(String),
    Uncommitted,
    Unsupported,
}

/// The direction a read may use. Commit-to-commit keeps both endpoints; a
/// mixed pair can only be read with the commit as the old side.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Direction {
    Commits { from: String, to: String },
    CommitToWorktree { commit: String },
}

/// Resolve one stored pair. A commit pair defaults to the graph's old-to-new
/// order (the lower row is older) and `swapped` flips it on every click. A
/// mixed pair is always returned in the one supported direction, so `swapped`
/// cannot relabel the working tree as the old side. `position` returns a
/// commit's displayed row index when it is in the published page.
pub(super) fn resolve(
    from: &End,
    to: &End,
    swapped: bool,
    position: impl Fn(&str) -> Option<usize>,
) -> Option<Direction> {
    if matches!(from, End::Unsupported) || matches!(to, End::Unsupported) {
        return None;
    }
    let from_worktree = matches!(from, End::Uncommitted);
    let to_worktree = matches!(to, End::Uncommitted);
    if from_worktree && to_worktree {
        return None;
    }
    if from_worktree != to_worktree {
        let commit = if from_worktree { to } else { from };
        let End::Commit(oid) = commit else {
            return None;
        };
        return Some(Direction::CommitToWorktree {
            commit: oid.clone(),
        });
    }
    let (End::Commit(from_oid), End::Commit(to_oid)) = (from, to) else {
        return None;
    };
    if from_oid == to_oid {
        return None;
    }
    let (mut from_oid, mut to_oid) = (from_oid.clone(), to_oid.clone());
    if let (Some(from_index), Some(to_index)) = (position(&from_oid), position(&to_oid)) {
        if from_index < to_index {
            std::mem::swap(&mut from_oid, &mut to_oid);
        }
    }
    if swapped {
        std::mem::swap(&mut from_oid, &mut to_oid);
    }
    Some(Direction::Commits {
        from: from_oid,
        to: to_oid,
    })
}
