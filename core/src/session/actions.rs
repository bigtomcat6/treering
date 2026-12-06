//! Action slot and input resolution.
//!
//! One write action at a time. `begin_action` resolves the request against the
//! published query snapshot (ref catalog plus displayed commits) and installs a
//! slot; `finish_action` releases only the slot it was handed, independent of
//! the session epoch.
use std::{collections::{HashMap,HashSet}, ffi::OsString, os::unix::ffi::{OsStrExt, OsStringExt}};

use crate::{exec::CancelToken, git::{Repo}, types::*};

use super::{error, id, next, Query, Session};

pub struct ActionLease {
    pub(crate) request_id: String,
    pub(crate) cancel: CancelToken,
    pub(crate) slot: u64,
}
impl std::fmt::Debug for ActionLease {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_struct("ActionLease").field("request_id", &self.request_id).field("slot", &self.slot).finish()
    }
}
pub(crate) struct ActionSlot { pub(crate) request_id: String, pub(crate) cancel: CancelToken, pub(crate) slot: u64 }
pub(crate) struct TagDetailsLease { pub(crate) epoch: u64, history_generation: u64, graph_generation: u64, query_id: String }

#[derive(Clone, Debug)]
/// A reference bound to the query snapshot. `oid` is the peeled commit the
/// action reasons about; `object_oid` is the exact object the reference stored
/// (the annotated tag object for tags, the commit otherwise). Tag writes must
/// use the unpeeled object so a same-commit re-annotation cannot be mistaken
/// for the tag the user selected.
pub struct ResolvedRef { pub raw: Vec<u8>, pub short: OsString, pub kind: RefType, pub oid: String, pub object_oid: String }

#[derive(Clone, Debug)]
pub struct ReplacementDestination { pub(crate) object_oid: String, pub(crate) symbolic_target: Option<Vec<u8>> }

#[derive(Clone, Debug)]
pub struct ResolvedPull { pub remote_ref: ResolvedRef, pub no_fast_forward: bool, pub squash: bool }

#[derive(Clone, Debug)]
pub struct ResolvedStash { pub index: usize, pub oid: String, pub selector: String }

#[derive(Clone, Debug)]
pub enum ResolvedTarget { Ref(ResolvedRef), Commit(String) }

/// SP1 actions resolve against a history query; SP2 adds graph queries without
/// changing the history snapshot shape.
enum ActionQuery<'a> { History(&'a Query), Graph(&'a super::graph::GraphQuery) }
impl ActionQuery<'_> {
    fn ref_ids(&self) -> &HashMap<Vec<u8>, String> {
        match self { Self::History(q) => &q.ref_ids, Self::Graph(q) => &q.ref_ids }
    }
    fn snapshot(&self) -> &crate::git::RefSnapshot {
        match self { Self::History(q) => &q.snapshot, Self::Graph(q) => &q.refs.snapshot }
    }
    fn displayed(&self) -> &HashSet<String> {
        match self { Self::History(q) => &q.displayed, Self::Graph(q) => &q.displayed }
    }
}

