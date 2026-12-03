//! `run_action` / `cancel_action` over the session action slot.
use std::{ffi::OsString, os::unix::ffi::OsStringExt, time::{Duration,Instant}};

use crate::{
    actions::{ActionCtx, ActionExtras, PrContext, WriteSettings},
    askpass::{AskpassBroker, AskpassGrant},
    exec::CancelToken,
    git::{Budget, NativeRef, Repo, WorktreeEntryState, WorktreeGuard, WorkspaceEntry, WorkspaceKind, read_index_bytes, read_index_record, read_status_bytes, read_worktree_file_state, read_workspace_affected, read_tag_details_with_sig, tag_signature, verify_env},
    session::{ActionLease, ResolvedAction, Session},
    types::*,
    watcher::WatchGate,
};

use super::{error, Service};

/// Releases the session slot and then ends the action quiet period on every
/// return path, including a panic in the action itself. Both steps happen under
/// the session lock so a later action cannot be muted-then-overwritten by this
/// older one.
pub(crate) struct SlotGuard<'a> {
    session: &'a std::sync::Mutex<Session>,
    watch: &'a std::sync::Mutex<WatchGate>,
    lease: Option<ActionLease>,
    // The askpass authorisation lives exactly as long as the action slot; its
    // Drop cancels any prompt still waiting for this request.
    grant: Option<AskpassGrant>,
}
impl<'a> SlotGuard<'a> {
    pub(crate) fn new(session: &'a std::sync::Mutex<Session>, watch: &'a std::sync::Mutex<WatchGate>, lease: ActionLease) -> Self {
        Self { session, watch, lease: Some(lease), grant: None }
    }
    pub(crate) fn finish(mut self) {
        // Revoke the grant while the slot is still held, so another action can
        // never observe a stale authorisation as Busy after this one ended.
        self.grant = None;
        if let Some(lease) = self.lease.take() { release(self.session, self.watch, &lease); }
    }
}
impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.grant = None;
        if let Some(lease) = self.lease.as_ref() { release(self.session, self.watch, lease); }
    }
}
fn release(session: &std::sync::Mutex<Session>, watch: &std::sync::Mutex<WatchGate>, lease: &ActionLease) {
    match session.lock() {
        Ok(mut s) => {
            s.finish_action(lease);
            watch.lock().unwrap_or_else(|p|p.into_inner()).unmute_after(Instant::now(), Duration::from_millis(1500));
        }
        Err(p) => {
            p.into_inner().finish_action(lease);
            watch.lock().unwrap_or_else(|p|p.into_inner()).unmute_after(Instant::now(), Duration::from_millis(1500));
        }
    }
}

/// Admits one action and, when the caller supplied the job token, installs that
/// exact token in both the newly created slot and its lease while the session
/// lock is still held. A cancellation observed before admission refuses without
/// taking the slot; a concurrent cancellation after the check cannot be lost
/// because the caller's token is the one the executor later polls.
fn begin_action_with_cancel(
    session: &mut Session,
    req: &RunActionRequest,
    caller: Option<&CancelToken>,
) -> Result<(ActionLease, Repo, ResolvedAction), AppError> {
    if caller.is_some_and(CancelToken::is_cancelled) {
        return Err(error(ErrorCode::Cancelled, "动作已取消"));
    }
    let (mut lease, repo, action) = session.begin_action(req)?;
    if let Some(cancel) = caller {
        let slot = session
            .action
            .as_mut()
            .expect("begin_action installs the action slot");
        slot.cancel = cancel.clone();
        lease.cancel = cancel.clone();
    }
    Ok((lease, repo, action))
}

struct ConfirmedPreview {
    source: Option<NativeRef>,
    head: Option<(String, Vec<u8>)>,
}

#[derive(Clone, Debug)]
struct FileResetIdentity {
    details_id: String,
    file_id: String,
    commit_oid: String,
    path: Vec<u8>,
    index_record: Vec<u8>,
    worktree: WorktreeEntryState,
}

/// Identity of the workspace that a confirmed worktree write was based on.
/// Constructed only by [`Service::capture_workspace_identity`] before consent
/// and checked again immediately before Git runs. It is not atomic with an
/// external writer; any change or unverifiable read stops the action first.
#[derive(Clone, Debug)]
pub struct WorkspaceIdentity {
    repo_id: String,
    query_id: String,
    head: HeadState,
    index: Vec<u8>,
    status: Vec<u8>,
    affected: Vec<WorkspaceEntry>,
    file: Option<FileResetIdentity>,
}

/// The target and raw-path binding shown for a reset-file confirmation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetFilePreview {
    pub details_id: String,
    pub file_id: String,
    pub commit_oid: String,
    pub path: Vec<u8>,
}

fn changed_head() -> AppError {
    error(ErrorCode::RepositoryChanged, "HEAD 已在快照后移动或无法验证")
}

