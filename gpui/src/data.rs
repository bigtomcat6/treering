//! Read-only data loading and small shared types for the GPUI frontend.
//!
//! Core discovery and graph reads run on the caller's worker thread; this module
//! never touches the GPUI main thread.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use treering_core::exec::CancelToken;
use treering_core::git::{
    Budget, DiscoveryEnv, NativeRef, RootSelection, Runner, discover_git, discover_repo, graph_roots,
    read_graph_log, read_graph_refs,
};
use treering_core::types::{GraphDateType, GraphOptions, GraphOrder};
use treering_graph::{GraphLayout, LayoutCommit, build_graph_layout};

pub const DEFAULT_COMMIT_LIMIT: usize = 100_000;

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

/// The default graph request, matching the #29 read: date order, all refs, no
/// first-parent restriction and author dates.
pub fn default_graph_options() -> GraphOptions {
    GraphOptions {
        order: GraphOrder::Date,
        first_parent: false,
        include_reflogs: false,
        show_remote_branches: true,
        hidden_remotes: Vec::new(),
        show_remote_heads: true,
        show_tags: true,
        show_commits_only_referenced_by_tags: true,
        show_stashes: true,
        show_uncommitted: false,
        show_untracked: false,
        use_mailmap: false,
        date_type: GraphDateType::Author,
    }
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

#[derive(Clone, Debug)]
pub struct RepoGraph {
    pub repo_label: String,
    pub path: String,
    pub head: Option<String>,
    pub commits: Vec<CommitRow>,
    pub layout: GraphLayout,
    pub lanes: usize,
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

    if cancel.is_cancelled() {
        return Err("Repository load cancelled".into());
    }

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

    let layout_commits: Vec<LayoutCommit> = page
        .commits
        .iter()
        .map(|c| LayoutCommit {
            hash: c.hash.clone(),
            parent_hashes: c.parent_hashes.clone(),
        })
        .collect();
    let layout = build_graph_layout(&layout_commits, head_oid.as_deref());
    let lanes = layout.lanes;

    if cancel.is_cancelled() {
        return Err("Repository load cancelled".into());
    }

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
        lanes,
        more_commits_available: page.more,
        refs: refs.snapshot.refs,
    })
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
