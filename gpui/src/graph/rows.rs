//! Pure display-row planning for the graph list.
//!
//! The core page in [`GraphResult`] already places stash commits before the
//! commit they are based on and reports at most one uncommitted summary. This
//! module turns that page plus the paint projection into the ordered rows the
//! view renders: ordinary commits, stash rows, one optional uncommitted row
//! above its parent, mute flags and the end-of-list paging row. It never reads
//! GPUI state and never touches Git.

use std::collections::{HashMap, HashSet};

use treering_core::types::{GraphResult, GraphStash};

use crate::app_state::RowTarget;
use crate::data::{MAX_COMMIT_ROWS, RepoGraph};

/// Start loading the next page when the last visible row is this close to the
/// end of the retained page.
pub const AUTO_LOAD_DISTANCE: usize = 50;

/// Which synthetic (non-commit) row was planned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Commit,
    Stash,
    Uncommitted,
}

/// One ordered row in the graph list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayRow {
    Commit {
        commit_index: usize,
        muted: bool,
    },
    Stash {
        stash_id: String,
        commit_index: usize,
        label: String,
    },
    Uncommitted {
        count: Option<u64>,
    },
}

impl DisplayRow {
    pub fn kind(&self) -> RowKind {
        match self {
            Self::Commit { .. } => RowKind::Commit,
            Self::Stash { .. } => RowKind::Stash,
            Self::Uncommitted { .. } => RowKind::Uncommitted,
        }
    }

    pub fn commit_index(&self) -> Option<usize> {
        match self {
            Self::Commit { commit_index, .. } | Self::Stash { commit_index, .. } => {
                Some(*commit_index)
            }
            Self::Uncommitted { .. } => None,
        }
    }

    pub fn muted(&self) -> bool {
        matches!(self, Self::Commit { muted: true, .. })
    }

    /// The shared selection/context identity for this row.
    pub fn target(&self, graph: &RepoGraph) -> Option<RowTarget> {
        match self {
            Self::Commit { commit_index, .. } | Self::Stash { commit_index, .. } => {
                graph.commits.get(*commit_index).map(|commit| match self {
                    Self::Stash { stash_id, .. } => RowTarget::Stash {
                        stash_id: stash_id.clone(),
                    },
                    _ => RowTarget::Commit {
                        oid: commit.hash.clone(),
                    },
                })
            }
            Self::Uncommitted { .. } => Some(RowTarget::Uncommitted),
        }
    }

    /// Whether this row addresses `target` without allocating a `RowTarget`.
    /// Commit and stash rows compare the underlying OID or stash id by
    /// reference; the uncommitted row matches only `RowTarget::Uncommitted`.
    /// Selection lookup uses this to avoid cloning every loaded OID per event.
    pub fn matches_target(&self, graph: &RepoGraph, target: &RowTarget) -> bool {
        match (self, target) {
            (Self::Uncommitted { .. }, RowTarget::Uncommitted) => true,
            (
                Self::Commit { commit_index, .. } | Self::Stash { commit_index, .. },
                RowTarget::Commit { oid },
            ) => graph
                .commits
                .get(*commit_index)
                .is_some_and(|commit| commit.hash == *oid),
            (Self::Stash { stash_id, .. }, RowTarget::Stash { stash_id: wanted }) => {
                stash_id == wanted
            }
            _ => false,
        }
    }

    /// The visible text for the uncommitted label, with an explicit unknown
    /// count rather than a fabricated zero.
    pub fn uncommitted_label(count: Option<u64>) -> String {
        match count {
            Some(count) => format!("Uncommitted changes ({count})"),
            None => "Uncommitted changes".to_string(),
        }
    }
}

/// Row-visible settings owned by preferences. They are copied out of
/// [`treering_core::types::Preferences`] by the view so this planner stays
/// independent of GPUI and AppState.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowOptions {
    pub show_stashes: bool,
    pub show_uncommitted: bool,
    pub mute_merge_commits: bool,
    pub mute_non_ancestors: bool,
}

impl Default for RowOptions {
    fn default() -> Self {
        Self {
            show_stashes: true,
            show_uncommitted: true,
            mute_merge_commits: false,
            mute_non_ancestors: false,
        }
    }
}