fn workspace_changed() -> AppError {
    error(ErrorCode::RepositoryChanged, "工作区或暂存区已在确认后变化，已停止操作")
}

/// Which part of the captured affected-state fingerprint the exact action may
/// rewrite. `Tracked` covers changed tracked paths; `UntrackedFiles` is what a
/// plain clean removes (top-level untracked files or files under tracked
/// directories); `UntrackedAll` also covers collapsed untracked directories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkspaceScope { None, Tracked, UntrackedFiles, UntrackedAll, All }

fn workspace_scope(action: &ResolvedAction) -> WorkspaceScope {
    match action {
        // Mixed resets rewrite only the index, which is already compared byte
        // for byte; hard resets rewrite every tracked changed path and remove
        // untracked entries that obstruct them.
        ResolvedAction::ResetUncommitted { mode: UncommittedResetMode::Hard, .. } => WorkspaceScope::All,
        ResolvedAction::ResetBranch { mode: ResetMode::Hard, .. } => WorkspaceScope::All,
        ResolvedAction::ResetUncommitted { mode: UncommittedResetMode::Mixed, .. } => WorkspaceScope::None,
        ResolvedAction::ResetBranch { mode: ResetMode::Soft | ResetMode::Mixed, .. } => WorkspaceScope::None,
        // `clean -f` removes files but not directories; `-d` removes the
        // collapsed directories and everything inside them.
        ResolvedAction::CleanUntracked { directories: false } => WorkspaceScope::UntrackedFiles,
        ResolvedAction::CleanUntracked { directories: true } => WorkspaceScope::UntrackedAll,
        // Stash push removes the changes it saves: tracked worktree content,
        // plus untracked files/directories when explicitly requested.
        ResolvedAction::StashPush { include_untracked: false, .. } => WorkspaceScope::Tracked,
        ResolvedAction::StashPush { include_untracked: true, .. } => WorkspaceScope::All,
        // Apply/pop/branch write the stash's paths back over the worktree and
        // its index entry; any pre-existing change on those paths must match.
        ResolvedAction::StashApply { .. } | ResolvedAction::StashPop { .. }
        | ResolvedAction::StashBranch { .. } => WorkspaceScope::All,
        // Reset-file is bound by the exact file identity, not this scope.
        ResolvedAction::ResetFileToRevision { .. } => WorkspaceScope::None,
        _ => WorkspaceScope::None,
    }
}

fn workspace_filter(entries: &[WorkspaceEntry], scope: WorkspaceScope) -> Vec<&WorkspaceEntry> {
    entries.iter().filter(|entry| match scope {
        WorkspaceScope::None => false,
        WorkspaceScope::Tracked => entry.kind == WorkspaceKind::Tracked,
        WorkspaceScope::UntrackedFiles => entry.kind == WorkspaceKind::UntrackedFile,
        WorkspaceScope::UntrackedAll => entry.kind != WorkspaceKind::Tracked,
        WorkspaceScope::All => true,
    }).collect()
}

fn confirmed_preview(s: &Session, req: &RunActionRequest) -> Result<ConfirmedPreview, AppError> {
    s.repo_binding(&req.repo_id)?;
    let q = s.graph.query.as_ref().filter(|q| q.result.query_id == req.query_id)
        .ok_or_else(|| error(ErrorCode::StaleRequest, "动作属于旧图快照"))?;
    let snapshot = &q.refs.snapshot;
    let (ref_id, needs_head) = match &req.action {
        Action::CheckoutBranch { ref_id, pull_afterwards: None }
        | Action::CheckoutRemoteBranch { ref_id, .. }
        | Action::RenameBranch { ref_id, .. } => (Some(ref_id), true),
        Action::DeleteBranch { ref_id, delete_on_remotes, .. } if delete_on_remotes.is_empty() => (Some(ref_id), true),
        Action::Merge { target, .. } | Action::Rebase { target, .. } => (
            match target { ActionTarget::Ref { ref_id } => Some(ref_id), ActionTarget::Commit { .. } => None }, true,
        ),
        Action::CheckoutCommit { .. } | Action::CherryPick { .. } | Action::Revert { .. }
        | Action::DropCommit { .. } | Action::ResetBranch { .. } | Action::ResetUncommitted { .. }
        | Action::StashPush { .. } => (None, true),
        // Stash entries carry their own retained index/selector/OID binding,
        // checked live by the stash executor. Drop/branch rewrites no HEAD.
        Action::StashApply { .. } | Action::StashPop { .. } | Action::StashDrop { .. }
        | Action::StashBranch { .. } | Action::CleanUntracked { .. } => (None, false),
        // File reset is bound by details/file identity in its resolver and the
        // retained query binding here; the executor restores only the worktree.
        Action::ResetFileToRevision { .. } => (None, false),
        Action::CreateBranch { checkout, force, .. } => (None, *checkout || *force),
        Action::AddTag { push_to_remote: None, .. } => (None, false),
        Action::DeleteTag { ref_id, delete_on_remote: None } => (Some(ref_id), false),
        _ => return Err(error(ErrorCode::InvalidRequest, "不是受支持的本地动作")),
    };
    let source = ref_id.map(|id| snapshot.refs.iter().find(|r|
        r.symbolic_target.is_none() && q.ref_ids.get(&r.raw_name) == Some(id)
    ).cloned().ok_or_else(|| error(ErrorCode::RepositoryChanged, "无法验证所选引用"))).transpose()?;
    let head = if needs_head {
        let head = &snapshot.head;
        let oid = head.oid.as_ref().ok_or_else(changed_head)?;
        let raw = match head.kind {
            HeadKind::Detached if head.branch_name.is_none() => Vec::new(),
            HeadKind::Attached => {
                let mut matches = snapshot.refs.iter().filter(|r| r.kind == RefType::Head
                    && Some(&r.name) == head.branch_name.as_ref());
                let branch = matches.next().ok_or_else(changed_head)?;
                if matches.next().is_some() || branch.symbolic_target.is_some() || &branch.object_oid != oid {
                    return Err(changed_head());
                }
                branch.raw_name.clone()
            }
            _ => return Err(changed_head()),
        };
        Some((oid.clone(), raw))
    } else { None };
    Ok(ConfirmedPreview { source, head })
}

