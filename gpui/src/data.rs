//! Read-only data loading and small shared types for the GPUI frontend.
//!
//! Core discovery and graph reads run on the caller's worker thread; this module
//! never touches the GPUI main thread.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use std::path::{Path, PathBuf};

use treering_core::exec::CancelToken;
use treering_core::git::{
    Budget, DiscoveryEnv, NativeRef, RootSelection, Runner, discover_git, discover_repo, graph_roots,
    read_graph_log, read_graph_refs,
};
use treering_core::types::{GraphOptions, GraphResult, Preferences, RefType};
use treering_graph::{Commit, Layout, SegmentPart};

/// Legacy path-read page size. Production graph reads use the paging
/// preferences through the shared core session; this keeps the fixture-only
/// path loader free of the old one-shot 100k read.
pub const DEFAULT_COMMIT_LIMIT: usize = 2_000;
const MAX_LAYOUT_SEGMENTS: usize = 1_000_000;

/// One read-only graph request.
///
/// `branches` carries raw ref names (`refs/heads/...`) for a filtered request.
/// `None` is the existing `RootSelection::All`; `Some` maps to
/// `RootSelection::Branches` in core.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphQuery {
    pub options: GraphOptions,
    pub branches: Option<Vec<Vec<u8>>>,
}

impl Default for GraphQuery {
    fn default() -> Self {
        Self {
            options: default_graph_options(),
            branches: None,
        }
    }
}

/// The default graph request: date order, all refs, no first-parent
/// restriction and author timestamps.
pub fn default_graph_options() -> GraphOptions {
    treering_core::settings::graph_options(&Preferences::default(), None, None)
}

#[derive(Clone, Debug)]
pub struct RefLabel {
    pub name: String,
    pub kind: RefKind,
    /// The exact core ref name. Synthetic `HEAD` has no real ref identity.
    pub raw_name: Option<Vec<u8>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefKind {
    Head,
    Branch,
    Remote,
    Tag,
}

#[derive(Clone, Debug)]
pub struct CommitRow {
    pub hash: String,
    pub parents: Vec<String>,
    pub subject: String,
    pub author: String,
    pub date: i64,
    pub refs: Vec<RefLabel>,
}

/// One coalesced paint segment in lane-column coordinates. Coincident edges
/// share one segment here; their separate identities stay in the layout crate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GraphSegment {
    pub part: SegmentPart,
    pub start_column: usize,
    pub end_column: usize,
    pub color_index: usize,
}

/// One commit row's node column and coalesced paint geometry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GraphRow {
    pub node_column: usize,
    pub node_color: usize,
    pub segments: Vec<GraphSegment>,
}

/// Validated rows and geometry for the whole page. Rows and geometry are
/// produced together so a rejected page never publishes a partial snapshot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GraphLayout {
    pub rows: Vec<GraphRow>,
    pub lanes: usize,
}

impl GraphLayout {
    /// Build one replacement page from Git's ordered `%H`/`%P` output.
    ///
    /// The synthetic uncommitted row is intentionally absent: this view reads
    /// commits only. Missing parents stay open to the final boundary rather
    /// than being replaced or dropped. Coincident paint geometry is coalesced
    /// here, on the caller's worker thread, in first-seen order.
    pub fn from_commits(
        commits: impl IntoIterator<Item = (String, Vec<String>)>,
        first_parent_only: bool,
    ) -> Result<Self, String> {
        Self::from_commits_cancellable(commits, first_parent_only, &CancelToken::new())
    }

    fn from_commits_cancellable(
        commits: impl IntoIterator<Item = (String, Vec<String>)>,
        first_parent_only: bool,
        cancel: &CancelToken,
    ) -> Result<Self, String> {
        let commits: Vec<Commit<String>> = commits
            .into_iter()
            .map(|(id, parents)| Commit { id, parents })
            .collect();
        check_segment_budget(&commits, first_parent_only, cancel)?;
        check_load_cancelled(cancel)?;
        let (mut layout, synthetic) = Layout::new(first_parent_only, None);
        debug_assert!(synthetic.is_none(), "the commit-only view has no synthetic row");
        let rows = layout
            .append(&commits)
            .map_err(|error| format!("invalid graph history: {error:?}"))?;

        let (rows, lanes) = project_layout_rows(rows);
        Ok(Self { rows, lanes })
    }
}

