//! The blocking side of the actions feature.
//!
//! Authority is prepared before a menu or confirmation is shown: the browser's
//! own Git discovery environment opens the selected repository through one
//! private core `Service`, loads one graph query, and retains that exact
//! service/query/repository plus the graph's authoritative `HeadState` and
//! target identity. Execution reuses that retained snapshot and sends the
//! caller's cancellation token through the one additive core admission adapter;
//! it never re-opens the repository or resolves a replacement after consent.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use treering_core::exec::{CancelToken, UserEnv};
use treering_core::git::{
    Budget, NativeRef, Runner, discover_git, discover_repo,
};
use treering_core::service::{ResetFilePreview, Service, WorkspaceIdentity};
use treering_core::types::{
    Action, ActionTarget, AddProjectResult, AppError, ErrorCode, GitState, GraphOptions,
    GraphResult, GraphSelection, HeadState, LoadGraphRequest,
    RefreshProjectTreeRequest, RunActionRequest,
};

use crate::app_state::{ContextTarget, CoreSession, RepoSession};

/// One user-visible target of a local action. References are raw ref names so
/// extraction never depends on a display label or a split at the first slash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalTarget {
    Ref(Vec<u8>),
    Commit(String),
}

/// The approved first-batch actions. Each variant carries only the values the
/// dialog collected; ref IDs are resolved against the prepared Service snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LocalAction {
    CheckoutBranch {
        raw_ref: Vec<u8>,
    },
    CheckoutRemoteBranch {
        raw_ref: Vec<u8>,
        branch_name: String,
    },
    CreateBranch {
        target_oid: String,
        name: String,
        checkout: bool,
        force: bool,
    },
    RenameBranch {
        raw_ref: Vec<u8>,
        new_name: String,
    },
    DeleteBranch {
        raw_ref: Vec<u8>,
        force: bool,
    },
    Merge {
        target: LocalTarget,
        no_fast_forward: bool,
        squash: bool,
        no_commit: bool,
    },
    Rebase {
        target: LocalTarget,
        ignore_date: bool,
    },
    CheckoutCommit {
        oid: String,
    },
    CherryPick {
        oid: String,
        parent_index: Option<u8>,
        record_origin: bool,
        no_commit: bool,
    },
    Revert {
        oid: String,
        parent_index: Option<u8>,
    },
    ResetBranch {
        oid: String,
        mode: treering_core::types::ResetMode,
    },
    AddTag {
        target_oid: String,
        name: String,
        tag_type: treering_core::types::TagType,
        message: String,
        force: bool,
    },
    DeleteTag {
        raw_ref: Vec<u8>,
    },
    DropCommit {
        oid: String,
    },
    StashPush {
        message: String,
        include_untracked: bool,
    },
    StashApply {
        stash_id: String,
        reinstate_index: bool,
    },
    StashPop {
        stash_id: String,
        reinstate_index: bool,
    },
    StashDrop {
        stash_id: String,
    },
    StashBranch {
        stash_id: String,
        branch_name: String,
    },
    ResetUncommitted {
        mode: treering_core::types::UncommittedResetMode,
    },
    CleanUntracked {
        directories: bool,
    },
    ResetFileToRevision {
        details_id: String,
        file_id: String,
    },
}

/// Worker outcome. `CancelledBeforeStart` is reserved for a cancel that was
/// observed before the core action slot was taken, so no Git process ran.
#[derive(Debug)]
pub(crate) enum RunOutcome {
    Completed(treering_core::types::ActionResult),
    CancelledBeforeStart,
    Failed(AppError),
}

/// Everything needed to construct one Service-backed engine. Tests inject an
/// isolated user environment and data root; discovery is always derived from
/// the selected path by the browser's existing trust rules.
pub(crate) struct ActionEnvironment {
    pub user_env: UserEnv,
    pub data_root: PathBuf,
}

#[cfg(test)]
#[derive(Default)]
pub(super) struct TestHooks {
    pub before_run: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    pub before_admit: Mutex<Option<Arc<dyn Fn(&CancelToken) + Send + Sync>>>,
}