impl ConfirmedPreview {
    fn verify(&self, ctx: &ActionCtx) -> Result<(), AppError> {
        let reads = crate::git::Runner::for_cancellable_read(ctx.cancel.clone());
        let remaining = ctx.deadline.saturating_duration_since(Instant::now());
        let budget = Budget::with_duration(remaining.min(Duration::from_secs(10)));
        if let Some(source) = &self.source {
            let live = crate::git::read_refs(&reads, ctx.git, ctx.repo, &budget)?;
            if !live.refs.contains(source) {
                return Err(error(ErrorCode::RepositoryChanged, "引用已在快照后移动"));
            }
        }
        if let Some((oid, raw)) = &self.head {
            let query = |args: &[OsString]| crate::git::strict_run(&reads, ctx.git, ctx.repo, args, &[], 4096, 5, &budget);
            let immediate = query(&["symbolic-ref".into(), "--no-recurse".into(), "-q".into(), "HEAD".into()])?;
            let same_name = if raw.is_empty() { immediate.status == 1 && immediate.stdout.is_empty() }
                else { immediate.status == 0 && immediate.stdout.strip_suffix(b"\n") == Some(raw.as_slice()) };
            if !same_name || !immediate.stderr.is_empty() { return Err(changed_head()); }
            // Require exact raw HEAD identity, OID and a direct attached branch.
            let mut args = ["for-each-ref", "--include-root-refs", "--sort=refname",
                "--format=%(refname)%00%(objectname)%00%(symref)", "HEAD"]
                .map(OsString::from).to_vec();
            let mut expected = format!("HEAD\0{oid}\0").into_bytes();
            expected.extend_from_slice(raw);
            expected.push(b'\n');
            if !raw.is_empty() {
                args.push(OsString::from_vec(raw.clone()));
                expected.extend_from_slice(raw);
                expected.extend_from_slice(format!("\0{oid}\0\n").as_bytes());
            }
            let now = query(&args)?;
            if now.status != 0 || !now.stderr.is_empty() || now.stdout != expected {
                return Err(changed_head());
            }
            // This preflight is not atomic with Git's write: an external
            // writer can still change HEAD or refs after the final read.
        }
        Ok(())
    }
}

impl Service {
    pub fn run_action(&self, req: RunActionRequest) -> Result<ActionResult, AppError> {
        self.run_action_with_cancel(req, None, false, None)
    }

    /// The target and raw-path binding for one reset-file confirmation. This is
    /// the same resolver the executor will use; the returned values must be
    /// re-resolved before the write.
    pub fn preview_file_reset(&self, repo_id: &str, query_id: &str, details_id: &str, file_id: &str) -> Result<ResetFilePreview, AppError> {
        let s = self.lock()?;
        let (_, commit_oid, path) = crate::session::preview_file_reset(&s, repo_id, query_id, details_id, file_id)?;
        Ok(ResetFilePreview { details_id: details_id.to_owned(), file_id: file_id.to_owned(), commit_oid, path })
    }