/// One graph page read through the shared core session. The view is the paint
/// projection, `result` is the immutable captured core page (including the
/// retained query identity) and `native_refs` are the exact raw ref identities
/// captured with that query.
#[derive(Clone, Debug)]
pub struct LoadedGraph {
    pub view: RepoGraph,
    pub result: Arc<GraphResult>,
    pub native_refs: Vec<NativeRef>,
}

fn label_kind(kind: RefType) -> RefKind {
    match kind {
        RefType::Head => RefKind::Branch,
        RefType::Remote => RefKind::Remote,
        RefType::Tag => RefKind::Tag,
    }
}

fn kind_key(kind: RefType) -> u8 {
    match kind {
        RefType::Head => 0,
        RefType::Remote => 1,
        RefType::Tag => 2,
    }
}

fn commit_rows_from_result(
    result: &GraphResult,
    native_refs: &[NativeRef],
) -> Result<Vec<CommitRow>, String> {
    let native_by_name = native_refs
        .iter()
        .map(|reference| ((reference.name.clone(), kind_key(reference.kind)), reference))
        .collect::<HashMap<_, _>>();
    let mut rows = Vec::with_capacity(result.commits.len());
    for commit in &result.commits {
        let mut refs = Vec::with_capacity(commit.labels.len() + 1);
        if result.head.oid.as_deref() == Some(commit.hash.as_str()) {
            refs.push(RefLabel {
                name: "HEAD".into(),
                kind: RefKind::Head,
                raw_name: None,
            });
        }
        for label in &commit.labels {
            let raw_name = native_by_name
                .get(&(label.name.clone(), kind_key(label.kind)))
                .map(|native| native.raw_name.clone());
            refs.push(RefLabel {
                name: label.name.clone(),
                kind: label_kind(label.kind),
                raw_name,
            });
        }
        rows.push(CommitRow {
            hash: commit.hash.clone(),
            parents: commit.parents.clone(),
            subject: commit.message.clone(),
            author: commit.author.clone(),
            date: commit.date,
            refs,
        });
    }
    Ok(rows)
}

/// Project one core graph page into the fixed-row paint model. The complete raw
/// ref catalog is retained for context targeting and exact action identity.
pub fn repo_graph_from_result(
    result: &GraphResult,
    native_refs: &[NativeRef],
    path_label: &str,
    first_parent: bool,
) -> Result<RepoGraph, String> {
    let commits = commit_rows_from_result(result, native_refs)?;
    let layout = GraphLayout::from_commits(
        commits
            .iter()
            .map(|commit| (commit.hash.clone(), commit.parents.clone())),
        first_parent,
    )?;
    let repo_label = Path::new(path_label)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| path_label.to_string());
    Ok(RepoGraph {
        repo_label,
        path: path_label.to_string(),
        head: result.head.oid.clone(),
        commits,
        layout,
        more_commits_available: result.more_commits_available,
        refs: native_refs.to_vec(),
    })
}