/// `stash@{n}` without the `refs/` prefix, for the row label.
pub fn stash_selector_label(selector: &str) -> String {
    selector
        .strip_prefix("refs/")
        .unwrap_or(selector)
        .to_string()
}

fn stash_label(stash: &GraphStash, subject: &str) -> String {
    let selector = stash_selector_label(&stash.selector);
    let subject = subject.trim();
    if subject.is_empty() {
        selector
    } else {
        format!("{selector} {subject}")
    }
}

/// Plan the ordered display rows for one loaded page.
///
/// Stash rows keep the position core assigned them (before their base commit).
/// The uncommitted row is inserted immediately above the loaded commit named by
/// the core summary; when that parent is outside the retained page the row is
/// omitted rather than pinned to an arbitrary row.
pub fn plan_rows(
    graph: &RepoGraph,
    result: Option<&GraphResult>,
    options: RowOptions,
) -> Vec<DisplayRow> {
    let mut stashes: HashMap<&str, &GraphStash> = HashMap::new();
    if let Some(result) = result {
        for commit in &result.commits {
            if let Some(stash) = &commit.stash {
                stashes.insert(commit.hash.as_str(), stash);
            }
        }
    }

    let ancestors = if options.mute_non_ancestors {
        loaded_ancestors(graph)
    } else {
        HashSet::new()
    };
    let uncommitted = result
        .and_then(|result| result.uncommitted.as_ref())
        .filter(|summary| options.show_uncommitted && summary.change_count != Some(0));
    let mut inserted_uncommitted = false;

    let mut rows = Vec::with_capacity(graph.commits.len() + 1);
    for (commit_index, commit) in graph.commits.iter().enumerate() {
        if let Some(summary) = uncommitted
            && !inserted_uncommitted
            && summary.parent_oid == commit.hash
        {
            rows.push(DisplayRow::Uncommitted {
                count: summary.change_count,
            });
            inserted_uncommitted = true;
        }
        match stashes.get(commit.hash.as_str()).copied() {
            Some(stash) if options.show_stashes => rows.push(DisplayRow::Stash {
                stash_id: stash.stash_id.clone(),
                commit_index,
                label: stash_label(stash, &commit.subject),
            }),
            _ => {
                let muted = (options.mute_merge_commits && commit.parents.len() > 1)
                    || (options.mute_non_ancestors && !ancestors.contains(commit.hash.as_str()));
                rows.push(DisplayRow::Commit {
                    commit_index,
                    muted,
                });
            }
        }
    }
    rows
}

/// Hash set of commits reachable from the loaded HEAD through loaded parents.
/// Only the retained page participates, matching the visible mute rule.
pub fn loaded_ancestors(graph: &RepoGraph) -> HashSet<String> {
    let mut ancestors = HashSet::new();
    let Some(head) = graph.head.as_deref() else {
        return ancestors;
    };
    let by_hash: HashMap<&str, &[String]> = graph
        .commits
        .iter()
        .map(|commit| (commit.hash.as_str(), commit.parents.as_slice()))
        .collect();
    let mut pending = vec![head.to_string()];
    while let Some(oid) = pending.pop() {
        if !ancestors.insert(oid.clone()) {
            continue;
        }
        if let Some(parents) = by_hash.get(oid.as_str()) {
            pending.extend(parents.iter().cloned());
        }
    }
    ancestors
}

/// The single end-of-list state. `Failed` retains the already visible page and
/// offers the same row as its retry target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PagingRow {
    More,
    Loading,
    Limit,
    Failed { message: String },
}

impl PagingRow {
    pub fn label(&self) -> String {
        match self {
            Self::More => "Load more commits".to_string(),
            Self::Loading => "Loading more…".to_string(),
            Self::Limit => {
                // Group thousands so the 100,000 cap reads naturally.
                let digits = MAX_COMMIT_ROWS.to_string();
                let mut grouped = String::with_capacity(digits.len() + 4);
                for (index, digit) in digits.chars().enumerate() {
                    if index > 0 && (digits.len() - index) % 3 == 0 {
                        grouped.push(',');
                    }
                    grouped.push(digit);
                }
                format!("Showing the first {grouped} commits")
            }
            Self::Failed { message } => format!("Unable to load more commits: {message}"),
        }
    }