    /// Capture the workspace identity that a confirmed worktree write must
    /// still match when it executes: exact HEAD, full staged index bytes, and
    /// the bounded porcelain status. A file reset additionally binds the
    /// details/file identity, the target commit, the raw path, that path's
    /// staged index record and its worktree bytes. Run this before the dialog
    /// is shown; the executor re-reads and compares immediately before Git.
    pub fn capture_workspace_identity(
        &self,
        repo_id: &str,
        query_id: &str,
        file: Option<(&str, &str)>,
    ) -> Result<WorkspaceIdentity, AppError> {
        let (repo, head) = {
            let s = self.lock()?;
            let repo = s.repo_binding(repo_id)?;
            let q = s.graph.query.as_ref().filter(|q| q.result.query_id == query_id)
                .ok_or_else(|| error(ErrorCode::StaleRequest, "动作属于旧图快照"))?;
            (repo, q.refs.snapshot.head.clone())
        };
        let git = { let s = self.lock()?; Self::git(&s)? };
        let budget = Budget::with_duration(Duration::from_secs(10));
        let global = self.current_user_env().map(|env| env.global_config_files()).unwrap_or_default();
        let guard = WorktreeGuard::load(&self.action_reads, &git, &repo, &global, &budget)?;
        let status = read_status_bytes(&self.action_reads, &git, &repo, &guard, true, &budget)?;
        let index = read_index_bytes(&self.action_reads, &git, &repo, &budget)?;
        // For every worktree write, also bind the bounded content identity of
        // every affected path. A status record alone does not notice a second
        // edit to an already-modified file or an untracked file/directory whose
        // contents change under the same `??` record. Capture plus verification
        // share this one implementation; unverifiable state fails closed.
        let affected = if file.is_none() {
            read_workspace_affected(&self.action_reads, &git, &repo, &guard, &status, &budget)?
        } else {
            Vec::new()
        };
        match file {
            Some((details_id, file_id)) => {
                // Resolve through the retained query and live-read this file's
                // exact staged record and worktree state; no path is guessed.
                let (_, commit_oid, path) = {
                    let s = self.lock()?;
                    crate::session::preview_file_reset(&s, repo_id, query_id, details_id, file_id)?
                };
                let record = read_index_record(&self.action_reads, &git, &repo, &path, &budget)?;
                let worktree = read_worktree_file_state(&repo.root, &path)?;
                Ok(WorkspaceIdentity {
                    repo_id: repo_id.to_owned(),
                    query_id: query_id.to_owned(),
                    head,
                    index,
                    status,
                    affected: Vec::new(),
                    file: Some(FileResetIdentity {
                        details_id: details_id.to_owned(),
                        file_id: file_id.to_owned(),
                        commit_oid,
                        path,
                        index_record: record,
                        worktree,
                    }),
                })
            }
            None => Ok(WorkspaceIdentity {
                repo_id: repo_id.to_owned(),
                query_id: query_id.to_owned(),
                head,
                index,
                status,
                affected,
                file: None,
            }),
        }
    }

    /// Re-check one confirmed workspace identity. Any difference or a read
    /// that cannot be verified stops the write; no step runs. The exact
    /// selected operation decides which affected paths must match: a mixed
    /// reset rewrites only the index, a hard reset rewrites every tracked
    /// changed path, and clean/stash also bind removal-eligible untracked
    /// directories.
    fn verify_workspace_identity(&self, expected: &WorkspaceIdentity, git: &crate::git::GitExec, repo: &Repo, ctx: &ActionCtx, action: &ResolvedAction) -> Result<(), AppError> {
        let budget = Budget::with_duration(ctx.deadline.saturating_duration_since(Instant::now()).min(Duration::from_secs(10)));
        if budget.remaining().is_err() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
        // The exact snapshot HEAD must still be current for every workspace
        // write; the operation itself also re-verifies its own destination.
        {
            let s = self.lock()?;
            s.repo_binding(&expected.repo_id)?;
            s.graph.query.as_ref().filter(|q| q.result.query_id == expected.query_id)
                .ok_or_else(|| error(ErrorCode::StaleRequest, "动作属于旧图快照"))?;
        }
        crate::actions::checks::verify_head(&ctx, &expected.head)?;
        let global = self.current_user_env().map(|env| env.global_config_files()).unwrap_or_default();
        let guard = WorktreeGuard::load(ctx.reads, git, repo, &global, &budget)?;
        let status = read_status_bytes(ctx.reads, git, repo, &guard, true, &budget)?;
        if status != expected.status { return Err(workspace_changed()); }
        let index = read_index_bytes(ctx.reads, git, repo, &budget)?;
        if index != expected.index { return Err(workspace_changed()); }
        // Compare the visible affected state this action can reach. Porcelain
        // omits ignored paths: hard reset separately verifies its destination
        // tree and refuses obstructions rather than treating this as consent.
        let required = workspace_scope(action);
        if required != WorkspaceScope::None {
            let current = read_workspace_affected(ctx.reads, git, repo, &guard, &status, &budget)?;
            let current = workspace_filter(&current, required);
            let before = workspace_filter(&expected.affected, required);
            if current != before { return Err(workspace_changed()); }
        }
        if let Some(file) = &expected.file {
            let current = {
                let s = self.lock()?;
                crate::session::preview_file_reset(&s, &expected.repo_id, &expected.query_id, &file.details_id, &file.file_id)?
            };
            if current.1 != file.commit_oid || current.2 != file.path { return Err(workspace_changed()); }
            let current_record = read_index_record(ctx.reads, git, repo, &file.path, &budget)?;
            if current_record != file.index_record { return Err(workspace_changed()); }
            let current_worktree = read_worktree_file_state(&repo.root, &file.path)?;
            if current_worktree != file.worktree { return Err(workspace_changed()); }
        }
        // This is a bounded preflight, not an OS-level lock; an external writer
        // can still change the workspace between this read and Git's write.
        Ok(())
    }

