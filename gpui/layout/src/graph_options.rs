//! Graph request composition, ported from the reference TypeScript implementation.
//!
//! Only the graph-relevant settings are modelled. A caller holding the full
//! 77-key settings map can use [`GraphSettings::from_values`], which reads the
//! same keys as the TypeScript `GG.SettingsValues` lookup; the GPUI settings
//! owner may also construct the struct directly.

use std::collections::HashSet;

use treering_core::types::{
    GraphDateType, GraphOptions, GraphOrder, GraphRef, GraphResult, GraphSelection, HeadKind,
    Override, RefType, RepoCommitOrdering, RepoState,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The settings whose values feed the graph request and initial selection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphSettings {
    #[serde(rename = "repository.commits.order")]
    pub commit_order: CommitOrderSetting,
    #[serde(rename = "repository.includeCommitsMentionedByReflogs")]
    pub include_reflogs: bool,
    #[serde(rename = "repository.onlyFollowFirstParent")]
    pub only_follow_first_parent: bool,
    #[serde(rename = "repository.onLoad.showCheckedOutBranch")]
    pub show_checked_out_branch: bool,
    #[serde(rename = "repository.onLoad.showSpecificBranches")]
    pub show_specific_branches: Vec<String>,
    #[serde(rename = "repository.showRemoteBranches")]
    pub show_remote_branches: bool,
    #[serde(rename = "repository.showRemoteHeads")]
    pub show_remote_heads: bool,
    #[serde(rename = "repository.showTags")]
    pub show_tags: bool,
    #[serde(rename = "repository.showCommitsOnlyReferencedByTags")]
    pub show_commits_only_referenced_by_tags: bool,
    #[serde(rename = "repository.showStashes")]
    pub show_stashes: bool,
    #[serde(rename = "repository.showUncommittedChanges")]
    pub show_uncommitted: bool,
    #[serde(rename = "repository.showUntrackedFiles")]
    pub show_untracked: bool,
    #[serde(rename = "repository.useMailmap")]
    pub use_mailmap: bool,
    #[serde(rename = "date.type")]
    pub date_type: DateTypeSetting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommitOrderSetting {
    #[serde(rename = "date")]
    Date,
    #[serde(rename = "author-date")]
    AuthorDate,
    #[serde(rename = "topo")]
    Topo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DateTypeSetting {
    #[serde(rename = "Author Date")]
    AuthorDate,
    #[serde(rename = "Commit Date")]
    CommitDate,
}

impl GraphSettings {
    /// Read the graph-relevant keys out of the backend `SettingsResult.values`
    /// map. Unknown keys (the rest of the settings) are ignored.
    pub fn from_values(values: &serde_json::Map<String, Value>) -> Result<Self, serde_json::Error> {
        serde_json::from_value(Value::Object(values.clone()))
    }
}

/// Effective values after repository overrides. `values` carries the resolved
/// graph settings and `hidden_remotes` is the other request input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRepoOverrides {
    pub values: GraphSettings,
    pub hidden_remotes: Vec<String>,
}

fn override_value(override_: Override, global: bool) -> bool {
    match override_ {
        Override::Enabled => true,
        Override::Disabled => false,
        Override::Default => global,
    }
}

fn repo_order(override_: RepoCommitOrdering, global: CommitOrderSetting) -> CommitOrderSetting {
    match override_ {
        RepoCommitOrdering::Default => global,
        RepoCommitOrdering::Date => CommitOrderSetting::Date,
        RepoCommitOrdering::AuthorDate => CommitOrderSetting::AuthorDate,
        RepoCommitOrdering::Topo => CommitOrderSetting::Topo,
    }
}

/// Resolve repository overrides over the current global settings.
pub fn effective_repo_overrides(
    values: &GraphSettings,
    repo: Option<&RepoState>,
) -> EffectiveRepoOverrides {
    let Some(repo) = repo else {
        return EffectiveRepoOverrides {
            values: values.clone(),
            hidden_remotes: Vec::new(),
        };
    };
    let mut effective = values.clone();
    effective.commit_order = repo_order(repo.commit_ordering, values.commit_order);
    effective.include_reflogs = override_value(
        repo.include_commits_mentioned_by_reflogs,
        values.include_reflogs,
    );
    effective.only_follow_first_parent = override_value(
        repo.only_follow_first_parent,
        values.only_follow_first_parent,
    );
    effective.show_checked_out_branch = override_value(
        repo.on_repo_load_show_checked_out_branch,
        values.show_checked_out_branch,
    );
    // null follows the global setting; [] is the repository's explicit "none".
    effective.show_specific_branches = repo
        .on_repo_load_show_specific_branches
        .clone()
        .unwrap_or_else(|| values.show_specific_branches.clone());
    effective.show_remote_branches =
        override_value(repo.show_remote_branches, values.show_remote_branches);
    effective.show_stashes = override_value(repo.show_stashes, values.show_stashes);
    effective.show_tags = override_value(repo.show_tags, values.show_tags);
    EffectiveRepoOverrides {
        values: effective,
        hidden_remotes: repo.hide_remotes.clone(),
    }
}

/// The single settings-to-wire mapping. `include_remote` is the current toolbar
/// remote-branch toggle; when omitted the effective setting is used.
pub fn graph_options(
    values: &GraphSettings,
    include_remote: Option<bool>,
    repo: Option<&RepoState>,
) -> GraphOptions {
    let effective = effective_repo_overrides(values, repo);
    let values = &effective.values;
    GraphOptions {
        order: match values.commit_order {
            CommitOrderSetting::Date => GraphOrder::Date,
            CommitOrderSetting::AuthorDate => GraphOrder::AuthorDate,
            CommitOrderSetting::Topo => GraphOrder::Topo,
        },
        first_parent: values.only_follow_first_parent,
        include_reflogs: values.include_reflogs,
        show_remote_branches: include_remote.unwrap_or(values.show_remote_branches),
        hidden_remotes: effective.hidden_remotes,
        show_remote_heads: values.show_remote_heads,
        show_tags: values.show_tags,
        show_commits_only_referenced_by_tags: values.show_commits_only_referenced_by_tags,
        show_stashes: values.show_stashes,
        show_uncommitted: values.show_uncommitted,
        show_untracked: values.show_untracked,
        use_mailmap: values.use_mailmap,
        date_type: match values.date_type {
            DateTypeSetting::AuthorDate => GraphDateType::Author,
            DateTypeSetting::CommitDate => GraphDateType::Commit,
        },
    }
}

/// Exact warning shown when the checked-out branch is enabled but its identity
/// cannot be proven from the current refs.
pub const UNVERIFIED_CURRENT_BRANCH: &str =
    "已启用打开仓库时显示当前分支，但无法唯一核实当前分支引用。";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InitialSelection {
    pub selection: GraphSelection,
    pub warning: Option<String>,
}

fn is_control(code_point: u32) -> bool {
    (0x00..=0x1f).contains(&code_point) || (0x7f..=0x9f).contains(&code_point)
}

/// Forward counterpart of `git/paths.rs::display_bytes` for real UTF-8 names.
fn display_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for character in name.chars() {
        match character {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if is_control(character as u32) => {
                out.push_str(&format!("\\u{{{:X}}}", character as u32));
            }
            _ => out.push(character),
        }
    }
    out
}

fn current_ref(result: &GraphResult) -> Option<&GraphRef> {
    let head = &result.head;
    if head.kind != HeadKind::Attached {
        return None;
    }
    let branch_name = head.branch_name.as_deref()?;
    let oid = head.oid.as_deref()?;
    let mut found = None;
    for reference in &result.refs {
        if reference.r#type == RefType::Head
            && reference.name == branch_name
            && reference.commit_oid.as_deref() == Some(oid)
            && reference.symbolic_target.is_none()
        {
            if found.is_some() {
                return None;
            }
            found = Some(reference);
        }
    }
    found
}

/// First load: combine the checked-out branch (when enabled) with the configured
/// specific branch names. Unknown names are dropped for this query.
pub fn initial_selection(
    result: &GraphResult,
    values: &GraphSettings,
    repo: Option<&RepoState>,
) -> InitialSelection {
    let effective = effective_repo_overrides(values, repo);
    let show_current = effective.values.show_checked_out_branch;
    let specific = &effective.values.show_specific_branches;

    let mut selected: Option<&GraphRef> = None;
    let mut warning = None;
    if show_current {
        selected = current_ref(result);
        // Detached and unborn heads are valid states, not errors. Only an attached
        // head without one provable local ref is a warning.
        if selected.is_none() && result.head.kind == HeadKind::Attached {
            warning = Some(UNVERIFIED_CURRENT_BRANCH.to_string());
        }
    }

    let mut ref_ids: Vec<String> = selected
        .map(|reference| reference.ref_id.clone())
        .into_iter()
        .collect();
    let mut selected_ids: HashSet<String> = ref_ids.iter().cloned().collect();
    let mut seen_names: HashSet<&str> = HashSet::new();
    let mut names: Vec<String> = Vec::new();
    for name in specific {
        if !seen_names.insert(name.as_str()) {
            continue;
        }
        let display = display_name(name);
        let reference = result
            .refs
            .iter()
            .find(|candidate| candidate.r#type == RefType::Head && candidate.name == display)
            .or_else(|| {
                result.refs.iter().find(|candidate| {
                    candidate.r#type == RefType::Remote && candidate.name == display
                })
            });
        // Missing entries and the already-selected current ref stay out of `names`;
        // the current ref always wins when both intents name the same branch.
        let Some(reference) = reference else { continue };
        if !selected_ids.insert(reference.ref_id.clone()) {
            continue;
        }
        names.push(name.clone());
        if names.len() == 64 {
            break;
        }
    }

    let selection = if ref_ids.is_empty() && names.is_empty() {
        GraphSelection::All
    } else {
        GraphSelection::Branches {
            ref_ids: std::mem::take(&mut ref_ids),
            names,
            globs: Vec::new(),
        }
    };
    InitialSelection { selection, warning }
}

/// Refresh only rebinds the original refId intent through `previous_refs`
/// identity (type + name) and then a unique match in `next.refs`.
pub fn refresh_selection(
    sent: &GraphSelection,
    previous_refs: &[GraphRef],
    next: &GraphResult,
) -> Option<GraphSelection> {
    let (sent_ref_ids, names, globs) = match sent {
        GraphSelection::All => return Some(GraphSelection::All),
        GraphSelection::Head => return Some(GraphSelection::Head),
        GraphSelection::Branches {
            ref_ids,
            names,
            globs,
        } => (ref_ids, names, globs),
    };

    let mut ref_ids = Vec::new();
    let mut rebound = HashSet::new();
    for old_ref_id in sent_ref_ids {
        let old: Vec<&GraphRef> = previous_refs
            .iter()
            .filter(|reference| &reference.ref_id == old_ref_id)
            .collect();
        if old.len() != 1 {
            continue;
        }
        let matches: Vec<&GraphRef> = next
            .refs
            .iter()
            .filter(|reference| reference.r#type == old[0].r#type && reference.name == old[0].name)
            .collect();
        if matches.len() != 1 || rebound.contains(&matches[0].ref_id) {
            continue;
        }
        rebound.insert(matches[0].ref_id.clone());
        ref_ids.push(matches[0].ref_id.clone());
    }

    if ref_ids.is_empty() && names.is_empty() && globs.is_empty() {
        return None;
    }
    Some(GraphSelection::Branches {
        ref_ids,
        names: names.clone(),
        globs: globs.clone(),
    })
}