pub(crate) struct ActionEngine {
    user_env: UserEnv,
    data_root: PathBuf,
    sequence: AtomicU64,
    background: gpui::BackgroundExecutor,
    #[cfg(test)]
    hooks: TestHooks,
}

/// One fully prepared write authority. Dropping it shuts down the private
/// Service and removes its isolated project store. The retained graph is the
/// only source of ref IDs, target identity and HEAD for the confirmation.
pub(crate) struct PreparedAction {
    pub(crate) service: Arc<Service>,
    cleanup: Option<PrepareGuard>,
    background: gpui::BackgroundExecutor,
    #[allow(dead_code)]
    pub root: PathBuf,
    pub display_path: String,
    pub repo_id: String,
    pub query_id: String,
    pub head: HeadState,
    pub graph: Arc<GraphResult>,
    pub target: ContextTarget,
    pub target_ref_id: Option<String>,
    /// Pre-consent workspace identity for worktree writes. Captured on the
    /// prepare worker and checked again by core immediately before Git runs.
    pub workspace: Option<Arc<WorkspaceIdentity>>,
    /// For a reset-file request, the details/file binding and its exact target.
    pub reset_file: Option<ResetFilePreview>,
}

impl Drop for PreparedAction {
    fn drop(&mut self) {
        let cleanup = self.cleanup.take();
        self.background.spawn(async move { drop(cleanup) }).detach();
    }
}

fn stale() -> AppError {
    AppError::new(
        "",
        ErrorCode::RepositoryChanged,
        "仓库已变化，请重新选择操作目标。",
        false,
    )
}

impl PreparedAction {
    /// Translate only the local actions the existing owner can present and
    /// confirm. Remote extensions of otherwise local actions are not supported.
    pub(crate) fn localize(&self, action: Action) -> Result<LocalAction, AppError> {
        let raw = |id: &str| {
            if self.target_ref_id.as_deref() != Some(id) { return Err(stale()); }
            self.target.raw_ref.clone().ok_or_else(stale)
        };
        let target = |target: ActionTarget| match target {
            ActionTarget::Ref { ref_id } => Ok(LocalTarget::Ref(raw(&ref_id)?)),
            ActionTarget::Commit { oid } => Ok(LocalTarget::Commit(oid)),
        };
        let local = match action {
            Action::CheckoutBranch { ref_id, pull_afterwards: None } => LocalAction::CheckoutBranch { raw_ref: raw(&ref_id)? },
            Action::CheckoutRemoteBranch { ref_id, branch_name } => LocalAction::CheckoutRemoteBranch { raw_ref: raw(&ref_id)?, branch_name },
            Action::CreateBranch { name, target_oid, checkout, .. } => LocalAction::CreateBranch { name, target_oid, checkout, force: false },
            Action::RenameBranch { ref_id, new_name } => LocalAction::RenameBranch { raw_ref: raw(&ref_id)?, new_name },
            Action::DeleteBranch { ref_id, delete_on_remotes, .. } if delete_on_remotes.is_empty() => LocalAction::DeleteBranch { raw_ref: raw(&ref_id)?, force: false },
            Action::Merge { target: end, no_fast_forward, squash, no_commit } => LocalAction::Merge { target: target(end)?, no_fast_forward, squash, no_commit },
            Action::Rebase { target: end, ignore_date } => LocalAction::Rebase { target: target(end)?, ignore_date },
            Action::CheckoutCommit { oid } => LocalAction::CheckoutCommit { oid },
            Action::CherryPick { oid, parent_index, record_origin, no_commit } => LocalAction::CherryPick { oid, parent_index, record_origin, no_commit },
            Action::Revert { oid, parent_index } => LocalAction::Revert { oid, parent_index },
            Action::ResetBranch { oid, mode } => LocalAction::ResetBranch { oid, mode },
            Action::AddTag { name, target_oid, tag_type, message, push_to_remote: None, skip_remote_check: false, .. } => LocalAction::AddTag { name, target_oid, tag_type, message, force: false },
            Action::DeleteTag { ref_id, delete_on_remote: None } => LocalAction::DeleteTag { raw_ref: raw(&ref_id)? },
            // Drop commit is offered only by the commit context menu. Other
            // panels may not inject it as a prefill intent (the T5 intent
            // contract keeps unsupported action kinds out of this surface).
            Action::StashPush { message, include_untracked } => LocalAction::StashPush { message, include_untracked },
            Action::StashApply { stash_id, reinstate_index } => LocalAction::StashApply { stash_id, reinstate_index },
            Action::StashPop { stash_id, reinstate_index } => LocalAction::StashPop { stash_id, reinstate_index },
            Action::StashDrop { stash_id } => LocalAction::StashDrop { stash_id },
            Action::StashBranch { stash_id, branch_name } => LocalAction::StashBranch { stash_id, branch_name },
            Action::ResetUncommitted { mode } => LocalAction::ResetUncommitted { mode },
            Action::CleanUntracked { directories } => LocalAction::CleanUntracked { directories },
            Action::ResetFileToRevision { details_id, file_id } => LocalAction::ResetFileToRevision { details_id, file_id },
            _ => return Err(AppError::new("", ErrorCode::InvalidRequest, "This action is not supported by the actions panel.", false)),
        };
        // A prefill provides values, never trust or force consent.
        self.verify_intent(&local)?;
        Ok(local)
    }

