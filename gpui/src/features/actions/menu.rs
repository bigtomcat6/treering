//! The approved local context-menu projection for commit rows and ref badges.
//!
//! The menu is built only from the prepared `Service` graph, never from the
//! read-only paint snapshot: HEAD attachment comes from the authoritative
//! `HeadState`, and a target that is no longer in that graph produces no menu.
//! Remote sync, stash, workspace, review, repository-settings and integration
//! entries are deliberately absent.

use treering_core::types::{GraphResult, HeadKind, RefType};

use crate::app_state::ContextTarget;

use super::copy;
use super::engine::{LocalAction, LocalTarget};

#[derive(Clone, Debug)]
pub(super) struct MenuItem {
    pub label: &'static str,
    pub action: LocalAction,
    pub disabled_reason: Option<String>,
}

pub(super) fn build(graph: &GraphResult, target: &ContextTarget) -> Vec<MenuItem> {
    match &target.raw_ref {
        Some(raw) => ref_menu(graph, target, raw),
        None => commit_menu(graph, target),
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
        MenuItem {
            label: copy::MENU_CHECKOUT_COMMIT,
            action: LocalAction::CheckoutCommit { oid: oid.clone() },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_CREATE_BRANCH,
            action: LocalAction::CreateBranch {
                target_oid: oid.clone(),
                name: String::new(),
                checkout: false,
                force: false,
            },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_ADD_TAG,
            action: LocalAction::AddTag {
                target_oid: oid.clone(),
                name: String::new(),
                tag_type: treering_core::types::TagType::Annotated,
                message: String::new(),
                force: false,
            },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_MERGE,
            action: LocalAction::Merge {
                target: LocalTarget::Commit(oid.clone()),
                no_fast_forward: false,
                squash: false,
                no_commit: false,
            },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_REBASE,
            action: LocalAction::Rebase {
                target: LocalTarget::Commit(oid.clone()),
                ignore_date: false,
            },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_CHERRY_PICK,
            action: LocalAction::CherryPick {
                oid: oid.clone(),
                parent_index,
                record_origin: false,
                no_commit: false,
            },
            disabled_reason: None,
        },
        MenuItem {
            label: copy::MENU_REVERT,
            action: LocalAction::Revert { oid, parent_index },
            disabled_reason: None,
        },
    ];
    if graph.head.kind != HeadKind::Unborn {
        items.push(MenuItem {
            label: copy::MENU_RESET,
            action: LocalAction::ResetBranch {
                oid: commit.hash.clone(),
                mode: treering_core::types::ResetMode::Mixed,
            },
            disabled_reason: None,
        });
    }
    items
}

/// The one authoritative current-branch test: an attached `HeadState` naming
/// this exact local ref. Counting branches at a tip is never evidence.
pub(super) fn is_current_branch_raw(graph: &GraphResult, raw: &[u8]) -> bool {
    let Some(name) = raw.strip_prefix(b"refs/heads/") else {
        return false;
    };
    graph.head.kind == HeadKind::Attached
        && graph.head.branch_name.as_deref()
            == Some(treering_core::git::display_bytes(name).0.as_str())
}

fn ref_menu(graph: &GraphResult, target: &ContextTarget, raw: &[u8]) -> Vec<MenuItem> {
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
            vec![
                MenuItem {
                    label: copy::MENU_CHECKOUT,
                    action: LocalAction::CheckoutBranch {
                        raw_ref: raw.to_vec(),
                    },
                    disabled_reason: disabled(copy::CURRENT_BRANCH_CHECKOUT),
                },
                MenuItem {
                    label: copy::MENU_RENAME,
                    action: LocalAction::RenameBranch {
                        raw_ref: raw.to_vec(),
                        new_name: reference.name.clone(),
                    },
                    disabled_reason: None,
                },
                MenuItem {
                    label: copy::MENU_DELETE,
                    action: LocalAction::DeleteBranch {
                        raw_ref: raw.to_vec(),
                        force: false,
                    },
                    disabled_reason: disabled(copy::CURRENT_BRANCH_DELETE),
                },
                MenuItem {
                    label: copy::MENU_MERGE,
                    action: LocalAction::Merge {
                        target: LocalTarget::Ref(raw.to_vec()),
                        no_fast_forward: false,
                        squash: false,
                        no_commit: false,
                    },
                    disabled_reason: disabled(copy::CURRENT_BRANCH_MERGE),
                },
                MenuItem {
                    label: copy::MENU_REBASE,
                    action: LocalAction::Rebase {
                        target: LocalTarget::Ref(raw.to_vec()),
                        ignore_date: false,
                    },
                    disabled_reason: disabled(copy::CURRENT_BRANCH_REBASE),
                },
            ]
        }
        RefType::Remote => {
            if reference.symbolic_target.is_some() {
                return Vec::new();
            }
            let suggested = remote_branch_name(graph, reference);
            if suggested.is_empty() {
                return Vec::new();
            }
            vec![
                MenuItem {
                    label: copy::MENU_CHECKOUT_REMOTE,
                    action: LocalAction::CheckoutRemoteBranch {
                        raw_ref: raw.to_vec(),
                        branch_name: suggested,
                    },
                    disabled_reason: None,
                },
                MenuItem {
                    label: copy::MENU_MERGE,
                    action: LocalAction::Merge {
                        target: LocalTarget::Ref(raw.to_vec()),
                        no_fast_forward: false,
                        squash: false,
                        no_commit: false,
                    },
                    disabled_reason: None,
                },
            ]
        }
        RefType::Tag => vec![MenuItem {
            label: copy::MENU_DELETE_TAG,
            action: LocalAction::DeleteTag {
                raw_ref: raw.to_vec(),
            },
            disabled_reason: None,
        }],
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

    #[test]
    fn commit_menu_has_only_first_batch_actions() {
        let items = build(&graph(true), &target(None));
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
            ]
        );
        assert!(items.iter().all(|item| item.disabled_reason.is_none()));
    }

    #[test]
    fn current_branch_entries_use_authoritative_head_state() {
        let graph = graph(true);
        let items = build(&graph, &target(Some(b"refs/heads/main".to_vec())));
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[0].disabled_reason.as_deref(),
            Some(copy::CURRENT_BRANCH_CHECKOUT)
        );
        assert_eq!(
            items[2].disabled_reason.as_deref(),
            Some(copy::CURRENT_BRANCH_DELETE)
        );
        assert_eq!(
            items[3].disabled_reason.as_deref(),
            Some(copy::CURRENT_BRANCH_MERGE)
        );
        assert_eq!(
            items[4].disabled_reason.as_deref(),
            Some(copy::CURRENT_BRANCH_REBASE)
        );
        assert!(items[1].disabled_reason.is_none(), "rename stays available");
    }

    #[test]
    fn duplicate_tip_detached_head_does_not_disable_branch_actions() {
        let items = build(&graph(false), &target(Some(b"refs/heads/main".to_vec())));
        assert!(items.iter().all(|item| item.disabled_reason.is_none()));
    }
}
