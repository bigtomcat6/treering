//! The local context-menu projection for commit rows, ref badges, stash rows
//! and the synthetic uncommitted row.
//!
//! The menu is built only from the prepared `Service` graph, never from the
//! read-only paint snapshot: HEAD attachment comes from the authoritative
//! `HeadState`, and a target that is no longer in that graph produces no menu.
//! Remote sync, review, repository-settings and integration entries are
//! deliberately absent; remote branch actions beyond checkout remain T14.

use treering_core::types::{GraphResult, GraphStash, HeadKind, RefType};

use crate::app_state::{ContextTarget, GraphRequest, GraphSelectionRequest, RowTarget};

use super::copy;
use super::engine::{LocalAction, LocalTarget};

/// One menu entry. Copy and branch-filter entries never run Git; only
/// [`MenuCommand::Write`] reaches the confirmed action path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MenuCommand {
    Write(LocalAction),
    Copy(CopyKind),
    TagDetails,
    BranchFilter { raw_ref: Vec<u8>, select: bool },
}

/// The exact text a copy entry places on the clipboard. Values are captured
/// from the retained graph, not rebuilt from a display label.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CopyKind {
    CommitHash(String),
    ShortHash(String),
    Subject(String),
    BranchName(String),
    StashSelector(String),
    StashHash(String),
    TagName(String),
}