    /// Display names and peeled OIDs alone cannot bind the selected ref.
    pub fn action_preview_ref_id(&self, repo_id: &str, query_id: &str, displayed: &NativeRef) -> Result<String, AppError> {
        let s = self.lock()?;
        s.repo_binding(repo_id)?;
        s.graph.query.as_ref()
            .filter(|q| q.result.query_id == query_id && displayed.symbolic_target.is_none()
                && q.refs.snapshot.refs.contains(displayed))
            .and_then(|q| q.ref_ids.get(&displayed.raw_name).cloned())
            .ok_or_else(|| error(ErrorCode::RepositoryChanged, "引用与显示的快照不一致"))
    }

    /// In-process GPUI variant: install the exact job token in the existing
    /// slot and enforce the retained graph's write preconditions.
    pub fn run_confirmed_action(
        &self,
        req: RunActionRequest,
        cancel: CancelToken,
    ) -> Result<ActionResult, AppError> {
        self.run_action_with_cancel(req, Some(cancel), true, None)
    }

    /// In-process GPUI variant for worktree-affecting writes. The workspace
    /// identity captured before consent is checked again before any step.
    pub fn run_confirmed_action_workspace(
        &self,
        req: RunActionRequest,
        cancel: CancelToken,
        workspace: Option<WorkspaceIdentity>,
    ) -> Result<ActionResult, AppError> {
        self.run_action_with_cancel(req, Some(cancel), true, workspace)
    }

    fn run_action_with_cancel(
        &self,
        req: RunActionRequest,
        caller_cancel: Option<CancelToken>,
        confirmed: bool,
        workspace: Option<WorkspaceIdentity>,
    ) -> Result<ActionResult, AppError> {
        if !confirmed && workspace.is_some() {
            return Err(error(ErrorCode::InvalidRequest, "工作区身份只能用于已确认的写操作"));
        }
        let request_id = req.request_id.clone();
        let result = (|| {
            let write = WriteSettings::default();
            // Check the environment before taking the slot: a missing environment
            // must not look like a busy or stuck action.
            let env = self.current_user_env()?;
            let (lease, repo, action, epoch, preview) = {
                let mut s = self.lock()?;
                let preview = if confirmed { Some(confirmed_preview(&s, &req)?) } else { None };
                let begun = begin_action_with_cancel(&mut s, &req, caller_cancel.as_ref())?;
                self.watch.lock().unwrap_or_else(|p|p.into_inner()).mute();
                (begun.0, begun.1, begun.2, s.epoch, preview)
            };
            let cancel = lease.cancel.clone();
            let mut guard = SlotGuard { session: &self.session, watch: &self.watch, lease: Some(lease), grant: None };
            let network = action.has_network();
            let deadline = if network { crate::actions::network_deadline() } else { crate::actions::deadline() };
            let network_env = if network {
                match self.grant_askpass(&request_id)? {
                    Some(grant) => {
                        let copy = env.with_askpass(&grant);
                        guard.grant = Some(grant);
                        Some(copy)
                    }
                    None => None,
                }
            } else { None };
            // Create-PR extras are resolved after the session lock is released;
            // a missing configuration aborts here and the guard still frees the
            // action slot without running any step.
            let extras = self.action_extras(&action, &repo)?;
            let completed = self.action_work(&env, network_env.as_ref().unwrap_or(&env), repo, &cancel, epoch, deadline, &action, write, &extras, preview.as_ref(), workspace.as_ref());
            guard.finish();
            completed
        })();
        result.map_err(|mut e| { e.request_id = request_id; e })
    }

    fn grant_askpass(&self, request_id: &str) -> Result<Option<AskpassGrant>, AppError> {
        let broker = self.askpass.lock().unwrap_or_else(|p| p.into_inner());
        match broker.as_ref() {
            Some(broker) => broker.grant(request_id).map(Some),
            None => Ok(None),
        }
    }

    fn action_extras(&self, action: &ResolvedAction, repo: &Repo) -> Result<ActionExtras, AppError> {
        if !matches!(action, ResolvedAction::CreatePullRequest { .. }) {
            return Ok(ActionExtras::default());
        }
        self.data_dir()?;
        let key = crate::review::repo_key(&repo.root);
        let state = {
            let guard = self.repo_states.lock().unwrap_or_else(|p| p.into_inner());
            let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
            store.get(&key)?.0
        };
        let config = state.pull_request_config
            .ok_or_else(|| error(ErrorCode::NotConfigured, "未配置 PR 提供方"))?;
        let opener = self.opener.lock().unwrap_or_else(|p| p.into_inner()).clone();
        Ok(ActionExtras { opener, pull_request: Some(PrContext { config, custom: Vec::new() }) })
    }

