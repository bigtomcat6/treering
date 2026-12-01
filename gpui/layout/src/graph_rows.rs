//! Display rows and the layout adapter, ported from the reference TypeScript
//! graph-rows implementation.

use std::collections::HashMap;

use treering_core::types::{ChangeTarget, GraphCommit, GraphResult, UncommittedSummary};
use serde::Serialize;

use crate::LayoutCommit;

/// The uncommitted node has no wire OID. `*` is the local marker and can never
/// be a Git object id.
pub const UNCOMMITTED_ROW_KEY: &str = "*";

/// One display row: the local uncommitted node first, then commits in backend
/// order. Stash rows keep their transient stash id in `target` while the row key
/// stays the displayed OID.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphRow<'a> {
    pub key: &'a str,
    pub target: ChangeTarget,
    pub commit: Option<&'a GraphCommit>,
    pub uncommitted: Option<&'a UncommittedSummary>,
}

/// Rows in display order.
pub fn graph_rows(result: &GraphResult) -> Vec<GraphRow<'_>> {
    let mut rows =
        Vec::with_capacity(result.commits.len() + usize::from(result.uncommitted.is_some()));
    if let Some(uncommitted) = result.uncommitted.as_ref() {
        rows.push(GraphRow {
            key: UNCOMMITTED_ROW_KEY,
            target: ChangeTarget::Uncommitted,
            commit: None,
            uncommitted: Some(uncommitted),
        });
    }
    for commit in &result.commits {
        let target = match commit.stash.as_ref() {
            Some(stash) => ChangeTarget::Stash {
                stash_id: stash.stash_id.clone(),
            },
            None => ChangeTarget::Commit {
                oid: commit.hash.clone(),
            },
        };
        rows.push(GraphRow {
            key: commit.hash.as_str(),
            target,
            commit: Some(commit),
            uncommitted: None,
        });
    }
    rows
}

/// Adapter to the layout's `{hash, parentHashes}` input. Row keys and layout
/// vertices share one identity: wire parent OIDs are mapped to displayed row
/// keys when the parent is on this page and stay raw wire OIDs otherwise.
pub fn layout_graph_rows(rows: &[GraphRow<'_>]) -> Vec<LayoutCommit> {
    let mut key_by_oid: HashMap<&str, &str> = HashMap::new();
    for row in rows {
        if let Some(commit) = row.commit {
            key_by_oid.entry(commit.hash.as_str()).or_insert(row.key);
        }
    }
    rows.iter()
        .map(|row| {
            let mut parent_hashes = Vec::new();
            if let Some(commit) = row.commit {
                parent_hashes.reserve(commit.parents.len());
                for parent in &commit.parents {
                    parent_hashes.push(
                        key_by_oid
                            .get(parent.as_str())
                            .copied()
                            .unwrap_or(parent)
                            .to_string(),
                    );
                }
            } else if let Some(uncommitted) = row.uncommitted {
                parent_hashes.push(
                    key_by_oid
                        .get(uncommitted.parent_oid.as_str())
                        .copied()
                        .unwrap_or(uncommitted.parent_oid.as_str())
                        .to_string(),
                );
            }
            LayoutCommit {
                hash: row.key.to_string(),
                parent_hashes,
            }
        })
        .collect()
}