    /// The exact target shown by the confirmation must still be the intent's
    /// target. This is a comparison against the retained snapshot, never a new
    /// repository read.
    pub(crate) fn verify_intent(&self, intent: &LocalAction) -> Result<(), AppError> {
        let commit = self.target.commit_oid().unwrap_or_default();
        let raw = self.target.raw_ref.as_deref();
        let raw_matches = |expected: &[u8]| raw == Some(expected) && raw.is_some();
        let commit_matches = |expected: &str| raw.is_none() && expected == commit;
        let matched = match intent {
            LocalAction::CheckoutBranch { raw_ref }
            | LocalAction::CheckoutRemoteBranch { raw_ref, .. }
            | LocalAction::RenameBranch { raw_ref, .. }
            | LocalAction::DeleteBranch { raw_ref, .. }
            | LocalAction::DeleteTag { raw_ref } => raw_matches(raw_ref),
            LocalAction::Merge { target, .. } | LocalAction::Rebase { target, .. } => match target {
                LocalTarget::Ref(expected) => raw_matches(expected),
                LocalTarget::Commit(expected) => commit_matches(expected),
            },
            LocalAction::CheckoutCommit { oid }
            | LocalAction::CherryPick { oid, .. }
            | LocalAction::Revert { oid, .. }
            | LocalAction::ResetBranch { oid, .. }
            | LocalAction::DropCommit { oid }
            | LocalAction::CreateBranch {
                target_oid: oid, ..
            }
            | LocalAction::AddTag {
                target_oid: oid, ..
            } => commit_matches(oid),
            // Stash, uncommitted and file-reset actions do not bind to a
            // commit/ref target at preview time; their live identity is
            // verified by core at admission against the retained query.
            LocalAction::StashPush { .. }
            | LocalAction::StashApply { .. }
            | LocalAction::StashPop { .. }
            | LocalAction::StashDrop { .. }
            | LocalAction::StashBranch { .. }
            | LocalAction::ResetUncommitted { .. }
            | LocalAction::CleanUntracked { .. }
            | LocalAction::ResetFileToRevision { .. } => true,
        };
        if !matched {
            return Err(stale());
        }
        Ok(())
    }
}

struct PrepareGuard {
    service: Option<Arc<Service>>,
    dir: PathBuf,
}