/// Continue the retained paging layout only when the full rerun is an exact
/// extension of the displayed prefix. `None` means the prefix mismatched and the
/// caller must atomically rebuild the snapshot (and invalidate mismatched
/// targets) from `page` instead.
pub fn append_graph_page(
    graph: &RepoGraph,
    page: &GraphResult,
    native_refs: &[NativeRef],
    first_parent: bool,
) -> Result<Option<RepoGraph>, String> {
    let rows = commit_rows_from_result(page, native_refs)?;
    if rows.len() < graph.commits.len() {
        return Ok(None);
    }
    for (old, new) in graph.commits.iter().zip(rows.iter()) {
        if old.hash != new.hash || old.parents != new.parents {
            return Ok(None);
        }
    }
    let prefix = graph
        .commits
        .iter()
        .map(|commit| Commit {
            id: commit.hash.clone(),
            parents: commit.parents.clone(),
        })
        .collect::<Vec<_>>();
    let suffix = rows[graph.commits.len()..]
        .iter()
        .map(|commit| Commit {
            id: commit.hash.clone(),
            parents: commit.parents.clone(),
        })
        .collect::<Vec<_>>();
    let (mut layout, synthetic) = Layout::new(first_parent, None);
    debug_assert!(synthetic.is_none(), "the commit-only view has no synthetic row");
    layout
        .append(&prefix)
        .map_err(|error| format!("invalid retained graph prefix: {error:?}"))?;
    let appended = layout
        .append(&suffix)
        .map_err(|error| format!("invalid graph continuation: {error:?}"))?;
    let mut next = graph.clone();
    let (new_rows, lanes) = project_layout_rows(appended);
    next.layout.rows.extend(new_rows);
    next.layout.lanes = next.layout.lanes.max(lanes);
    next.commits = rows;
    next.more_commits_available = page.more_commits_available;
    next.refs = native_refs.to_vec();
    Ok(Some(next))
}

pub(crate) fn project_layout_rows(
    rows: Vec<treering_graph::Row<String>>,
) -> (Vec<GraphRow>, usize) {
    let mut projected = Vec::with_capacity(rows.len());
    let mut lanes = 0usize;
    for row in rows {
        lanes = lanes.max(row.node_column + 1);
        let node_color = row
            .segments
            .iter()
            .find(|segment| segment.part != SegmentPart::Through)
            .map_or(0, |segment| segment.color_index);
        let mut seen = HashSet::with_capacity(row.segments.len());
        let mut segments = Vec::with_capacity(row.segments.len());
        for segment in row.segments {
            lanes = lanes
                .max(segment.start_column + 1)
                .max(segment.end_column + 1);
            let key = (
                segment.part as u8,
                segment.start_column,
                segment.end_column,
                segment.color_index,
            );
            if seen.insert(key) {
                segments.push(GraphSegment {
                    part: segment.part,
                    start_column: segment.start_column,
                    end_column: segment.end_column,
                    color_index: segment.color_index,
                });
            }
        }
        projected.push(GraphRow {
            node_column: row.node_column,
            node_color,
            segments,
        });
    }
    (projected, lanes)
}

fn check_load_cancelled(cancel: &CancelToken) -> Result<(), String> {
    if cancel.is_cancelled() {
        return Err("Repository load cancelled".into());
    }
    Ok(())
}