    fn action_work(&self, env: &crate::exec::UserEnv, network_env: &crate::exec::UserEnv, repo: Repo, cancel: &crate::exec::CancelToken, epoch: u64, deadline: Instant, action: &ResolvedAction, write: WriteSettings, extras: &ActionExtras, preview: Option<&ConfirmedPreview>, workspace: Option<&WorkspaceIdentity>) -> Result<ActionResult, AppError> {
        let git = { let s = self.lock()?; Self::git(&s)? };
        self.revalidate_action(&git, &repo, epoch)?;
        let ctx = ActionCtx {
            reads: &self.action_reads, ops: &self.ops, git: &git, repo: &repo, env, network_env,
            cancel, deadline, write, extras,
        };
        if let Some(preview) = preview {
            preview.verify(&ctx)?;
        }
        if let Some(expected) = workspace {
            self.verify_workspace_identity(expected, &git, &repo, &ctx, action)?;
        }
        crate::actions::execute(&ctx, action)
    }

    /// Same metadata authority rules as reads, but on the action runner. A
    /// changed repository invalidates the session so no later read can publish
    /// a graph from the old metadata.
    pub(crate) fn revalidate_action(&self, git: &crate::git::GitExec, repo: &Repo, epoch: u64) -> Result<(), AppError> {
        let budget = crate::git::Budget::rpc();
        match crate::git::revalidate_repo(&self.action_reads, git, repo, &budget) {
            Ok(()) => Ok(()),
            Err(e) => {
                let mut s = self.lock()?;
                s.live()?;
                if s.epoch != epoch { return Err(error(ErrorCode::StaleRequest, "动作属于旧仓库状态")); }
                if crate::git::metadata_validation_failure(&e) {
                    self.revoke_locked(&mut s);
                    let live = s.live();
                    drop(s);
                    self.stop_watcher_if_unbound();
                    live?;
                }
                Err(e)
            }
        }
    }

    pub fn cancel_action(&self, req: CancelActionRequest) -> Result<CancelActionResult, AppError> {
        validate_id(&req.action_request_id, 64).map_err(|c| error(c, "动作标识不合法"))?;
        let cancelled = { self.lock()?.cancel_action(&req.action_request_id) };
        if cancelled {
            let broker = self.askpass.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(broker) = broker.as_ref() { broker.cancel_for(&req.action_request_id); }
        }
        Ok(CancelActionResult { cancelled })
    }

    pub fn set_askpass(&self, broker: AskpassBroker) {
        *self.askpass.lock().unwrap_or_else(|p| p.into_inner()) = Some(broker);
    }

    pub fn get_prompt(&self, _req: GetPromptRequest) -> Result<PromptState, AppError> {
        let broker = self.askpass.lock().unwrap_or_else(|p| p.into_inner());
        let prompt = broker.as_ref().and_then(AskpassBroker::pending).map(|prompt| PromptViewWire {
            prompt_id: prompt.prompt_id,
            action_request_id: prompt.action_request_id,
            text: prompt.text,
            secret: prompt.secret,
        });
        Ok(PromptState { prompt })
    }