#[derive(Clone, Debug)]
pub enum ResolvedAction {
    CheckoutBranch { r#ref: ResolvedRef, pull_afterwards: Option<ResolvedPull> },
    CheckoutRemoteBranch { r#ref: ResolvedRef, branch_name: String },
    CreateBranch { name: String, target_oid: String, checkout: bool, force: bool, destination: Option<ReplacementDestination> },
    RenameBranch { r#ref: ResolvedRef, new_name: String },
    DeleteBranch { r#ref: ResolvedRef, force: bool, delete_on_remotes: Vec<String> },
    Merge { target: ResolvedTarget, no_fast_forward: bool, squash: bool, no_commit: bool },
    Rebase { target: ResolvedTarget, ignore_date: bool },
    CheckoutCommit { oid: String },
    CherryPick { oid: String, parent_index: Option<u8>, record_origin: bool, no_commit: bool },
    Revert { oid: String, parent_index: Option<u8> },
    DropCommit { oid: String, head: HeadState },
    ResetBranch { oid: String, mode: ResetMode, head: HeadState },
    AddTag { name: String, target_oid: String, tag_type: TagType, message: String, force: bool, push_to_remote: Option<String>, skip_remote_check: bool, destination: Option<ReplacementDestination> },
    DeleteTag { r#ref: ResolvedRef, delete_on_remote: Option<String> },
    StashPush { message: String, include_untracked: bool },
    StashApply { stash: ResolvedStash, reinstate_index: bool },
    StashPop { stash: ResolvedStash, reinstate_index: bool },
    StashDrop { stash: ResolvedStash },
    StashBranch { stash: ResolvedStash, branch_name: String },
    ResetUncommitted { mode: UncommittedResetMode, head: HeadState },
    CleanUntracked { directories: bool },
    ResetFileToRevision { commit_oid: String, path: Vec<u8> },
    Fetch { remote: Option<String>, prune: bool, prune_tags: bool },
    FetchIntoLocalBranch { remote_ref: ResolvedRef, local_branch_name: String, force: bool },
    Pull { remote_ref: ResolvedRef, no_fast_forward: bool, squash: bool },
    PushBranch { r#ref: ResolvedRef, remotes: Vec<String>, set_upstream: bool, mode: PushMode },
    PushTag { r#ref: ResolvedRef, remotes: Vec<String>, skip_remote_check: bool },
    DeleteRemoteBranch { remote_ref: ResolvedRef },
    AddRemote { name: String, url: String, push_url: Option<String>, fetch: bool },
    EditRemote { name: String, new_name: String, expected_revision: String, url: UrlIntent, push_url: UrlIntent },
    DeleteRemote { name: String, expected_revision: String },
    PruneRemote { name: String, expected_revision: String },
    SetUserDetails { location: ConfigLocation, name: String, email: String, delete_local_override: bool },
    UnsetUserDetails { location: ConfigLocation, name: bool, email: bool },
    CreatePullRequest { branch: ResolvedRef, push: bool },
}

impl ResolvedAction {
    /// True when the action contains any step that may run Git over the
    /// network and therefore needs the askpass environment and a 600 s budget.
    pub fn has_network(&self) -> bool {
        match self {
            Self::Fetch { .. } | Self::FetchIntoLocalBranch { .. } | Self::Pull { .. }
            | Self::PushBranch { .. } | Self::PushTag { .. } | Self::DeleteRemoteBranch { .. } => true,
            Self::DeleteBranch { delete_on_remotes, .. } => !delete_on_remotes.is_empty(),
            Self::AddTag { push_to_remote, .. } => push_to_remote.is_some(),
            Self::DeleteTag { delete_on_remote, .. } => delete_on_remote.is_some(),
            Self::AddRemote { fetch, .. } => *fetch,
            Self::PruneRemote { .. } => true,
            Self::CheckoutBranch { pull_afterwards, .. } => pull_afterwards.is_some(),
            Self::CreatePullRequest { push, .. } => *push,
            _ => false,
        }
    }
}

fn resolve_native(q: &ActionQuery, ref_id: &str) -> Result<ResolvedRef, AppError> {
    let raw = q.ref_ids().iter().find(|(_, v)| *v == ref_id).map(|(k, _)| k.clone())
        .ok_or_else(|| error(ErrorCode::InvalidRef, "Reference identifier is not in this catalog"))?;
    let native = q.snapshot().refs.iter().find(|r| r.raw_name == raw)
        .ok_or_else(|| error(ErrorCode::InvalidRef, "Unknown reference"))?;
    if native.kind == RefType::Remote && native.symbolic_target.is_some() {
        return Err(error(ErrorCode::InvalidRef, "Symbolic remote HEAD is not an action target"));
    }
    let prefix = match native.kind { RefType::Head => 11, RefType::Tag => 10, RefType::Remote => 13 };
    let short = OsString::from_vec(native.raw_name[prefix..].to_vec());
    if short.as_bytes().first() == Some(&b'-') {
        return Err(error(ErrorCode::InvalidName, "Reference name must not start with '-'"));
    }
    let oid = native.commit_oid.clone().ok_or_else(|| error(ErrorCode::InvalidRef, "Reference does not point to a commit"))?;
    Ok(ResolvedRef { raw: native.raw_name.clone(), short, kind: native.kind, oid, object_oid: native.object_oid.clone() })
}

fn checked(q: &ActionQuery, ref_id: &str, allowed: &[RefType]) -> Result<ResolvedRef, AppError> {
    let r = resolve_native(q, ref_id)?;
    if !allowed.contains(&r.kind) { return Err(error(ErrorCode::InvalidRef, "Reference kind does not match the action")); }
    Ok(r)
}

/// Binds the same-name destination of a force replacement. `None` means the
/// snapshot saw no such ref, which the action still verifies against the live
/// refs so a destination that appeared afterwards is never overwritten.
fn replacement_destination(q: &ActionQuery, raw: &[u8]) -> Option<ReplacementDestination> {
    q.snapshot().refs.iter().find(|r| r.raw_name.as_slice() == raw).map(|r| ReplacementDestination {
        object_oid: r.object_oid.clone(), symbolic_target: r.symbolic_target.clone(),
    })
}

fn displayed(q: &ActionQuery, repo: &Repo, oid: &str) -> Result<String, AppError> {
    validate_oid(oid, repo.format).map_err(|code| error(code, "Action requires a full commit OID"))?;
    if !q.displayed().contains(oid) { return Err(error(ErrorCode::InvalidOid, "Commit is not displayed in this query")); }
    Ok(oid.to_owned())
}

/// Stash IDs are graph-query bindings only: the history snapshot never stored
/// selectors or stash entries.
fn resolve_stash(q: &ActionQuery, stash_id: &str) -> Result<ResolvedStash, AppError> {
    let ActionQuery::Graph(graph) = q else {
        return Err(error(ErrorCode::InvalidRequest, "stashId 只在图查询中有效"));
    };
    id(stash_id, 128)?;
    let entry = graph.stashes.get(stash_id)
        .ok_or_else(|| error(ErrorCode::InvalidRequest, "Stash identifier is not in this query"))?;
    Ok(ResolvedStash { index: entry.index, oid: entry.oid.clone(), selector: format!("refs/stash@{{{}}}", entry.index) })
}

/// Resolves a details file to the real commit and right-hand path Git must
/// check out. Worktree comparisons and deletions have no right-hand revision.
/// The returned repository, target commit and raw path are the complete
/// binding; callers must re-resolve through this same function before writing.
pub(crate) fn preview_file_reset(session: &Session, repo_id: &str, query_id: &str, details_id: &str, file_id: &str) -> Result<(Repo, String, Vec<u8>), AppError> {
    let (repo, target, bound, _) = session.bound_file(repo_id, query_id, details_id, file_id)?;
    match target {
        ResolvedChangeTarget::Commit { .. } | ResolvedChangeTarget::Stash { .. } => {}
        ResolvedChangeTarget::Uncommitted { .. } => return Err(error(ErrorCode::InvalidRequest, "未提交改动不能重置文件")),
        // A comparison range has no single revision to reset a file to.
        ResolvedChangeTarget::Compare { .. } => return Err(error(ErrorCode::InvalidRequest, "比较不能重置文件")),
    }
    if bound.status == ChangeFileStatus::D { return Err(error(ErrorCode::InvalidRequest, "删除的文件不能重置到该版本")); }
    let super::graph::BoundChange::Tree { comparison, change } = bound.change else {
        return Err(error(ErrorCode::InvalidRequest, "未提交改动不能重置文件"));
    };
    let ComparisonTo::Commit { oid } = comparison.to;
    let to = change.to.ok_or_else(|| error(ErrorCode::InvalidRequest, "删除的文件不能重置到该版本"))?;
    Ok((repo, oid, to.path))
}

fn reset_file(session: &Session, req: &RunActionRequest, details_id: &str, file_id: &str) -> Result<ResolvedAction, AppError> {
    let (_, commit_oid, path) = preview_file_reset(session, &req.repo_id, &req.query_id, details_id, file_id)?;
    Ok(ResolvedAction::ResetFileToRevision { commit_oid, path })
}

impl Session {
    fn action_query(&self, repo_id: &str, query_id: &str) -> Result<ActionQuery<'_>, AppError> {
        if query_id.starts_with("graph_") {
            id(query_id, 128)?;
            self.graph.query.as_ref().filter(|q| q.result.query_id == query_id).map(ActionQuery::Graph)
                .ok_or_else(|| error(ErrorCode::StaleSession, "Query identifier is no longer active"))
        } else {
            Ok(ActionQuery::History(self.query_binding(repo_id, query_id)?))
        }
    }

    pub fn begin_action(&mut self, req: &RunActionRequest) -> Result<(ActionLease, Repo, ResolvedAction), AppError> {
        self.live()?;
        id(&req.request_id, 64)?;
        let repo = self.repo_binding(&req.repo_id)?;
        self.action_query(&req.repo_id, &req.query_id)?;
        if self.action.is_some() { return Err(error(ErrorCode::Busy, "已有写操作正在进行")); }
        let resolved = self.resolve_action(req)?;
        let slot = next(self.action_seq)?;
        let cancel = CancelToken::new();
        self.action_seq = slot;
        self.action = Some(ActionSlot { request_id: req.request_id.clone(), cancel: cancel.clone(), slot });
        Ok((ActionLease { request_id: req.request_id.clone(), cancel, slot }, repo, resolved))
    }

    /// Archives share the one write-action slot with `begin_action`: the
    /// picker phase never holds it, and taking it here makes a concurrent
    /// write action report `Busy` exactly like every other write path.
    pub fn begin_archive(&mut self, request_id: &str) -> Result<ActionLease, AppError> {
        self.live()?;
        id(request_id, 64)?;
        if self.action.is_some() { return Err(error(ErrorCode::Busy, "已有写操作正在进行")); }
        let slot = next(self.action_seq)?;
        let cancel = CancelToken::new();
        self.action_seq = slot;
        self.action = Some(ActionSlot { request_id: request_id.into(), cancel: cancel.clone(), slot });
        Ok(ActionLease { request_id: request_id.into(), cancel, slot })
    }

    pub fn finish_action(&mut self, lease: &ActionLease) {
        if self.action.as_ref().is_some_and(|s| s.slot == lease.slot) { self.action = None; }
    }

    pub fn cancel_action(&mut self, action_request_id: &str) -> bool {
        match &self.action {
            Some(slot) if slot.request_id == action_request_id => { slot.cancel.cancel(); true }
            _ => false,
        }
    }

    pub(crate) fn action_running(&self) -> bool { self.action.is_some() }

    pub(crate) fn resolve_ref(&self, repo_id: &str, query_id: &str, ref_id: &str) -> Result<ResolvedRef, AppError> {
        self.repo_binding(repo_id)?;
        id(ref_id, 128)?;
        resolve_native(&ActionQuery::History(self.query_binding(repo_id, query_id)?), ref_id)
    }

    /// Archives accept both history and graph catalogs without widening tag
    /// details, whose lease only tracks the history generation.
    pub(crate) fn resolve_archive_ref(&self, repo_id: &str, query_id: &str, ref_id: &str) -> Result<ResolvedRef, AppError> {
        self.repo_binding(repo_id)?;
        id(ref_id, 128)?;
        resolve_native(&self.action_query(repo_id, query_id)?, ref_id)
    }

    /// Resolves an action target against either query kind with the same rules
    /// as the SP1 rebase action: local/remote branches by reference, or a
    /// commit already authorized by the displayed set.
    pub(crate) fn resolve_target(&self, repo_id: &str, query_id: &str, target: &ActionTarget) -> Result<(Repo, ResolvedTarget), AppError> {
        let repo = self.repo_binding(repo_id)?;
        let query = self.action_query(repo_id, query_id)?;
        let resolved = target_ref(&query, &repo, target)?;
        Ok((repo, resolved))
    }

    /// Captures the read generations a tag-details call must still match when
    /// it finishes, so a refresh that publishes meanwhile cannot leak stale
    /// details. A graph query tag is bound by that query's generation too.
    pub(crate) fn begin_tag_details(&self, req: &TagDetailsRequest) -> Result<(TagDetailsLease, crate::git::Repo, ResolvedRef), AppError> {
        self.live()?;
        id(&req.request_id, 64)?;
        let repo = self.repo_binding(&req.repo_id)?;
        let (tag, graph_generation) = if req.query_id.starts_with("graph_") {
            let q = self.graph.query.as_ref().filter(|q| q.result.query_id == req.query_id)
                .ok_or_else(|| error(ErrorCode::StaleSession, "Query identifier is no longer active"))?;
            (resolve_native(&ActionQuery::Graph(q), &req.ref_id)?, self.graph.generation)
        } else {
            (self.resolve_ref(&req.repo_id, &req.query_id, &req.ref_id)?, 0)
        };
        // Refresh keeps the old query binding until publication but advances the
        // history generation immediately. Accepting that old binding would let a
        // tag read capture the new generation and finish after the refresh
        // publishes, leaking details for the replaced snapshot.
        if self.history_pending.is_some() { return Err(error(ErrorCode::Busy, "History is loading")); }
        if tag.kind != RefType::Tag { return Err(error(ErrorCode::InvalidRef, "引用不是标签")); }
        Ok((TagDetailsLease { epoch: self.epoch, history_generation: self.history_generation, graph_generation, query_id: req.query_id.clone() }, repo, tag))
    }

    pub(crate) fn check_tag_details(&self, lease: &TagDetailsLease) -> Result<(), AppError> {
        self.live()?;
        if self.epoch != lease.epoch || self.history_generation != lease.history_generation {
            return Err(error(ErrorCode::StaleRequest, "标签详情属于旧仓库状态"));
        }
        if lease.graph_generation != 0 {
            if !self.graph.query.as_ref().is_some_and(|q| q.result.query_id == lease.query_id
                && self.graph.generation == lease.graph_generation) {
                return Err(error(ErrorCode::StaleRequest, "标签详情属于旧图快照"));
            }
        }
        Ok(())
    }

    fn resolve_action(&self, req: &RunActionRequest) -> Result<ResolvedAction, AppError> {
        let repo = self.repo_binding(&req.repo_id)?;
        let q = self.action_query(&req.repo_id, &req.query_id)?;
        let q = &q;
        Ok(match &req.action {
            Action::CheckoutBranch { ref_id, pull_afterwards } => {
                let pull_afterwards = match pull_afterwards {
                    Some(pull) => Some(ResolvedPull {
                        remote_ref: checked(q, &pull.remote_ref_id, &[RefType::Remote])?,
                        no_fast_forward: pull.no_fast_forward, squash: pull.squash,
                    }),
                    None => None,
                };
                ResolvedAction::CheckoutBranch { r#ref: checked(q, ref_id, &[RefType::Head])?, pull_afterwards }
            }
            Action::CheckoutRemoteBranch { ref_id, branch_name } => {
                ResolvedAction::CheckoutRemoteBranch { r#ref: checked(q, ref_id, &[RefType::Remote])?, branch_name: branch_name.clone() }
            }
            Action::CreateBranch { name, target_oid, checkout, force } => {
                let destination = if *force {
                    replacement_destination(q, format!("refs/heads/{name}").as_bytes())
                } else {
                    None
                };
                ResolvedAction::CreateBranch {
                    name: name.clone(), target_oid: displayed(q, &repo, target_oid)?, checkout: *checkout, force: *force, destination,
                }
            }
            Action::RenameBranch { ref_id, new_name } => {
                ResolvedAction::RenameBranch { r#ref: checked(q, ref_id, &[RefType::Head])?, new_name: new_name.clone() }
            }
            Action::DeleteBranch { ref_id, force, delete_on_remotes } => ResolvedAction::DeleteBranch {
                r#ref: checked(q, ref_id, &[RefType::Head])?, force: *force, delete_on_remotes: delete_on_remotes.clone(),
            },
            Action::Merge { target, no_fast_forward, squash, no_commit } => ResolvedAction::Merge {
                target: target_ref(q, &repo, target)?, no_fast_forward: *no_fast_forward, squash: *squash, no_commit: *no_commit,
            },
            Action::Rebase { target, ignore_date } => ResolvedAction::Rebase { target: target_ref(q, &repo, target)?, ignore_date: *ignore_date },
            Action::CheckoutCommit { oid } => ResolvedAction::CheckoutCommit { oid: displayed(q, &repo, oid)? },
            Action::CherryPick { oid, parent_index, record_origin, no_commit } => ResolvedAction::CherryPick {
                oid: displayed(q, &repo, oid)?, parent_index: *parent_index, record_origin: *record_origin, no_commit: *no_commit,
            },
            Action::Revert { oid, parent_index } => ResolvedAction::Revert { oid: displayed(q, &repo, oid)?, parent_index: *parent_index },
            Action::DropCommit { oid } => ResolvedAction::DropCommit { oid: displayed(q, &repo, oid)?, head: q.snapshot().head.clone() },
            Action::ResetBranch { oid, mode } => ResolvedAction::ResetBranch {
                oid: displayed(q, &repo, oid)?, mode: *mode, head: q.snapshot().head.clone(),
            },
            Action::AddTag { name, target_oid, tag_type, message, force, push_to_remote, skip_remote_check } => {
                let destination = if *force {
                    replacement_destination(q, format!("refs/tags/{name}").as_bytes())
                } else {
                    None
                };
                ResolvedAction::AddTag {
                    name: name.clone(), target_oid: displayed(q, &repo, target_oid)?, tag_type: *tag_type, message: message.clone(),
                    force: *force, push_to_remote: push_to_remote.clone(), skip_remote_check: *skip_remote_check, destination,
                }
            }
            Action::DeleteTag { ref_id, delete_on_remote } => ResolvedAction::DeleteTag {
                r#ref: checked(q, ref_id, &[RefType::Tag])?, delete_on_remote: delete_on_remote.clone(),
            },
            Action::StashPush { message, include_untracked } => {
                if message.len() > 65_536 { return Err(error(ErrorCode::InvalidRequest, "stash 消息超过 64 KiB")); }
                if message.contains('\0') { return Err(error(ErrorCode::InvalidRequest, "stash 消息不能包含 NUL")); }
                ResolvedAction::StashPush { message: message.clone(), include_untracked: *include_untracked }
            }
            Action::StashApply { stash_id, reinstate_index } => {
                ResolvedAction::StashApply { stash: resolve_stash(&q, stash_id)?, reinstate_index: *reinstate_index }
            }
            Action::StashPop { stash_id, reinstate_index } => {
                ResolvedAction::StashPop { stash: resolve_stash(&q, stash_id)?, reinstate_index: *reinstate_index }
            }
            Action::StashDrop { stash_id } => ResolvedAction::StashDrop { stash: resolve_stash(&q, stash_id)? },
            Action::StashBranch { stash_id, branch_name } => {
                ResolvedAction::StashBranch { stash: resolve_stash(&q, stash_id)?, branch_name: branch_name.clone() }
            }
            Action::ResetUncommitted { mode } => ResolvedAction::ResetUncommitted { mode: *mode, head: q.snapshot().head.clone() },
            Action::CleanUntracked { directories } => ResolvedAction::CleanUntracked { directories: *directories },
            Action::ResetFileToRevision { details_id, file_id } => {
                if !matches!(q, ActionQuery::Graph(_)) { return Err(error(ErrorCode::InvalidRequest, "detailsId/fileId 只在图查询中有效")); }
                reset_file(self, req, details_id, file_id)?
            }
            Action::Fetch { remote, prune, prune_tags } => {
                if *prune_tags && !*prune { return Err(error(ErrorCode::InvalidRequest, "pruneTags 需要同时启用 prune")); }
                ResolvedAction::Fetch { remote: remote.clone(), prune: *prune, prune_tags: *prune_tags }
            }
            Action::FetchIntoLocalBranch { remote_ref_id, local_branch_name, force } => ResolvedAction::FetchIntoLocalBranch {
                remote_ref: checked(q, remote_ref_id, &[RefType::Remote])?, local_branch_name: local_branch_name.clone(), force: *force,
            },
            Action::Pull { remote_ref_id, no_fast_forward, squash } => ResolvedAction::Pull {
                remote_ref: checked(q, remote_ref_id, &[RefType::Remote])?, no_fast_forward: *no_fast_forward, squash: *squash,
            },
            Action::PushBranch { ref_id, remotes, set_upstream, mode } => ResolvedAction::PushBranch {
                r#ref: checked(q, ref_id, &[RefType::Head])?, remotes: remotes.clone(), set_upstream: *set_upstream, mode: *mode,
            },
            Action::PushTag { ref_id, remotes, skip_remote_check } => ResolvedAction::PushTag {
                r#ref: checked(q, ref_id, &[RefType::Tag])?, remotes: remotes.clone(), skip_remote_check: *skip_remote_check,
            },
            Action::DeleteRemoteBranch { remote_ref_id } => ResolvedAction::DeleteRemoteBranch {
                remote_ref: checked(q, remote_ref_id, &[RefType::Remote])?,
            },
            Action::AddRemote { name, url, push_url, fetch } => ResolvedAction::AddRemote {
                name: name.clone(), url: url.clone(), push_url: push_url.clone(), fetch: *fetch,
            },
            Action::EditRemote { name, new_name, expected_revision, url, push_url } => ResolvedAction::EditRemote {
                name: name.clone(), new_name: new_name.clone(), expected_revision: expected_revision.clone(),
                url: url.clone(), push_url: push_url.clone(),
            },
            Action::DeleteRemote { name, expected_revision } => ResolvedAction::DeleteRemote {
                name: name.clone(), expected_revision: expected_revision.clone(),
            },
            Action::PruneRemote { name, expected_revision } => ResolvedAction::PruneRemote {
                name: name.clone(), expected_revision: expected_revision.clone(),
            },
            Action::SetUserDetails { location, name, email, delete_local_override } => {
                user_identity("name", name)?;
                user_identity("email", email)?;
                if *delete_local_override && *location == ConfigLocation::Local {
                    return Err(error(ErrorCode::InvalidRequest, "deleteLocalOverride 仅在 global 时可用"));
                }
                ResolvedAction::SetUserDetails {
                    location: *location, name: name.clone(), email: email.clone(), delete_local_override: *delete_local_override,
                }
            }
            Action::UnsetUserDetails { location, name, email } => {
                if !*name && !*email { return Err(error(ErrorCode::InvalidRequest, "至少要删除 name 或 email 中的一项")); }
                ResolvedAction::UnsetUserDetails { location: *location, name: *name, email: *email }
            }
            // SP6 createPullRequest: only local or remote branches are valid
            // targets. The remote/source-remote relationship is a runtime
            // precondition checked against the live remote list at execution.
            Action::CreatePullRequest { ref_id, push } => {
                ResolvedAction::CreatePullRequest { branch: checked(q, ref_id, &[RefType::Head, RefType::Remote])?, push: *push }
            }
        })
    }
}

/// The request contract already enforces this on the wire; resolving the
/// in-process action repeats it so every entry point shares the same rule.
fn user_identity(field: &str, value: &str) -> Result<(), AppError> {
    if !(1..=255).contains(&value.len()) {
        return Err(error(ErrorCode::InvalidRequest, &format!("{field} 长度必须为 1–255 字节")));
    }
    if value.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(error(ErrorCode::InvalidRequest, &format!("{field} 不能包含控制字符")));
    }
    Ok(())
}

fn target_ref(q: &ActionQuery, repo: &Repo, target: &ActionTarget) -> Result<ResolvedTarget, AppError> {
    Ok(match target {
        ActionTarget::Ref { ref_id } => ResolvedTarget::Ref(checked(q, ref_id, &[RefType::Head, RefType::Remote])?),
        ActionTarget::Commit { oid } => ResolvedTarget::Commit(displayed(q, repo, oid)?),
    })
}