    pub fn is_retry(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }
}

/// Choose the end row. Session-restricted path loads cannot page, so they show
/// no row even when the legacy page reader reports more commits.
///
/// Paging authority is the core result: only `limit_reached` makes the page
/// terminal. `rendered_rows` is accepted for diagnostics and the regression
/// witness only; it never decides the row, so 99,999 loaded commits plus a
/// synthetic uncommitted/stash row still offer the next page. When core reports
/// the cap, the Limit row wins even over a stored retry message: no manual
/// load, auto-load or Retry may be offered past it.
pub fn paging_row(
    _total: usize,
    session: bool,
    more_available: bool,
    loading: bool,
    limit_reached: bool,
    error: Option<&str>,
) -> Option<PagingRow> {
    // `_total` is deliberately not used for the decision. It includes synthetic
    // rows and can reach MAX_COMMIT_ROWS one row before core's retained commit
    // page does. Core's requested/loaded history result is the sole paging
    // authority; keep the argument as the regression witness for that rule.
    if !session {
        return None;
    }
    if loading {
        return Some(PagingRow::Loading);
    }
    // The core cap wins over everything, including a stored retry message:
    // past the cap no manual load, auto-load or Retry may be offered.
    if limit_reached {
        return Some(PagingRow::Limit);
    }
    if let Some(message) = error {
        return Some(PagingRow::Failed {
            message: message.to_string(),
        });
    }
    if more_available {
        return Some(PagingRow::More);
    }
    None
}

/// Whether the viewport is within [`AUTO_LOAD_DISTANCE`] rows of the retained
/// page end. `loading` and `more_available` are checked by the caller.
pub fn should_auto_load(
    offset: f32,
    list_height: f32,
    total: usize,
    more_available: bool,
    loading: bool,
) -> bool {
    if total == 0 || !more_available || loading {
        return false;
    }
    let row_height = super::ROW_HEIGHT;
    let last_visible = ((offset.max(0.0) + list_height.max(0.0)) / row_height).ceil() as usize;
    total.saturating_sub(last_visible.min(total)) <= AUTO_LOAD_DISTANCE
}