impl CopyKind {
    pub(crate) fn text(&self) -> &str {
        match self {
            Self::CommitHash(value)
            | Self::ShortHash(value)
            | Self::Subject(value)
            | Self::BranchName(value)
            | Self::StashSelector(value)
            | Self::StashHash(value)
            | Self::TagName(value) => value,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct MenuItem {
    pub label: &'static str,
    pub command: MenuCommand,
    pub disabled_reason: Option<String>,
}

pub(crate) fn build(
    graph: &GraphResult,
    target: &ContextTarget,
    request: &GraphRequest,
    stale: bool,
    read_only: bool,
) -> Vec<MenuItem> {
    let mut items = match (&target.target, &target.raw_ref) {
        (RowTarget::Commit { .. }, Some(raw)) => ref_menu(graph, target, raw, request),
        (RowTarget::Commit { .. }, None) => commit_menu(graph, target),
        (RowTarget::Stash { stash_id }, None) => stash_menu(graph, stash_id),
        (RowTarget::Uncommitted, None) => uncommitted_menu(),
        _ => Vec::new(),
    };
    let reason = if stale {
        Some(copy::GRAPH_STALE.to_string())
    } else if read_only {
        Some(copy::READ_ONLY.to_string())
    } else {
        None
    };
    if let Some(reason) = reason {
        for item in &mut items {
            if matches!(item.command, MenuCommand::Write(_)) && item.disabled_reason.is_none() {
                item.disabled_reason = Some(reason.clone());
            }
        }
    }
    items
}

fn write(label: &'static str, action: LocalAction) -> MenuItem {
    MenuItem {
        label,
        command: MenuCommand::Write(action),
        disabled_reason: None,
    }
}

fn copy(label: &'static str, kind: CopyKind) -> MenuItem {
    MenuItem {
        label,
        command: MenuCommand::Copy(kind),
        disabled_reason: None,
    }
}

fn commit_menu(graph: &GraphResult, target: &ContextTarget) -> Vec<MenuItem> {
    let Some(target_oid) = target.commit_oid() else {
        return Vec::new();
    };
    let Some(commit) = graph
        .commits
        .iter()
        .find(|commit| commit.hash == target_oid)
    else {
        return Vec::new();
    };
    let oid = commit.hash.clone();
    let parent_index = if commit.parents.len() > 1 {
        Some(1)
    } else {
        None
    };
    let mut items = vec![
        write(
            copy::MENU_CHECKOUT_COMMIT,
            LocalAction::CheckoutCommit { oid: oid.clone() },
        ),
        write(
            copy::MENU_CREATE_BRANCH,
            LocalAction::CreateBranch {
                target_oid: oid.clone(),
                name: String::new(),
                checkout: false,
                force: false,
            },
        ),
        write(
            copy::MENU_ADD_TAG,
            LocalAction::AddTag {
                target_oid: oid.clone(),
                name: String::new(),
                tag_type: treering_core::types::TagType::Annotated,
                message: String::new(),
                force: false,
            },
        ),
        write(
            copy::MENU_MERGE,
            LocalAction::Merge {
                target: LocalTarget::Commit(oid.clone()),
                no_fast_forward: false,
                squash: false,
                no_commit: false,
            },
        ),
        write(
            copy::MENU_REBASE,
            LocalAction::Rebase {
                target: LocalTarget::Commit(oid.clone()),
                ignore_date: false,
            },
        ),
        write(
            copy::MENU_CHERRY_PICK,
            LocalAction::CherryPick {
                oid: oid.clone(),
                parent_index,
                record_origin: false,
                no_commit: false,
            },
        ),
        write(
            copy::MENU_REVERT,
            LocalAction::Revert {
                oid: oid.clone(),
                parent_index,
            },
        ),
    ];
    if graph.head.kind != HeadKind::Unborn {
        items.push(write(
            copy::MENU_RESET,
            LocalAction::ResetBranch {
                oid: oid.clone(),
                mode: treering_core::types::ResetMode::Mixed,
            },
        ));
        items.push(write(
            copy::MENU_DROP_COMMIT,
            LocalAction::DropCommit { oid: oid.clone() },
        ));
    }
    items.push(copy(
        copy::MENU_COPY_COMMIT_HASH,
        CopyKind::CommitHash(oid.clone()),
    ));
    items.push(copy(
        copy::MENU_COPY_SHORT_HASH,
        CopyKind::ShortHash(short_hash(&oid)),
    ));
    items.push(copy(
        copy::MENU_COPY_SUBJECT,
        // The escaped display string stays untouched; clipboard copy uses the
        // exact UTF-8 subject when the original bytes are valid UTF-8.
        CopyKind::Subject(
            commit
                .subject_utf8
                .clone()
                .unwrap_or_else(|| commit.message.clone()),
        ),
    ));
    items
}

fn stash_menu(graph: &GraphResult, stash_id: &str) -> Vec<MenuItem> {
    let Some(stash) = find_stash(graph, stash_id) else {
        return Vec::new();
    };
    let commit_hash = format!(
        "{}",
        graph
            .commits
            .iter()
            .find(|commit| commit.stash.as_ref().is_some_and(|entry| entry.stash_id == stash_id))
            .map(|commit| commit.hash.clone())
            .unwrap_or_default()
    );
    vec![
        write(
            copy::MENU_STASH_APPLY,
            LocalAction::StashApply {
                stash_id: stash_id.to_string(),
                reinstate_index: true,
            },
        ),
        write(
            copy::MENU_STASH_POP,
            LocalAction::StashPop {
                stash_id: stash_id.to_string(),
                reinstate_index: true,
            },
        ),
        write(
            copy::MENU_STASH_BRANCH,
            LocalAction::StashBranch {
                stash_id: stash_id.to_string(),
                branch_name: String::new(),
            },
        ),
        write(
            copy::MENU_STASH_DROP,
            LocalAction::StashDrop {
                stash_id: stash_id.to_string(),
            },
        ),
        copy(
            copy::MENU_COPY_STASH_NAME,
            CopyKind::StashSelector(stash.selector.clone()),
        ),
        copy(
            copy::MENU_COPY_STASH_HASH,
            CopyKind::StashHash(commit_hash),
        ),
    ]
}

fn uncommitted_menu() -> Vec<MenuItem> {
    vec![
        write(
            copy::MENU_STASH_CHANGES,
            LocalAction::StashPush {
                message: String::new(),
                include_untracked: false,
            },
        ),
        write(
            copy::MENU_RESET_UNCOMMITTED,
            LocalAction::ResetUncommitted {
                mode: treering_core::types::UncommittedResetMode::Mixed,
            },
        ),
        write(
            copy::MENU_CLEAN_UNTRACKED,
            LocalAction::CleanUntracked { directories: false },
        ),
    ]
}

fn find_stash<'a>(graph: &'a GraphResult, stash_id: &str) -> Option<&'a GraphStash> {
    graph
        .commits
        .iter()
        .find_map(|commit| commit.stash.as_ref().filter(|entry| entry.stash_id == stash_id))
}

/// The one authoritative current-branch test: an attached `HeadState` naming
/// this exact local ref. Counting branches at a tip is never evidence.
pub(crate) fn is_current_branch_raw(graph: &GraphResult, raw: &[u8]) -> bool {
    let Some(name) = raw.strip_prefix(b"refs/heads/") else {
        return false;
    };
    graph.head.kind == HeadKind::Attached
        && graph.head.branch_name.as_deref()
            == Some(treering_core::git::display_bytes(name).0.as_str())
}

fn ref_menu(
    graph: &GraphResult,
    target: &ContextTarget,
    raw: &[u8],
    request: &GraphRequest,
) -> Vec<MenuItem> {
    let (kind, short) = if let Some(short) = raw.strip_prefix(b"refs/heads/") {
        (RefType::Head, short)
    } else if let Some(short) = raw.strip_prefix(b"refs/remotes/") {
        (RefType::Remote, short)
    } else if let Some(short) = raw.strip_prefix(b"refs/tags/") {
        (RefType::Tag, short)
    } else {
        return Vec::new();
    };
    let name = treering_core::git::display_bytes(short).0;
    let Some(reference) = graph
        .refs
        .iter()
        .find(|reference| reference.r#type == kind && reference.name == name)
    else {
        return Vec::new();
    };
    if reference.commit_oid.as_deref() != target.commit_oid() {
        return Vec::new();
    }
    match kind {
        RefType::Head => {
            let current = is_current_branch_raw(graph, raw);
            let disabled = |reason: &str| {
                if current {
                    Some(reason.to_string())
                } else {
                    None
                }
            };
            let filter = branch_filter_command(request, &reference.ref_id);
            let mut items = vec![
                MenuItem {
                    label: copy::MENU_CHECKOUT,
                    command: MenuCommand::Write(LocalAction::CheckoutBranch {
                        raw_ref: raw.to_vec(),
                    }),
                    disabled_reason: disabled(copy::CURRENT_BRANCH_CHECKOUT),
                },
                MenuItem {
                    label: copy::MENU_RENAME,
                    command: MenuCommand::Write(LocalAction::RenameBranch {
                        raw_ref: raw.to_vec(),
                        new_name: reference.name.clone(),
                    }),
                    disabled_reason: None,
                },
                MenuItem {
                    label: copy::MENU_DELETE,
                    command: MenuCommand::Write(LocalAction::DeleteBranch {
                        raw_ref: raw.to_vec(),
                        force: false,
                    }),
                    disabled_reason: disabled(copy::CURRENT_BRANCH_DELETE),
                },
                MenuItem {
                    label: copy::MENU_MERGE,
                    command: MenuCommand::Write(LocalAction::Merge {
                        target: LocalTarget::Ref(raw.to_vec()),
                        no_fast_forward: false,
                        squash: false,
                        no_commit: false,
                    }),
                    disabled_reason: disabled(copy::CURRENT_BRANCH_MERGE),
                },
                MenuItem {
                    label: copy::MENU_REBASE,
                    command: MenuCommand::Write(LocalAction::Rebase {
                        target: LocalTarget::Ref(raw.to_vec()),
                        ignore_date: false,
                    }),
                    disabled_reason: disabled(copy::CURRENT_BRANCH_REBASE),
                },
                copy(
                    copy::MENU_COPY_BRANCH_NAME,
                    CopyKind::BranchName(reference.name.clone()),
                ),
            ];
            if let Some((label, select, reason)) = filter {
                items.push(MenuItem {
                    label,
                    command: MenuCommand::BranchFilter {
                        raw_ref: raw.to_vec(),
                        select,
                    },
                    disabled_reason: reason,
                });
            }
            items
        }
        RefType::Remote => {
            if reference.symbolic_target.is_some() {
                return Vec::new();
            }
            let suggested = remote_branch_name(graph, reference);
            if suggested.is_empty() {
                return Vec::new();
            }
            let filter = branch_filter_command(request, &reference.ref_id);
            let mut items = vec![
                write(
                    copy::MENU_CHECKOUT_REMOTE,
                    LocalAction::CheckoutRemoteBranch {
                        raw_ref: raw.to_vec(),
                        branch_name: suggested,
                    },
                ),
                write(
                    copy::MENU_MERGE,
                    LocalAction::Merge {
                        target: LocalTarget::Ref(raw.to_vec()),
                        no_fast_forward: false,
                        squash: false,
                        no_commit: false,
                    },
                ),
                copy(
                    copy::MENU_COPY_BRANCH_NAME,
                    CopyKind::BranchName(reference.name.clone()),
                ),
            ];
            if let Some((label, select, reason)) = filter {
                items.push(MenuItem {
                    label,
                    command: MenuCommand::BranchFilter {
                        raw_ref: raw.to_vec(),
                        select,
                    },
                    disabled_reason: reason,
                });
            }
            items
        }
        RefType::Tag => vec![
            MenuItem {
                label: copy::MENU_VIEW_TAG_DETAILS,
                command: MenuCommand::TagDetails,
                disabled_reason: None,
            },
            copy(
                copy::MENU_COPY_TAG_NAME,
                CopyKind::TagName(reference.name.clone()),
            ),
            write(
                copy::MENU_DELETE_TAG,
                LocalAction::DeleteTag {
                    raw_ref: raw.to_vec(),
                },
            ),
        ],
    }
}

/// Select replaces the graph request with this one ref; remove returns to the
/// unfiltered request. `None` means this ref cannot participate in the filter.
fn branch_filter_command(
    request: &GraphRequest,
    ref_id: &str,
) -> Option<(&'static str, bool, Option<String>)> {
    match &request.selection {
        GraphSelectionRequest::Branches { ref_ids, globs, .. }
            if ref_ids.len() == 1 && globs.is_empty() && ref_ids[0] == ref_id =>
        {
            Some((copy::MENU_REMOVE_FROM_FILTER, false, None))
        }
        GraphSelectionRequest::All => Some((copy::MENU_SELECT_IN_FILTER, true, None)),
        GraphSelectionRequest::Head => Some((
            copy::MENU_SELECT_IN_FILTER,
            true,
            Some(copy::FILTER_CLEARS_HEAD.to_string()),
        )),
        GraphSelectionRequest::Branches { .. } => Some((
            copy::MENU_SELECT_IN_FILTER,
            true,
            Some(copy::FILTER_REPLACES.to_string()),
        )),
    }
}

/// Longest configured remote name first, then the ref's own remote field, then
/// the legacy first-slash fallback. The display name is never split for any
/// other purpose.
fn remote_branch_name(
    graph: &GraphResult,
    reference: &treering_core::types::GraphRef,
) -> String {
    let mut best: Option<&str> = None;
    for remote in &graph.remotes {
        if reference.name.starts_with(&format!("{remote}/"))
            && best.is_none_or(|current| remote.len() > current.len())
        {
            best = Some(remote);
        }
    }
    if let Some(remote) = reference.remote.as_deref() {
        if reference.name.starts_with(&format!("{remote}/"))
            && best.is_none_or(|current| remote.len() > current.len())
        {
            best = Some(remote);
        }
    }
    if let Some(remote) = best {
        return reference.name[remote.len() + 1..].to_string();
    }
    reference
        .name
        .split_once('/')
        .map(|(_, branch)| branch.to_string())
        .unwrap_or_default()
}

fn short_hash(oid: &str) -> String {
    oid.chars().take(7).collect()
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use treering_core::types::{
        EffectiveSelection, GraphCommit, GraphRef, HeadState, HistoryState,
    };

    const HASH: &str = "1111111111111111111111111111111111111111";

    fn graph(attached: bool) -> GraphResult {
        GraphResult {
            query_id: "graph_1".into(),
            head: HeadState {
                kind: if attached {
                    HeadKind::Attached
                } else {
                    HeadKind::Detached
                },
                oid: Some(HASH.into()),
                branch_name: attached.then(|| "main".into()),
            },
            refs: vec![GraphRef {
                ref_id: "ref_1".into(),
                name: "main".into(),
                r#type: RefType::Head,
                commit_oid: Some(HASH.into()),
                object_oid: HASH.into(),
                symbolic_target: None,
                annotated: false,
                remote: None,
            }],
            branch_options: Vec::new(),
            remotes: Vec::new(),
            selection: EffectiveSelection::All,
            commits: vec![GraphCommit {
                hash: HASH.into(),
                parents: Vec::new(),
                author: "Fixture".into(),
                email: "fixture@example.invalid".into(),
                date: 0,
                message: "fixture".into(),
                subject_utf8: Some("fixture".into()),
                labels: Vec::new(),
                stash: None,
            }],
            uncommitted: None,
            requested_count: 1,
            more_commits_available: false,
            limit_reached: false,
            warnings: Vec::new(),
            state: HistoryState::Ready,
        }
    }

    fn target(raw: Option<Vec<u8>>) -> ContextTarget {
        ContextTarget {
            repo_epoch: 1,
            graph_revision: 1,
            target: crate::app_state::RowTarget::Commit { oid: HASH.into() },
            raw_ref: raw,
            position: gpui::point(gpui::px(1.0), gpui::px(1.0)),
        }
    }

    fn all() -> GraphRequest {
        GraphRequest {
            selection: GraphSelectionRequest::All,
            options: crate::data::default_graph_options(),
        }
    }

    #[test]
    fn commit_menu_covers_write_copy_and_drop() {
        let items = build(&graph(true), &target(None), &all(), false, false);
        let labels: Vec<_> = items.iter().map(|item| item.label).collect();
        assert_eq!(
            labels,
            vec![
                copy::MENU_CHECKOUT_COMMIT,
                copy::MENU_CREATE_BRANCH,
                copy::MENU_ADD_TAG,
                copy::MENU_MERGE,
                copy::MENU_REBASE,
                copy::MENU_CHERRY_PICK,
                copy::MENU_REVERT,
                copy::MENU_RESET,
                copy::MENU_DROP_COMMIT,
                copy::MENU_COPY_COMMIT_HASH,
                copy::MENU_COPY_SHORT_HASH,
                copy::MENU_COPY_SUBJECT,
            ]
        );
        assert!(items.iter().all(|item| item.disabled_reason.is_none()));
        assert_eq!(
            items[9].command.clone(),
            MenuCommand::Copy(CopyKind::CommitHash(HASH.into()))
        );
    }

    #[test]
    fn stale_graph_disables_only_writes() {
        let items = build(&graph(true), &target(None), &all(), true, false);
        for item in &items {
            match &item.command {
                MenuCommand::Write(_) => assert_eq!(
                    item.disabled_reason.as_deref(),
                    Some(copy::GRAPH_STALE)
                ),
                _ => assert!(item.disabled_reason.is_none(), "{}", item.label),
            }
        }
    }

    #[test]
    fn read_only_disables_only_writes() {
        let items = build(&graph(true), &target(None), &all(), false, true);
        for item in &items {
            match &item.command {
                MenuCommand::Write(_) => assert_eq!(
                    item.disabled_reason.as_deref(),
                    Some(copy::READ_ONLY)
                ),
                _ => assert!(item.disabled_reason.is_none(), "{}", item.label),
            }
        }
    }

    #[test]
    fn current_branch_entries_use_authoritative_head_state() {
        let graph = graph(true);
        let items = build(&graph, &target(Some(b"refs/heads/main".to_vec())), &all(), false, false);
        assert_eq!(items[0].disabled_reason.as_deref(), Some(copy::CURRENT_BRANCH_CHECKOUT));
        assert_eq!(items[2].disabled_reason.as_deref(), Some(copy::CURRENT_BRANCH_DELETE));
        assert!(items[1].disabled_reason.is_none(), "rename stays available");
        assert_eq!(items.len(), 7, "copy and filter entries follow the write entries");
        assert!(matches!(
            items[5].command,
            MenuCommand::Copy(CopyKind::BranchName(_))
        ));
        assert!(matches!(items[6].command, MenuCommand::BranchFilter { select: true, .. }));
    }

    #[test]
    fn duplicate_tip_detached_head_does_not_disable_branch_actions() {
        let items = build(&graph(false), &target(Some(b"refs/heads/main".to_vec())), &all(), false, false);
        assert!(items.iter().all(|item| item.disabled_reason.is_none()));
    }
}