fn check_segment_budget(
    commits: &[Commit<String>],
    first_parent_only: bool,
    cancel: &CancelToken,
) -> Result<(), String> {
    // Invalid snapshots still go through Layout::append, whose validation
    // reports the first LayoutError before emitting any geometry.
    let mut positions = HashMap::with_capacity(commits.len());
    for (index, commit) in commits.iter().enumerate() {
        check_load_cancelled(cancel)?;
        if positions.insert(commit.id.as_str(), index).is_some() {
            return Ok(());
        }
    }

    // Keep checking for invalid edges even after running out of budget.
    let mut remaining = Some(MAX_LAYOUT_SEGMENTS);
    for (child, commit) in commits.iter().enumerate() {
        check_load_cancelled(cancel)?;
        let parents = if first_parent_only {
            &commit.parents[..commit.parents.len().min(1)]
        } else {
            &commit.parents
        };
        let mut seen_parents = HashSet::new();
        for parent in parents {
            check_load_cancelled(cancel)?;
            if parents.len() > 1 && !seen_parents.insert(parent.as_str()) {
                return Ok(());
            }
            let cost = match positions.get(parent.as_str()).copied() {
                // Outgoing, through rows, and the parent's incoming leg.
                Some(parent) if parent > child => parent - child + 1,
                Some(_) => return Ok(()),
                None => commits.len() - child,
            };
            remaining = remaining.and_then(|budget| budget.checked_sub(cost));
        }
    }

    if remaining.is_none() {
        return Err("Graph layout exceeds the 1,000,000-segment limit for this view.".into());
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct RepoGraph {
    pub repo_label: String,
    pub path: String,
    pub head: Option<String>,
    pub commits: Vec<CommitRow>,
    pub layout: GraphLayout,
    pub more_commits_available: bool,
    /// The complete ref catalog read for this request, even when graph roots are
    /// filtered. Context targets keep the real ref identity from here.
    pub refs: Vec<NativeRef>,
}

pub fn load_repo(path: &Path, limit: usize) -> Result<RepoGraph, String> {
    load_repo_cancellable(path, limit, CancelToken::new())
}

/// Only core's fixed installation paths are probed. In particular, discovery
/// never uses PATH entries from a checkout or its external Git metadata.
pub fn discovery_environment(path: &Path) -> Result<DiscoveryEnv, String> {
    let canonical = fs::canonicalize(path)
        .map_err(|error| format!("repository path unavailable: {error}"))?;
    let mut excluded: Vec<PathBuf> = vec![canonical.clone()];
    for ancestor in canonical.ancestors().skip(1) {
        let has_git = fs::symlink_metadata(ancestor.join(".git")).is_ok();
        let has_bare_marker = fs::symlink_metadata(ancestor.join("HEAD")).is_ok()
            && (fs::symlink_metadata(ancestor.join("objects")).is_ok()
                || fs::symlink_metadata(ancestor.join("refs")).is_ok());
        if has_git || has_bare_marker {
            excluded.push(ancestor.to_path_buf());
        }
    }
    Ok(DiscoveryEnv {
        path: None,
        excluded,
    })
}

pub(crate) fn load_repo_cancellable(
    path: &Path,
    limit: usize,
    cancel: CancelToken,
) -> Result<RepoGraph, String> {
    load_query_cancellable(path, &GraphQuery::default(), limit, cancel)
}

pub(crate) fn load_query_cancellable(
    path: &Path,
    query: &GraphQuery,
    limit: usize,
    cancel: CancelToken,
) -> Result<RepoGraph, String> {
    let env = discovery_environment(path)?;
    read_repo_query(path, limit, &env, query, cancel)
}

#[cfg(test)]
pub(crate) fn read_repo(
    path: &Path,
    limit: usize,
    env: &DiscoveryEnv,
    cancel: CancelToken,
) -> Result<RepoGraph, String> {
    read_repo_query(path, limit, env, &GraphQuery::default(), cancel)
}

fn read_repo_query(
    path: &Path,
    limit: usize,
    env: &DiscoveryEnv,
    query: &GraphQuery,
    cancel: CancelToken,
) -> Result<RepoGraph, String> {
    let budget = Budget::with_duration(std::time::Duration::from_secs(120));
    let runner = Runner::for_cancellable_read(cancel.clone());
    let git = discover_git(&runner, env, &budget).map_err(|e| e.message)?;
    let repo = discover_repo(&runner, &git, path, &budget).map_err(|e| e.message)?;
    let refs = read_graph_refs(&runner, &git, &repo, &budget).map_err(|e| e.message)?;
    let options = &query.options;
    let roots = match &query.branches {
        Some(branches) => graph_roots(&refs, RootSelection::Branches(branches), options),
        None => graph_roots(&refs, RootSelection::All, options),
    };
    let page = read_graph_log(
        &runner,
        &git,
        &repo,
        &roots,
        &[],
        false,
        options,
        limit,
        &budget,
    )
    .map_err(|e| e.message)?;

    check_load_cancelled(&cancel)?;

    let mut refs_by_commit: HashMap<String, Vec<RefLabel>> = HashMap::new();
    let head_oid = refs.snapshot.head.oid.clone();
    for r in &refs.snapshot.refs {
        if let Some(oid) = &r.commit_oid {
            let kind = match r.kind {
                treering_core::types::RefType::Head => RefKind::Branch,
                treering_core::types::RefType::Remote => RefKind::Remote,
                treering_core::types::RefType::Tag => RefKind::Tag,
            };
            refs_by_commit
                .entry(oid.clone())
                .or_default()
                .push(RefLabel {
                    name: r.name.clone(),
                    kind,
                    raw_name: Some(r.raw_name.clone()),
                });
        }
    }
    if let Some(oid) = &head_oid {
        refs_by_commit
            .entry(oid.clone())
            .or_default()
            .insert(0, RefLabel {
                name: "HEAD".to_string(),
                kind: RefKind::Head,
                raw_name: None,
            });
    }

    let layout = GraphLayout::from_commits_cancellable(
        page.commits
            .iter()
            .map(|c| (c.hash.clone(), c.parent_hashes.clone())),
        options.first_parent,
        &cancel,
    )?;

    check_load_cancelled(&cancel)?;

    let commits = page
        .commits
        .iter()
        .map(|c| CommitRow {
            hash: c.hash.clone(),
            parents: c.parent_hashes.clone(),
            subject: c.message.clone(),
            author: c.author.clone(),
            date: c.date,
            refs: refs_by_commit.get(&c.hash).cloned().unwrap_or_default(),
        })
        .collect();

    let repo_label = repo.root.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| path.display().to_string());

    Ok(RepoGraph {
        repo_label,
        path: path.display().to_string(),
        head: head_oid,
        commits,
        layout,
        more_commits_available: page.more,
        refs: refs.snapshot.refs,
    })
}

pub fn format_date_only(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{:04}-{:02}-{:02}", year, month, day)
}

pub fn format_date(seconds: i64) -> String {
    // Howard Hinnant's civil_from_days, UTC.
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    format!("{:04}-{:02}-{:02} {:02}:{:02}", year, month, day, hour, minute)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_format_is_utc_and_stable() {
        assert_eq!(format_date(0), "1970-01-01 00:00");
        assert_eq!(format_date(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_date(-1), "1969-12-31 23:59");
        assert_eq!(format_date_only(0), "1970-01-01");
        assert_eq!(format_date_only(1_700_000_000), "2023-11-14");
        assert_eq!(format_date_only(-1), "1969-12-31");
    }

    #[test]
    fn commit_only_layout_keeps_missing_parents_open_and_never_fakes_head() {
        let layout = GraphLayout::from_commits(
            vec![
                ("A".to_string(), vec!["M".to_string()]),
                ("B".to_string(), vec!["M".to_string()]),
            ],
            false,
        )
        .unwrap();
        assert_eq!(layout.rows.len(), 2);
        assert_eq!(layout.lanes, 2);
        assert_eq!(
            layout.rows[0].segments,
            vec![GraphSegment {
                part: SegmentPart::Outgoing,
                start_column: 0,
                end_column: 0,
                color_index: 0,
            }]
        );
        assert_eq!(
            layout.rows[1].segments,
            vec![
                GraphSegment {
                    part: SegmentPart::Through,
                    start_column: 0,
                    end_column: 0,
                    color_index: 0,
                },
                GraphSegment {
                    part: SegmentPart::Outgoing,
                    start_column: 1,
                    end_column: 0,
                    color_index: 0,
                },
            ]
        );
    }

    #[test]
    fn first_parent_only_retains_only_parent_index_zero() {
        let layout = GraphLayout::from_commits(
            vec![
                ("M".to_string(), vec!["A".to_string(), "B".to_string()]),
                ("A".to_string(), Vec::new()),
                ("B".to_string(), Vec::new()),
            ],
            true,
        )
        .unwrap();
        assert_eq!(layout.rows[0].segments.len(), 1);
        assert_eq!(layout.rows[0].segments[0].end_column, 0);
        assert!(!layout
            .rows
            .iter()
            .flat_map(|row| &row.segments)
            .any(|segment| segment.end_column == 1 && segment.start_column == 0));
    }

    #[test]
    fn segment_budget_rejects_ten_thousand_parents_on_first_row() {
        let parents = (0..10_000).map(|i| i.to_string()).collect();
        let commits = std::iter::once(("merge".into(), parents))
            .chain((0..10_000).map(|i| (i.to_string(), Vec::new())));
        assert_eq!(
            GraphLayout::from_commits(commits, false).err().as_deref(),
            Some("Graph layout exceeds the 1,000,000-segment limit for this view.")
        );
    }

    fn segment_budget_fixture(tail_parents: Vec<String>) -> Vec<(String, Vec<String>)> {
        let parents = std::iter::once("tail".into())
            .chain((0..999).map(|i| format!("absent-{i}")))
            .collect();
        std::iter::once(("merge".into(), parents))
            .chain((0..998).map(|i| (i.to_string(), Vec::new())))
            .chain(std::iter::once(("tail".into(), tail_parents)))
            .collect()
    }

    #[test]
    fn segment_budget_counts_missing_parent_tails_and_includes_the_limit() {
        // Each first-row edge spans exactly 1,000 rows, including the visible
        // parent's incoming leg. One absent parent at the tail adds one more.
        let at_limit = GraphLayout::from_commits(segment_budget_fixture(Vec::new()), false).unwrap();
        assert_eq!(at_limit.rows.len(), 1_000);
        assert_eq!(
            at_limit
                .rows
                .iter()
                .map(|row| row.segments.len())
                .sum::<usize>(),
            1_000_000
        );

        let over_limit = segment_budget_fixture(vec!["another-absent-parent".into()]);
        assert_eq!(
            GraphLayout::from_commits(over_limit, false).err().as_deref(),
            Some("Graph layout exceeds the 1,000,000-segment limit for this view.")
        );
    }

    #[test]
    fn segment_budget_only_counts_retained_parents() {
        let commits = segment_budget_fixture(vec!["another-absent-parent".into()]);
        let layout = GraphLayout::from_commits(commits, true).unwrap();
        assert_eq!(layout.rows.len(), 1_000);
        assert_eq!(
            layout
                .rows
                .iter()
                .map(|row| row.segments.len())
                .sum::<usize>(),
            1_001
        );
    }

    #[test]
    fn segment_budget_does_not_mask_layout_validation() {
        let commits = segment_budget_fixture(vec!["another-absent-parent".into(), "tail".into()]);
        let error = GraphLayout::from_commits(commits, false).unwrap_err();
        assert!(
            error.starts_with("invalid graph history: SelfParent"),
            "{error}"
        );
    }

    #[test]
    fn segment_budget_honours_load_cancellation() {
        let cancel = CancelToken::new();
        cancel.cancel();
        let commits = segment_budget_fixture(Vec::new());
        assert_eq!(
            GraphLayout::from_commits_cancellable(commits, false, &cancel)
                .err()
                .as_deref(),
            Some("Repository load cancelled")
        );
    }

    #[test]
    fn coincident_paint_geometry_is_coalesced_in_first_seen_order() {
        let layout = GraphLayout::from_commits(
            vec![
                ("L".to_string(), vec!["R".to_string()]),
                ("Q".to_string(), vec!["R".to_string()]),
                ("R".to_string(), Vec::new()),
            ],
            false,
        )
        .unwrap();
        assert_eq!(layout.rows[2].segments.len(), 1);
        assert_eq!(
            layout.rows[2].segments[0],
            GraphSegment {
                part: SegmentPart::Incoming,
                start_column: 0,
                end_column: 0,
                color_index: 0,
            }
        );
    }

    #[test]
    fn rejected_layouts_are_reported_without_publishing_rows() {
        let error = GraphLayout::from_commits(
            vec![
                ("A".to_string(), vec!["B".to_string()]),
                ("B".to_string(), vec!["A".to_string()]),
            ],
            false,
        )
        .unwrap_err();
        assert!(error.contains("invalid graph history"), "{error}");
        assert!(error.contains("ParentAboveChild"), "{error}");
    }

    #[test]
    fn git_orders_keep_children_before_retained_parents_for_all_modes() {
        use std::process::{Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};
        use treering_core::types::GraphOrder;

        let root = std::env::temp_dir().join(format!(
            "treering-layout-order-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&root).unwrap();
        let run = |args: &[&str], author: i64, committer: i64| -> String {
            let output = Command::new("git")
                .current_dir(&root)
                .args(args)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_AUTHOR_NAME", "Fixture")
                .env("GIT_AUTHOR_EMAIL", "fixture@example.com")
                .env("GIT_COMMITTER_NAME", "Fixture")
                .env("GIT_COMMITTER_EMAIL", "fixture@example.com")
                .env("GIT_AUTHOR_DATE", format!("{author} +0000"))
                .env("GIT_COMMITTER_DATE", format!("{committer} +0000"))
                .stdin(Stdio::null())
                .output()
                .expect("run fixture git");
            assert!(
                output.status.success(),
                "fixture git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_string()
        };
        let commit = |tree: &str, parents: &[&str], message: &str, author: i64, committer: i64| {
            let mut args = vec!["commit-tree", tree];
            for parent in parents {
                args.push("-p");
                args.push(parent);
            }
            args.push("-m");
            args.push(message);
            run(&args, author, committer)
        };

        run(&["init", "-q", "-b", "main"], 1_700_000_000, 1_700_000_000);
        let tree = run(&["mktree"], 1_700_000_000, 1_700_000_000);
        let base = 1_700_000_000i64;
        let root_commit = commit(&tree, &[], "root", base, base);
        let a = commit(&tree, &[&root_commit], "main A", base + 3_000, base + 500);
        let b = commit(&tree, &[&root_commit], "side B", base + 500, base + 4_000);
        let c = commit(&tree, &[&a], "main C", base + 2_000, base + 200);
        let merge = commit(&tree, &[&c, &b], "skewed merge", base + 1_000, base + 1_500);
        let head = commit(&tree, &[&merge], "main tip", base + 900, base + 900);
        let orphan = commit(&tree, &[], "newer orphan", base + 9_000, base + 9_000);
        run(&["update-ref", "refs/heads/main", &head], 1_700_000_000, 1_700_000_000);
        run(&["update-ref", "refs/tags/latest", &orphan], 1_700_000_000, 1_700_000_000);

        for order in [GraphOrder::Date, GraphOrder::AuthorDate, GraphOrder::Topo] {
            for first_parent in [false, true] {
                let mut options = default_graph_options();
                options.order = order;
                options.first_parent = first_parent;
                let graph = load_query_cancellable(
                    &root,
                    &GraphQuery {
                        options,
                        branches: None,
                    },
                    100,
                    CancelToken::new(),
                )
                .unwrap();

                assert_eq!(
                    graph.head.as_deref(),
                    Some(head.as_str()),
                    "the real HEAD must survive even when another root is displayed first"
                );
                assert_eq!(
                    graph.commits.first().map(|commit| commit.hash.as_str()),
                    Some(orphan.as_str()),
                    "the disconnected newer root must be displayed before HEAD"
                );
                assert_eq!(graph.layout.rows.len(), graph.commits.len());
                assert!(
                    graph.commits.iter().any(|commit| commit.hash == head),
                    "HEAD commit must be displayed"
                );
                let positions: HashMap<&str, usize> = graph
                    .commits
                    .iter()
                    .enumerate()
                    .map(|(index, commit)| (commit.hash.as_str(), index))
                    .collect();
                for (index, commit) in graph.commits.iter().enumerate() {
                    let retained = if first_parent {
                        commit.parents.get(..1).unwrap_or(&[])
                    } else {
                        &commit.parents
                    };
                    for parent in retained {
                        if let Some(parent_index) = positions.get(parent.as_str()) {
                            assert!(
                                *parent_index > index,
                                "{order:?} first_parent={first_parent} put parent {parent} \
                                 before child {} at rows {parent_index} <= {index}",
                                commit.hash
                            );
                        }
                    }
                }
            }
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn discovery_excludes_selected_repo_and_nested_marker() {
        let base = std::env::temp_dir().join(format!(
            "treering-discovery-{}",
            std::process::id()
        ));
        let repo = base.join("repo");
        let selected = repo.join("sub");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&selected).unwrap();
        let env = discovery_environment(&selected).unwrap();
        let canonical_repo = fs::canonicalize(&repo).unwrap();
        let canonical_selected = fs::canonicalize(&selected).unwrap();
        assert!(env.excluded.contains(&canonical_repo));
        assert!(env.excluded.contains(&canonical_selected));
        let _ = fs::remove_dir_all(&base);
    }
}