/// True when `next` is an exact prefix-extension of `previous`: the first
/// `previous.commits.len()` rows have the same hash and parent list. A matching
/// prefix keeps scroll and selection; anything else is a replacement.
pub fn extends_prefix(previous: &RepoGraph, next: &RepoGraph) -> bool {
    if next.commits.len() < previous.commits.len() {
        return false;
    }
    previous
        .commits
        .iter()
        .zip(next.commits.iter())
        .all(|(old, new)| old.hash == new.hash && old.parents == new.parents)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::data::{CommitRow, GraphLayout, RefLabel};
    use treering_core::types::{
        EffectiveSelection, GraphCommit, GraphLabel, HeadKind, HeadState, HistoryState, Warning,
    };

    fn fixture_graph(head: Option<&str>, rows: &[(&str, &[&str])]) -> RepoGraph {
        let commits = rows
            .iter()
            .map(|(oid, parents)| {
                (
                    (*oid).to_string(),
                    parents
                        .iter()
                        .map(|parent| (*parent).to_string())
                        .collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>();
        let layout = GraphLayout::from_commits(commits.clone(), false).unwrap();
        RepoGraph {
            repo_label: "fixture".into(),
            path: "fixture".into(),
            head: head.map(str::to_string),
            commits: commits
                .into_iter()
                .enumerate()
                .map(|(index, (hash, parents))| CommitRow {
                    hash,
                    parents,
                    subject: format!("subject {index}"),
                    author: "Fixture".into(),
                    date: 1_700_000_000,
                    refs: Vec::<RefLabel>::new(),
                })
                .collect(),
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        }
    }

    fn empty_result(head: Option<&str>) -> GraphResult {
        GraphResult {
            query_id: "query".into(),
            head: HeadState {
                kind: if head.is_some() {
                    HeadKind::Attached
                } else {
                    HeadKind::Unborn
                },
                oid: head.map(str::to_string),
                branch_name: Some("main".into()),
            },
            refs: Vec::new(),
            branch_options: Vec::new(),
            remotes: Vec::new(),
            selection: EffectiveSelection::All,
            commits: Vec::new(),
            uncommitted: None,
            requested_count: 2_000,
            more_commits_available: false,
            limit_reached: false,
            warnings: Vec::<Warning>::new(),
            state: HistoryState::Ready,
        }
    }

    fn commit(hash: &str, subject: &str, stash: Option<GraphStash>) -> GraphCommit {
        GraphCommit {
            hash: hash.into(),
            parents: Vec::new(),
            author: "Fixture".into(),
            email: "fixture@example.invalid".into(),
            date: 1_700_000_000,
            message: subject.into(),
            subject_utf8: Some(subject.into()),
            labels: Vec::<GraphLabel>::new(),
            stash,
        }
    }

    #[test]
    fn stash_and_uncommitted_rows_keep_core_positions() {
        let graph = fixture_graph(Some("a"), &[("s", &["a"]), ("a", &["b"]), ("b", &[])]);
        let mut result = empty_result(Some("a"));
        let mut graph = graph;
        graph.commits[0].subject = "work in progress".into();
        result.commits = vec![
            commit(
                "s",
                "work in progress",
                Some(GraphStash {
                    stash_id: "stash-0".into(),
                    selector: "refs/stash@{0}".into(),
                    base_oid: "a".into(),
                    untracked_oid: None,
                }),
            ),
            commit("a", "tip", None),
            commit("b", "base", None),
        ];
        result.uncommitted = Some(treering_core::types::UncommittedSummary {
            parent_oid: "a".into(),
            change_count: Some(2),
        });

        let rows = plan_rows(&graph, Some(&result), RowOptions::default());
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].kind(), RowKind::Stash);
        let DisplayRow::Stash { label, .. } = &rows[0] else {
            panic!("stash row")
        };
        assert_eq!(label, "stash@{0} work in progress");
        assert_eq!(rows[1].kind(), RowKind::Uncommitted);
        assert_eq!(
            DisplayRow::uncommitted_label(Some(2)),
            "Uncommitted changes (2)"
        );
        assert_eq!(rows[2].commit_index(), Some(1));
        assert_eq!(
            rows[0].target(&graph),
            Some(RowTarget::Stash {
                stash_id: "stash-0".into()
            })
        );
        assert_eq!(rows[1].target(&graph), Some(RowTarget::Uncommitted));
    }

    #[test]
    fn clean_worktree_and_unloaded_parent_hide_the_uncommitted_row() {
        let graph = fixture_graph(Some("a"), &[("a", &[])]);
        let mut result = empty_result(Some("a"));
        result.uncommitted = Some(treering_core::types::UncommittedSummary {
            parent_oid: "a".into(),
            change_count: Some(0),
        });
        assert_eq!(
            plan_rows(&graph, Some(&result), RowOptions::default()).len(),
            1,
            "a clean worktree adds no row"
        );

        result.uncommitted = Some(treering_core::types::UncommittedSummary {
            parent_oid: "missing".into(),
            change_count: Some(3),
        });
        assert_eq!(
            plan_rows(&graph, Some(&result), RowOptions::default()).len(),
            1,
            "an unloaded parent cannot place the row"
        );

        result.uncommitted = Some(treering_core::types::UncommittedSummary {
            parent_oid: "a".into(),
            change_count: None,
        });
        let rows = plan_rows(&graph, Some(&result), RowOptions::default());
        assert_eq!(
            DisplayRow::uncommitted_label(uncommitted_count(&rows[0])),
            "Uncommitted changes"
        );
    }

    fn uncommitted_count(row: &DisplayRow) -> Option<u64> {
        match row {
            DisplayRow::Uncommitted { count } => *count,
            _ => None,
        }
    }

    #[test]
    fn mute_flags_cover_merges_and_non_ancestors_only_over_loaded_rows() {
        let graph = fixture_graph(
            Some("head"),
            &[
                ("head", &["a"]),
                ("a", &["root"]),
                ("side", &["root"]),
                ("root", &[]),
            ],
        );
        let options = RowOptions {
            mute_merge_commits: true,
            mute_non_ancestors: true,
            ..RowOptions::default()
        };
        let rows = plan_rows(&graph, None, options);
        let muted = rows.iter().map(DisplayRow::muted).collect::<Vec<_>>();
        assert_eq!(muted, vec![false, false, true, false]);

        let merge = fixture_graph(
            Some("merge"),
            &[("merge", &["a", "b"]), ("a", &[]), ("b", &[])],
        );
        let rows = plan_rows(
            &merge,
            None,
            RowOptions {
                mute_merge_commits: true,
                ..RowOptions::default()
            },
        );
        assert!(rows[0].muted());
        assert!(!rows[1].muted());
    }

    #[test]
    fn paging_row_reports_each_state_and_the_limit_label() {
        assert_eq!(
            paging_row(10, true, true, false, false, None),
            Some(PagingRow::More)
        );
        assert_eq!(
            paging_row(10, true, true, true, false, None),
            Some(PagingRow::Loading)
        );
        assert_eq!(
            paging_row(100_000, true, false, false, true, None),
            Some(PagingRow::Limit)
        );
        assert_eq!(
            PagingRow::Limit.label(),
            "Showing the first 100,000 commits"
        );
        assert_eq!(
            paging_row(10, true, true, false, false, Some("offline")),
            Some(PagingRow::Failed {
                message: "offline".into()
            })
        );
        assert_eq!(paging_row(10, false, true, false, false, None), None);
    }

    #[test]
    fn paging_row_prefers_limit_over_more_available() {
        // When core supplies both limit_reached and more_available, cap takes
        // precedence: the footer shows Limit, not More, and Load More/retry and
        // auto-load admission must respect the cap. It also suppresses a stale
        // stored retry message: after the cap, no Retry row may be offered.
        assert_eq!(
            paging_row(10, true, true, false, true, None),
            Some(PagingRow::Limit),
            "limit cap takes precedence over more_available"
        );
        assert_eq!(
            paging_row(10, true, true, false, true, Some("offline")),
            Some(PagingRow::Limit),
            "the cap is terminal even with an old retry message"
        );
        assert_eq!(
            paging_row(10, true, true, false, false, None),
            Some(PagingRow::More),
            "without the cap the more row is still offered"
        );
        // An in-flight row stays visible even at the cap; it is replaced by
        // Limit when it settles, never by More.
        assert_eq!(
            paging_row(10, true, true, true, true, None),
            Some(PagingRow::Loading)
        );
    }

    #[test]
    fn paging_row_uses_core_limit_not_a_synthetic_row_count() {
        // Core could retain 99,999 commits; one synthetic uncommitted row
        // pushes the rendered count to 100,000 but must not be mistaken for the
        // core cap. Only core's limit_reached flag may close paging.
        assert_eq!(
            paging_row(99_999, true, true, false, false, None),
            Some(PagingRow::More),
            "99,999 commits plus a synthetic row still offers the next page"
        );
        assert_eq!(
            paging_row(100_000, true, true, false, false, None),
            Some(PagingRow::More),
            "the rendered synthetic count alone is not the cap"
        );
        assert_eq!(
            paging_row(99_999, true, true, false, true, None),
            Some(PagingRow::Limit),
            "the core cap is authoritative"
        );
    }

    #[test]
    fn auto_load_starts_only_inside_the_distance_and_when_more_exists() {
        let height = 680.0;
        let total = 200;
        let near = (total as f32 - 50.0) * super::super::ROW_HEIGHT;
        assert!(should_auto_load(near, height, total, true, false));
        let far = (total as f32 - 51.0) * super::super::ROW_HEIGHT - height;
        assert!(!should_auto_load(far, height, total, true, false));
        assert!(!should_auto_load(near, height, total, false, false));
        assert!(!should_auto_load(near, height, total, true, true));
        assert!(!should_auto_load(0.0, height, 0, true, false));
    }

    #[test]
    fn prefix_extension_preserves_rows_and_replacements_do_not() {
        let old = fixture_graph(Some("a"), &[("a", &["b"]), ("b", &["c"])]);
        let appended = fixture_graph(Some("a"), &[("a", &["b"]), ("b", &["c"]), ("c", &[])]);
        let replacement = fixture_graph(Some("x"), &[("x", &["y"]), ("y", &[])]);
        assert!(extends_prefix(&old, &appended));
        assert!(!extends_prefix(&old, &replacement));
        assert!(!extends_prefix(&appended, &old));
    }
}