impl Drop for PrepareGuard {
    fn drop(&mut self) {
        if let Some(service) = self.service.take() {
            service.shutdown();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl ActionEngine {
    pub(crate) fn production(background: gpui::BackgroundExecutor) -> Self {
        Self::new(ActionEnvironment {
            user_env: UserEnv::from_process(&[]),
            data_root: std::env::temp_dir(),
        }, background)
    }

    pub(crate) fn new(environment: ActionEnvironment, background: gpui::BackgroundExecutor) -> Self {
        Self {
            user_env: environment.user_env,
            data_root: environment.data_root,
            sequence: AtomicU64::new(0),
            background,
            #[cfg(test)]
            hooks: TestHooks::default(),
        }
    }

    /// Production engine over the window's one core session. It never creates
    /// or shuts down a private `Service`.
    pub(crate) fn for_session(
        _session: Arc<CoreSession>,
        background: gpui::BackgroundExecutor,
    ) -> Self {
        Self::new(
            ActionEnvironment {
                user_env: UserEnv::from_process(&[]),
                data_root: std::env::temp_dir(),
            },
            background,
        )
    }

    /// Prepare authority from the graph the window already retains. Target
    /// identity and ref ids come only from that immutable captured page; no
    /// live refs are read and no service is constructed.
    pub(crate) fn prepare_retained(
        &self,
        session: &Arc<CoreSession>,
        repo: &RepoSession,
        graph: Arc<GraphResult>,
        root: std::path::PathBuf,
        display_path: String,
        target: &ContextTarget,
        displayed: Option<NativeRef>,
        reset_file: Option<(&str, &str)>,
        cancel: CancelToken,
    ) -> Result<Arc<PreparedAction>, AppError> {
        if cancel.is_cancelled() {
            return Err(AppError::new("", ErrorCode::Cancelled, "动作已取消", false));
        }
        let Some(query_id) = repo.query_id.as_deref() else {
            return Err(stale());
        };
        let target_ref_id = match (target.raw_ref.as_deref(), displayed) {
            (Some(raw), Some(badge))
                if badge.raw_name == raw
                    && badge.commit_oid.as_deref() == target.commit_oid()
                    && session
                        .retained_native_refs(&repo.repo_id, query_id)
                        .map_err(|_| stale())?
                        .contains(&badge) =>
            {
                Some(
                    session
                        .service()
                        .action_preview_ref_id(&repo.repo_id, query_id, &badge)
                        .map_err(|_| stale())?,
                )
            }
            (None, None) => None,
            _ => return Err(stale()),
        };
        // A commit row must still be part of this retained page; stash and
        // uncommitted rows are bound by their retained stash summary.
        match &target.target {
            crate::app_state::RowTarget::Commit { oid } => {
                if !graph.commits.iter().any(|commit| commit.hash == *oid) {
                    return Err(stale());
                }
                if target.raw_ref.is_none() && target_ref_id.is_some() {
                    return Err(stale());
                }
            }
            crate::app_state::RowTarget::Stash { stash_id } => {
                if !graph.commits.iter().any(|commit| {
                    commit.stash.as_ref().is_some_and(|entry| &entry.stash_id == stash_id)
                }) {
                    return Err(stale());
                }
                if target.raw_ref.is_some() || target_ref_id.is_some() {
                    return Err(stale());
                }
            }
            crate::app_state::RowTarget::Uncommitted => {
                if graph.uncommitted.is_none() || target.raw_ref.is_some() || target_ref_id.is_some() {
                    return Err(stale());
                }
            }
        }
        let service = session.service().clone();
        let reset_preview = match reset_file {
            Some((details_id, file_id)) => {
                Some(service.preview_file_reset(&repo.repo_id, query_id, details_id, file_id)?)
            }
            None => None,
        };
        // Capture the workspace exactly once, before any menu or confirmation
        // is shown. The same identity is checked again by core before Git runs.
        let workspace = if needs_workspace_identity(target, reset_file.is_some()) {
            Some(service.capture_workspace_identity(&repo.repo_id, query_id, reset_file)?)
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(AppError::new("", ErrorCode::Cancelled, "动作已取消", false));
        }
        Ok(Arc::new(PreparedAction {
            service,
            cleanup: None,
            background: self.background.clone(),
            root,
            display_path,
            repo_id: repo.repo_id.clone(),
            query_id: query_id.to_string(),
            head: graph.head.clone(),
            graph,
            target: target.clone(),
            target_ref_id,
            workspace: workspace.map(Arc::new),
            reset_file: reset_preview,
        }))
    }

    /// Discover through the browser's fixed Git locations/exclusions, open the
    /// repository through one private Service, and retain one graph query.
    pub(crate) fn prepare(
        &self,
        path: &Path,
        options: &GraphOptions,
        target: &ContextTarget,
        displayed: Option<NativeRef>,
        reset_file: Option<(&str, &str)>,
        cancel: CancelToken,
    ) -> Result<Arc<PreparedAction>, AppError> {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let storage_error = |error: std::io::Error| {
            AppError::new(
                "",
                ErrorCode::StorageFailed,
                &format!("动作数据目录不可用: {error}"),
                false,
            )
        };
        // macOS's temp path can traverse /var; project-store ancestors must be real.
        let parent = self.data_root.canonicalize().map_err(storage_error)?;
        let dir = loop {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let dir = parent.join(format!("treering-actions-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(storage_error(error)),
            }
        };
        let mut guard = PrepareGuard {
            service: None,
            dir: dir.clone(),
        };
        let discovery = crate::data::discovery_environment(path).map_err(|message| {
            AppError::new("", ErrorCode::RepoUnavailable, &message, false)
        })?;
        let runner = Runner::for_cancellable_read(cancel.clone());
        let root = discover_root(&runner, &discovery, path)?;
        let service = Arc::new(Service::new(runner, discovery));
        guard.service = Some(service.clone());
        service.set_user_env(self.user_env.clone());
        service
            .bind_project_tree_paths(
                dir.join("project-tree.json"),
                dir.join("projects.json"),
            )
            .map_err(|error| error)?;
        if service.bootstrap()?.git != GitState::Ready {
            return Err(AppError::new(
                "",
                ErrorCode::GitUnavailable,
                "没有可用的 Git",
                false,
            ));
        }
        let (repo_id, display_path) = open_selected(&service, &root)?;
        // Action authority only needs the history snapshot. Stash rows are
        // cheap to include; the worktree status count is only needed for the
        // synthetic uncommitted row and never for a commit/ref preview.
        let mut preview_options = options.clone();
        preview_options.show_stashes = true;
        preview_options.show_uncommitted = matches!(target.target, crate::app_state::RowTarget::Uncommitted);
        let graph = service.load_graph(LoadGraphRequest::Load {
            request_id: format!("prepare_graph_{sequence}"),
            repo_id: repo_id.clone(),
            selection: GraphSelection::All,
            options: preview_options,
            count: 100_000,
        })?;
        let target_ref_id = match (target.raw_ref.as_deref(), displayed) {
            (Some(raw), Some(badge)) if badge.raw_name == raw
                && badge.commit_oid.as_deref() == target.commit_oid() => {
                Some(service.action_preview_ref_id(&repo_id, &graph.query_id, &badge)
                    .map_err(|_| stale())?)
            }
            (None, None) => None,
            _ => return Err(stale()),
        };
        match &target.target {
            crate::app_state::RowTarget::Commit { oid } => {
                if !graph.commits.iter().any(|commit| commit.hash == *oid) || target_ref_id.is_some() != target.raw_ref.is_some() {
                    return Err(stale());
                }
            }
            crate::app_state::RowTarget::Stash { stash_id } => {
                if !graph.commits.iter().any(|commit| {
                    commit.stash.as_ref().is_some_and(|entry| &entry.stash_id == stash_id)
                }) || target.raw_ref.is_some() {
                    return Err(stale());
                }
            }
            crate::app_state::RowTarget::Uncommitted => {
                if graph.uncommitted.is_none() || target.raw_ref.is_some() {
                    return Err(stale());
                }
            }
        }
        let reset_preview = match reset_file {
            Some((details_id, file_id)) => {
                Some(service.preview_file_reset(&repo_id, &graph.query_id, details_id, file_id)?)
            }
            None => None,
        };
        let workspace = if needs_workspace_identity(target, reset_file.is_some()) {
            Some(service.capture_workspace_identity(&repo_id, &graph.query_id, reset_file)?)
        } else {
            None
        };
        if cancel.is_cancelled() {
            return Err(AppError::new("", ErrorCode::Cancelled, "动作已取消", false));
        }
        Ok(Arc::new(PreparedAction {
            service,
            cleanup: Some(guard),
            background: self.background.clone(),
            root,
            display_path,
            repo_id,
            query_id: graph.query_id.clone(),
            head: graph.head.clone(),
            graph: Arc::new(graph),
            target: target.clone(),
            target_ref_id,
            workspace: workspace.map(Arc::new),
            reset_file: reset_preview,
        }))
    }

    /// Execute only the prepared snapshot. The caller's job token is handed to
    /// core admission unchanged; a replacement moved after consent is caught by
    /// core's live ref check instead of being resolved again here.
    pub(crate) fn run(
        &self,
        prepared: Arc<PreparedAction>,
        request_id: String,
        intent: LocalAction,
        cancel: &CancelToken,
    ) -> RunOutcome {
        if cancel.is_cancelled() {
            return RunOutcome::CancelledBeforeStart;
        }
        if let Err(error) = prepared.verify_intent(&intent) {
            return RunOutcome::Failed(error);
        }
        let action = match resolve(prepared.target_ref_id.as_deref(), &intent) {
            Ok(action) => action,
            Err(error) => return RunOutcome::Failed(error),
        };
        #[cfg(test)]
        {
            let hook = self
                .hooks
                .before_run
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook();
            }
        }
        if cancel.is_cancelled() {
            return RunOutcome::CancelledBeforeStart;
        }
        #[cfg(test)]
        {
            let hook = self
                .hooks
                .before_admit
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();
            if let Some(hook) = hook {
                hook(cancel);
            }
        }
        // No final UI-side check: admission itself refuses an already-cancelled
        // caller token and installs that same token before the slot is usable.
        let request = RunActionRequest {
            request_id,
            repo_id: prepared.repo_id.clone(),
            query_id: prepared.query_id.clone(),
            action,
        };
        let outcome = if let Some(workspace) = prepared.workspace.clone() {
            prepared
                .service
                .run_confirmed_action_workspace(request, cancel.clone(), Some((*workspace).clone()))
        } else {
            prepared.service.run_confirmed_action(request, cancel.clone())
        };
        match outcome {
            Ok(result) => RunOutcome::Completed(result),
            Err(error) if error.code == ErrorCode::Cancelled => {
                RunOutcome::CancelledBeforeStart
            }
            Err(error) => RunOutcome::Failed(error),
        }
    }
}

fn needs_workspace_identity(target: &ContextTarget, reset_file: bool) -> bool {
    // A commit row's menu includes Reset Branch, whose Hard mode rewrites the
    // worktree; capture the bounded affected state before the menu so a later
    // hard reset can refuse a post-consent edit. Stash/uncommitted rows cover
    // stash, hard reset and clean. A reset-file request binds one file instead.
    reset_file
        || matches!(
            target.target,
            crate::app_state::RowTarget::Commit { .. }
                | crate::app_state::RowTarget::Stash { .. }
                | crate::app_state::RowTarget::Uncommitted
        )
}

fn discover_root(
    runner: &Runner,
    discovery: &treering_core::git::DiscoveryEnv,
    path: &Path,
) -> Result<PathBuf, AppError> {
    let budget = Budget::with_duration(Duration::from_secs(10));
    let git = discover_git(runner, discovery, &budget)?;
    let repo = discover_repo(runner, &git, path, &budget)?;
    Ok(repo.root)
}

/// Open exactly one selected root through the private project store. This is
/// the same core path the desktop application uses; no repo is opened twice per preview.
fn open_selected(service: &Arc<Service>, root: &Path) -> Result<(String, String), AppError> {
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        AddProjectResult::Added { project_id, .. } => project_id,
        AddProjectResult::Cancelled {} => {
            return Err(AppError::new("", ErrorCode::Cancelled, "选择已取消", false));
        }
    };
    let project = {
        let lease = service.begin_project_operation()?;
        let list = service.list_projects(&lease, None)?;
        list.list
            .projects
            .into_iter()
            .find(|project| project.project_id == project_id)
            .ok_or_else(|| {
                AppError::new("", ErrorCode::StaleSession, "项目未出现在列表", false)
            })?
    };
    let scan = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "prepare_scan".into(),
        project_id: project_id.clone(),
        expected_generation: project.scan.generation,
    })?;
    let snapshot = service.refresh_project_tree(scan)?;
    let repository_id = snapshot
        .tree
        .as_ref()
        .and_then(|tree| {
            tree.repositories
                .iter()
                .find(|repository| repository.is_project_root)
        })
        .map(|repository| repository.repository_id.clone())
        .ok_or_else(|| {
            AppError::new("", ErrorCode::RepositoryChanged, "项目根仓库不可用", false)
        })?;
    let opened = service.open_project(&service.begin_open(&project_id, &repository_id)?)?;
    Ok((opened.repo.repo_id, opened.repo.display_path))
}