    pub fn answer_prompt(&self, req: AnswerPromptRequest) -> Result<AnswerPromptResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.prompt_id, 128).map_err(|c| error(c, "凭据提示标识不合法"))?;
            let broker = self.askpass.lock().unwrap_or_else(|p| p.into_inner());
            match broker.as_ref() {
                Some(broker) => broker.answer(&req.prompt_id, req.answer.as_deref()),
                None => Ok(false),
            }
        })();
        result.map(|accepted| AnswerPromptResult { accepted }).map_err(|mut e| { e.request_id = request_id; e })
    }

    /// Configured remote URLs may embed credentials, so they never cross IPC.
    /// The internal read stays complete; only the renderer projection drops them.
    fn repo_config_without_remote_urls(mut config: RepoConfig) -> RepoConfig {
        for remote in &mut config.remotes {
            remote.url = None;
            remote.push_url = None;
        }
        config
    }

    pub fn get_repo_config(&self, req: RepoConfigRequest) -> Result<RepoConfig, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|c| error(c, "请求标识不合法"))?;
            let global = self.user_env.lock().unwrap_or_else(|p| p.into_inner()).clone()
                .map(|env| env.global_config_files()).unwrap_or_default();
            let (git, repo, epoch) = {
                let s = self.lock()?;
                let git = Self::git(&s)?;
                let repo = s.repo_binding(&req.repo_id)?;
                (git, repo, s.epoch)
            };
            let budget = Budget::with_duration(Duration::from_secs(10));
            let mut metadata_revoked = false;
            // Capture the same main-config snapshot the display read will use,
            // so a writable revision cannot describe a later config state.
            let main_before = if crate::remote_config::config_lock_absent(&repo) {
                crate::remote_config::read_main_config(&repo).ok()
            } else {
                None
            };
            let config = self.revalidate(&git, &repo, epoch, &budget, &mut metadata_revoked)
                .and_then(|()| crate::git::config::read_repo_config(&self.runner, &git, &repo, &global, &budget));
            let s = self.lock()?;
            // Metadata invalidation revoked the binding; preserve that RPC's
            // diagnostic only while this call still owns the current revocation.
            if s.epoch != epoch {
                s.live()?;
                if super::own_metadata_revocation(&s, epoch, metadata_revoked) {
                    if let Err(e) = config { return Err(e); }
                }
                return Err(error(ErrorCode::StaleRequest, "仓库配置读取属于旧仓库状态"));
            }
            let config = config?;
            s.repo_binding(&req.repo_id)?;
            drop(s);
            let states = main_before.as_ref().and_then(|main| {
                if crate::remote_config::same_config(&repo, main).is_err() {
                    return None;
                }
                Some(crate::remote_config::writable_states_with_main(
                    &self.runner, &git, &repo, main, Instant::now() + Duration::from_secs(10),
                ))
            }).unwrap_or_default();
            // The extra revision reads happen without the session lock; recheck
            // the epoch so a repository switch cannot publish old-repo tokens.
            let s = self.lock()?;
            if s.epoch != epoch {
                s.live()?;
                return Err(error(ErrorCode::StaleRequest, "仓库配置读取属于旧仓库状态"));
            }
            s.repo_binding(&req.repo_id)?;
            let mut projected = Self::repo_config_without_remote_urls(config);
            if states.is_empty() || !main_before.as_ref().is_some_and(|main| {
                crate::remote_config::writable_snapshot_is_current(&repo, main)
            }) {
                return Ok(projected);
            }
            for remote in &mut projected.remotes {
                if let Some(state) = states.get(remote.name.as_bytes()) {
                    remote.revision = crate::remote_config::revisions().issue(&repo, remote.name.as_bytes(), state).ok().flatten();
                }
            }
            Ok(projected)
        })();
        result.map_err(|mut e| { e.request_id = request_id; e })
    }

    /// Annotated tag details are a strict read, not a write action: no action
    /// slot is taken. The epoch and history generation captured with the query
    /// binding ensure a concurrent refresh cannot publish details for the old
    /// snapshot after this call started.
    pub fn get_tag_details(&self, req: TagDetailsRequest) -> Result<TagDetails, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            let (lease, git, repo, tag) = {
                let s = self.lock()?;
                let git = Self::git(&s)?;
                let (lease, repo, tag) = s.begin_tag_details(&req)?;
                (lease, git, repo, tag)
            };
            let budget = Budget::with_duration(std::time::Duration::from_secs(10));
            let mut metadata_revoked = false;
            let result = self.revalidate(&git, &repo, lease.epoch, &budget, &mut metadata_revoked)
                .and_then(|()| {
                    let (mut details, kind)=read_tag_details_with_sig(&self.runner, &git, &repo, &tag, &budget)?;
                    if let Some(kind)=kind {
                        // A missing verifier, unreadable config or other
                        // signature failure keeps the tag details visible and
                        // records the concrete reason instead of failing the read.
                        let verified = self.current_user_env()
                            .and_then(|user| verify_env(&self.runner, &git, &repo, &user, &budget))
                            .and_then(|env| tag_signature(&self.runner, &git, &repo, &env, &details.tag_oid, kind, &budget));
                        match verified {
                            Ok(signature) => details.signature = Some(signature),
                            Err(error) => details.warnings.push(Warning {
                                code: "signatureUnavailable".into(),
                                message: error.message,
                            }),
                        }
                    }
                    Ok(details)
                });
            let s = self.lock()?;
            if let Err(stale) = s.check_tag_details(&lease) {
                // Preserve the metadata diagnostic when this call itself revoked
                // the session, matching the existing details path.
                if super::own_metadata_revocation(&s, lease.epoch, metadata_revoked) {
                    if let Err(e) = result { return Err(e); }
                }
                return Err(stale);
            }
            result
        })();
        result.map_err(|mut e| { e.request_id = request_id; e })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::CancelToken;

    #[test]
    fn caller_token_is_installed_in_slot_and_lease_before_unlock() {
        use crate::test_common::{ActionFixture, TestRepo};
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let fixture = ActionFixture::open_graph(&t);
        let graph = fixture.graph.as_ref().unwrap();
        let head = t.git(&["rev-parse", "HEAD"]);
        let req = RunActionRequest {
            request_id: "act".into(),
            repo_id: fixture.repo.repo_id.clone(),
            query_id: graph.query_id.clone(),
            action: Action::CheckoutCommit { oid: head },
        };
        let caller = CancelToken::new();
        let mut session = fixture.service.lock().unwrap();
        let (lease, _, _) =
            begin_action_with_cancel(&mut session, &req, Some(&caller)).unwrap();
        assert!(!session.action.as_ref().unwrap().cancel.is_cancelled());
        caller.cancel();
        assert!(session.action.as_ref().unwrap().cancel.is_cancelled());
        assert!(lease.cancel.is_cancelled());
        session.finish_action(&lease);
        assert!(!session.action_running());

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let error = begin_action_with_cancel(&mut session, &req, Some(&cancelled)).unwrap_err();
        assert_eq!(error.code, ErrorCode::Cancelled);
        assert!(!session.action_running());
    }

    #[test]
    fn repo_config_withholds_revision_when_writer_locks_during_final_snapshot_check() {
        use crate::{git::{DiscoveryEnv, Runner}, test_common::{TestRepo, TestService}};

        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        t.git(&["config", "remote.origin.url", "https://example.invalid/origin.git"]);
        let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
        service.bootstrap().unwrap();
        let repo = service.add_and_open(&t.root).unwrap();
        let read = || service.get_repo_config(RepoConfigRequest {
            request_id: "config".into(), repo_id: repo.repo_id.clone(),
        }).unwrap().remotes.into_iter().find(|remote| remote.name == "origin").unwrap();
        assert!(read().revision.is_some());

        let sentinel = t.root.join(".git/config.lock");
        let path = sentinel.clone();
        crate::remote_config::BEFORE_WRITABLE_SNAPSHOT_COMPARE.with(|hook| hook.set(Some(Box::new(move || {
            std::fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap();
        }))));
        let remote = read();
        assert!(sentinel.is_file(), "fixture writer still holds the lock");
        assert!(remote.revision.is_none(), "a lock taken during verification must suppress the revision");
        std::fs::remove_file(sentinel).unwrap();
        assert!(read().revision.is_some());
    }

    #[test]
    fn repo_config_projection_drops_remote_urls_and_keeps_other_fields() {
        let config = RepoConfig {
            remotes: vec![
                RemoteConfig {
                    name: "origin".into(),
                    revision: Some("rr_fixture".into()),
                    url: Some("fixture-remote-url".into()),
                    push_url: Some("fixture-push-url".into()),
                },
                RemoteConfig { name: "mirror".into(), revision: None, url: None, push_url: None },
            ],
            branches: vec![BranchConfig {
                name: "main".into(),
                remote: Some("origin".into()),
                push_remote: Some("mirror".into()),
            }],
            push_default: Some("origin".into()),
            user: UserConfig {
                name: ScopedValue { local: Some("Local".into()), global: None },
                email: ScopedValue { local: None, global: Some("fixture@example.invalid".into()) },
            },
            diff_tool: Some("vimdiff".into()),
            gui_diff_tool: None,
            warnings: vec![Warning { code: "configEncoding".into(), message: "fixture warning".into() }],
        };
        let projected = Service::repo_config_without_remote_urls(config);
        assert_eq!(projected.remotes[0].name, "origin");
        assert!(projected.remotes[0].url.is_none());
        assert!(projected.remotes[0].push_url.is_none());
        assert_eq!(projected.remotes[1].name, "mirror");
        assert_eq!(projected.branches[0].remote.as_deref(), Some("origin"));
        assert_eq!(projected.branches[0].push_remote.as_deref(), Some("mirror"));
        assert_eq!(projected.push_default.as_deref(), Some("origin"));
        assert_eq!(projected.user.name.local.as_deref(), Some("Local"));
        assert_eq!(projected.user.email.global.as_deref(), Some("fixture@example.invalid"));
        assert_eq!(projected.diff_tool.as_deref(), Some("vimdiff"));
        assert!(projected.gui_diff_tool.is_none());
        assert_eq!(projected.warnings[0].code, "configEncoding");

        // The wire shape keeps both keys present, exactly as the frontend validator requires.
        let wire = serde_json::to_value(&projected).unwrap();
        assert!(wire["remotes"][0]["revision"].is_string());
        assert!(wire["remotes"][1]["revision"].is_null());
        assert!(wire["remotes"][0]["url"].is_null());
        assert!(wire["remotes"][0]["pushUrl"].is_null());
    }

    #[test]
    fn panic_still_releases_the_action_slot() {
        let session = std::sync::Mutex::new(Session::new());
        let watch = std::sync::Mutex::new(WatchGate::new());
        let lease = {
            let mut s = session.lock().unwrap();
            let cancel = CancelToken::new();
            s.action = Some(crate::session::ActionSlot { request_id: "act".into(), cancel: cancel.clone(), slot: 1 });
            ActionLease { request_id: "act".into(), cancel, slot: 1 }
        };
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = SlotGuard { session: &session, watch: &watch, lease: Some(lease), grant: None };
            panic!("action panic");
        }));
        assert!(panicked.is_err());
        assert!(!session.lock().unwrap().action_running());
    }
}