impl PreparedAction {
    pub(crate) fn cancel(&self, request_id: &str) -> Result<bool, AppError> {
        self.service
            .cancel_action(treering_core::types::CancelActionRequest {
                request_id: "cancel".into(),
                action_request_id: request_id.into(),
            })
            .map(|result| result.cancelled)
    }
}

fn resolve(selected: Option<&str>, intent: &LocalAction) -> Result<Action, AppError> {
    let ref_id = || selected.map(str::to_owned).ok_or_else(stale);
    let wire_target = |target: &LocalTarget| match target {
        LocalTarget::Ref(_) => Ok(ActionTarget::Ref { ref_id: ref_id()? }),
        LocalTarget::Commit(oid) => Ok(ActionTarget::Commit { oid: oid.clone() }),
    };
    Ok(match intent {
        LocalAction::CheckoutBranch { .. } => Action::CheckoutBranch {
            ref_id: ref_id()?,
            pull_afterwards: None,
        },
        LocalAction::CheckoutRemoteBranch {
            raw_ref: _,
            branch_name,
        } => Action::CheckoutRemoteBranch {
            ref_id: ref_id()?,
            branch_name: branch_name.clone(),
        },
        LocalAction::CreateBranch {
            target_oid,
            name,
            checkout,
            force,
        } => Action::CreateBranch {
            name: name.clone(),
            target_oid: target_oid.clone(),
            checkout: *checkout,
            force: *force,
        },
        LocalAction::RenameBranch { new_name, .. } => Action::RenameBranch {
            ref_id: ref_id()?,
            new_name: new_name.clone(),
        },
        LocalAction::DeleteBranch { force, .. } => Action::DeleteBranch {
            ref_id: ref_id()?,
            force: *force,
            delete_on_remotes: Vec::new(),
        },
        LocalAction::Merge {
            target,
            no_fast_forward,
            squash,
            no_commit,
        } => Action::Merge {
            target: wire_target(target)?,
            no_fast_forward: *no_fast_forward,
            squash: *squash,
            no_commit: *no_commit,
        },
        LocalAction::Rebase {
            target,
            ignore_date,
        } => Action::Rebase {
            target: wire_target(target)?,
            ignore_date: *ignore_date,
        },
        LocalAction::CheckoutCommit { oid } => Action::CheckoutCommit { oid: oid.clone() },
        LocalAction::CherryPick {
            oid,
            parent_index,
            record_origin,
            no_commit,
        } => Action::CherryPick {
            oid: oid.clone(),
            parent_index: *parent_index,
            record_origin: *record_origin,
            no_commit: *no_commit,
        },
        LocalAction::Revert { oid, parent_index } => Action::Revert {
            oid: oid.clone(),
            parent_index: *parent_index,
        },
        LocalAction::ResetBranch { oid, mode } => Action::ResetBranch {
            oid: oid.clone(),
            mode: *mode,
        },
        LocalAction::AddTag {
            target_oid,
            name,
            tag_type,
            message,
            force,
        } => Action::AddTag {
            name: name.clone(),
            target_oid: target_oid.clone(),
            tag_type: *tag_type,
            message: message.clone(),
            force: *force,
            push_to_remote: None,
            skip_remote_check: false,
        },
        LocalAction::DeleteTag { .. } => Action::DeleteTag {
            ref_id: ref_id()?,
            delete_on_remote: None,
        },
        LocalAction::DropCommit { oid } => Action::DropCommit { oid: oid.clone() },
        LocalAction::StashPush {
            message,
            include_untracked,
        } => Action::StashPush {
            message: message.clone(),
            include_untracked: *include_untracked,
        },
        LocalAction::StashApply {
            stash_id,
            reinstate_index,
        } => Action::StashApply {
            stash_id: stash_id.clone(),
            reinstate_index: *reinstate_index,
        },
        LocalAction::StashPop {
            stash_id,
            reinstate_index,
        } => Action::StashPop {
            stash_id: stash_id.clone(),
            reinstate_index: *reinstate_index,
        },
        LocalAction::StashDrop { stash_id } => Action::StashDrop {
            stash_id: stash_id.clone(),
        },
        LocalAction::StashBranch {
            stash_id,
            branch_name,
        } => Action::StashBranch {
            stash_id: stash_id.clone(),
            branch_name: branch_name.clone(),
        },
        LocalAction::ResetUncommitted { mode } => Action::ResetUncommitted { mode: *mode },
        LocalAction::CleanUntracked { directories } => Action::CleanUntracked {
            directories: *directories,
        },
        LocalAction::ResetFileToRevision {
            details_id,
            file_id,
        } => Action::ResetFileToRevision {
            details_id: details_id.clone(),
            file_id: file_id.clone(),
        },
    })
}

#[cfg(test)]
impl ActionEngine {
    #[allow(dead_code)]
    pub(crate) fn set_before_run_hook(&self, hook: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .hooks
            .before_run
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = hook;
    }

    #[allow(dead_code)]
    pub(crate) fn set_before_admit_hook(
        &self,
        hook: Option<Arc<dyn Fn(&CancelToken) + Send + Sync>>,
    ) {
        *self
            .hooks
            .before_admit
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = hook;
    }
}

#[cfg(test)]
impl PreparedAction {
    /// Bind a reset-file confirmation to the same retained service/query that
    /// produced this authority. Test-only: the production path binds it during
    /// the natural prepare step.
    pub(crate) fn bind_reset_for_test(
        self: &Arc<Self>,
        details_id: &str,
        file_id: &str,
    ) -> Result<Arc<Self>, AppError> {
        let preview = self
            .service
            .preview_file_reset(&self.repo_id, &self.query_id, details_id, file_id)?;
        let workspace = self.service.capture_workspace_identity(
            &self.repo_id,
            &self.query_id,
            Some((details_id, file_id)),
        )?;
        Ok(Arc::new(PreparedAction {
            service: self.service.clone(),
            cleanup: None,
            background: self.background.clone(),
            root: self.root.clone(),
            display_path: self.display_path.clone(),
            repo_id: self.repo_id.clone(),
            query_id: self.query_id.clone(),
            head: self.head.clone(),
            graph: self.graph.clone(),
            target: self.target.clone(),
            target_ref_id: self.target_ref_id.clone(),
            workspace: Some(Arc::new(workspace)),
            reset_file: Some(preview),
        }))
    }
}
