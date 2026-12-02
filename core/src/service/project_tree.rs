//! Project-tree service: single scan owner, generation admission, cancellation
//! and cache publication. Product commands are wired in task 5.
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use crate::{
    git::{
        display_bytes,
        classify_project_root, discover_git_cancellable, executable_domains, selection_environment,
        Budget, DiscoveryEnv, ReadCancellation, RootKind,
    },
    project_tree::{
        allocate_repository_id, candidate_repository_bytes, cached_repository_bytes,
        next_serial, project_info, project_tree, repo_key_of, CachedProject,
        CachedRepository, ProjectTreeStore, ScanCandidate, TreeCache,
        CACHE_BYTES, CANDIDATE_BYTES, DEFAULT_DEPTH, GLOBAL_REPOSITORY_LIMIT, LIST_BYTES,
        SNAPSHOT_BYTES, TREE_BYTES,
    },
    projects::{valid_root, StoreTicket},
    review::repo_key,
    session::{error, ActiveStamp},
    types::project_tree::{
        CancelProjectScanRequest, CancelProjectScanResult, MigrationEntry, MigrationReason,
        MigrationReport, ProjectList, ProjectSnapshot, ProjectStatus, RefreshProjectTreeRequest,
        ScanReason, ScanState, TreeDropSummary, TreeStateChange, UpdateProjectTreeStateRequest,
    },
    types::{AppError, ErrorCode, RepoKey, Warning},
};

use super::{MutationLease, Service};

#[derive(Clone)]
pub(crate) struct TreePaths {
    pub(crate) new_path: PathBuf,
    pub(crate) legacy_path: PathBuf,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum InitState {
    Unbound,
    Idle,
    Running,
    Ready,
    Unavailable,
}

pub(crate) struct RegisterFailure {
    pub(crate) error: AppError,
    pub(crate) committed: bool,
}

pub(crate) struct TreeInner {
    pub(crate) store: Option<ProjectTreeStore>,
    pub(crate) cache: Option<TreeCache>,
    pub(crate) last_drop: Option<TreeDropSummary>,
}

pub(crate) struct ActiveScan {
    pub(crate) owner: u64,
    pub(crate) request_id: String,
    pub(crate) project_id: String,
    pub(crate) generation: u64,
    pub(crate) page_ticket: StoreTicket,
    pub(crate) scan_ticket: StoreTicket,
    pub(crate) cancel: ReadCancellation,
    pub(crate) cancelled: bool,
    /// Set under the scan-slot mutex when candidate publication starts; from
    /// then on cancel_project_scan refuses instead of acknowledging.
    pub(crate) publishing: bool,
}

#[derive(Default)]
pub(crate) struct ScanSlots {
    pub(crate) active: Option<ActiveScan>,
}

static SCAN_OWNERS: AtomicU64 = AtomicU64::new(0);

pub struct TreeScanLease {
    pub(crate) session: Arc<Mutex<crate::session::Session>>,
    pub(crate) scans: Arc<Mutex<ScanSlots>>,
    pub(crate) owner: u64,
    pub(crate) request_id: String,
    pub(crate) project_id: String,
    pub(crate) generation: u64,
    pub(crate) page_ticket: StoreTicket,
    pub(crate) scan_ticket: StoreTicket,
    pub(crate) settings_generation: u64,
    pub(crate) budget: Budget,
    pub(crate) cancel: ReadCancellation,
    pub(crate) max_depth: u8,
    pub(crate) root: PathBuf,
}

pub(crate) struct TreeService {
    pub(crate) paths: Mutex<Option<TreePaths>>,
    pub(crate) init: Mutex<InitState>,
    pub(crate) inner: Mutex<TreeInner>,
    pub(crate) scans: Arc<Mutex<ScanSlots>>,
    pub(crate) commit: Mutex<()>,
    pub(crate) settings_generation: AtomicU64,
    /// Set at bind time, before a writable project store can be opened.
    pub(crate) read_only: std::sync::atomic::AtomicBool,
    #[cfg(debug_assertions)]
    pub(crate) test_budget: Mutex<Option<Duration>>,
    #[cfg(feature = "test-support")]
    pub(crate) before_open: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

pub(crate) struct DepthChangePlan {
    settings_generation: u64,
    revision: u64,
    projects: Vec<(String, u64)>,
}

impl TreeService {
    pub(crate) fn new() -> Self {
        Self {
            paths: Mutex::new(None),
            #[cfg(feature = "test-support")]
            before_open: Mutex::new(None),
            init: Mutex::new(InitState::Unbound),
            inner: Mutex::new(TreeInner { store: None, cache: None, last_drop: None }),
            scans: Arc::new(Mutex::new(ScanSlots::default())),
            commit: Mutex::new(()),
            settings_generation: AtomicU64::new(0),
            read_only: std::sync::atomic::AtomicBool::new(false),
            #[cfg(debug_assertions)]
            test_budget: Mutex::new(None),
        }
    }

    fn budget(&self) -> Budget {
        #[cfg(debug_assertions)]
        if let Some(duration) = *self.test_budget.lock().unwrap_or_else(|p| p.into_inner()) {
            return Budget::with_duration(duration);
        }
        Budget::rpc()
    }

    /// Prepare every checked generation before a committed depth change. The
    /// caller holds the commit coordinator; returning an error means no file
    /// write may happen for this settings update.
    pub(crate) fn prepare_depth_change(&self) -> Result<Option<DepthChangePlan>, AppError> {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(cache) = inner.cache.as_ref() else { return Ok(None); };
        if cache.projects.is_empty() {
            return Ok(None);
        }
        let settings_generation = next_serial(self.settings_generation.load(Ordering::SeqCst))?;
        let revision = next_serial(cache.revision)?;
        let projects = cache.projects.iter()
            .map(|project| Ok((project.project_id.clone(), next_serial(project.scan.generation)?)))
            .collect::<Result<Vec<_>, AppError>>()?;
        Ok(Some(DepthChangePlan { settings_generation, revision, projects }))
    }

    /// Adopt an already committed depth change: revoke the old scan owner's
    /// publication authority and advance every retained project to unscanned.
    /// The caller holds the commit coordinator, so no remove/alias/reorder can
    /// interleave between the settings commit and this adoption.
    pub(crate) fn apply_depth_change(&self, plan: DepthChangePlan) {
        {
            let scans = self.scans.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = scans.active.as_ref() {
                active.scan_ticket.revoke();
                // The new depth invalidates the in-flight scan's publication
                // authority. Signal its read traversal too, so a browse or
                // writer window can replace it promptly instead of waiting for
                // the full budget to expire.
                active.cancel.cancel();
            }
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(cache) = inner.cache.as_mut() {
            cache.revision = plan.revision;
            for project in &mut cache.projects {
                let Some((_, generation)) = plan.projects.iter().find(|(id, _)| *id == project.project_id) else {
                    continue;
                };
                project.scan.generation = *generation;
                project.scan.state = ScanState::Unscanned;
                project.scan.reason = None;
                project.scan.max_depth = None;
                project.tree_revision = plan.revision;
            }
        }
        self.settings_generation.store(plan.settings_generation, Ordering::SeqCst);
    }
}

struct ScanGuard {
    scans: Arc<Mutex<ScanSlots>>,
    owner: u64,
}

impl Drop for ScanGuard {
    fn drop(&mut self) {
        self.scans.lock().unwrap_or_else(|p| p.into_inner()).clear_if(self.owner);
    }
}

impl ScanSlots {
    pub(crate) fn clear_if(&mut self, owner: u64) {
        if self.active.as_ref().is_some_and(|active| active.owner == owner) {
            self.active = None;
        }
    }
}

struct SnapshotActive {
    root: Option<PathBuf>,
    repo_id: Option<String>,
    stamp: ActiveStamp,
}

fn storage_error() -> AppError {
    AppError::new("", ErrorCode::StorageFailed, "项目树存储不可用。", true)
}

fn not_configured() -> AppError {
    error(ErrorCode::NotConfigured, "项目树存储未绑定")
}

fn stale() -> AppError {
    error(ErrorCode::StaleRequest, "项目扫描已过期")
}

fn invalid() -> AppError {
    error(ErrorCode::InvalidRequest, "项目标识无效")
}

fn busy() -> AppError {
    error(ErrorCode::Busy, "已有项目扫描正在进行")
}

fn limit_error() -> AppError {
    AppError::new("", ErrorCode::OutputLimit, "项目树超过上限。", true)
}

fn scan_owner() -> Result<u64, AppError> {
    crate::projects::allocate(&SCAN_OWNERS)
}

fn warning(code: &str, message: &str) -> Warning {
    Warning { code: code.into(), message: message.into() }
}

fn normalize_warnings(warnings: &[Warning]) -> Vec<Warning> {
    let mut result = warnings.iter()
        .filter(|warning| warning.message.len() <= crate::types::DIAGNOSTIC_BYTES)
        .take(crate::types::project_tree::WARNINGS - 1)
        .cloned()
        .collect::<Vec<_>>();
    if warnings.len() > result.len() {
        result.push(warning("treeWarningsTruncated", "扫描警告超过上限，已截断。"));
    }
    result
}

fn initial_status(project: &crate::project_tree::ProjectState) -> crate::types::project_tree::ProjectStatus {
    use crate::types::project_tree::ProjectStatus;
    if project.retained_unavailable {
        return ProjectStatus::Missing;
    }
    match fs::symlink_metadata(&project.root) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => ProjectStatus::Available,
        _ => ProjectStatus::Missing,
    }
}

fn failed_candidate(max_depth: u8, reason: ScanReason, code: &str) -> ScanCandidate {
    ScanCandidate {
        state: ScanState::Failed,
        reason: Some(reason),
        max_depth,
        repositories: Vec::new(),
        pruned: Vec::new(),
        warnings: vec![warning(code, "项目扫描无法开始。")],
        directories: 0,
        entries: 0,
        path_bytes: 0,
        candidate_bytes: 0,
    }
}

fn partial_candidate(max_depth: u8, reason: ScanReason, code: &str) -> ScanCandidate {
    ScanCandidate {
        state: ScanState::Partial,
        reason: Some(reason),
        max_depth,
        repositories: Vec::new(),
        pruned: Vec::new(),
        warnings: vec![warning(code, "项目扫描预算已耗尽。")],
        directories: 0,
        entries: 0,
        path_bytes: 0,
        candidate_bytes: 0,
    }
}

fn expire_candidate(candidate: &mut ScanCandidate) {
    // Drop new leaves, not the confirmed pruning evidence needed to revoke old ones.
    candidate.state = ScanState::Partial;
    candidate.reason = Some(ScanReason::TimeLimit);
    candidate.repositories.clear();
    candidate.warnings.push(warning("treeScanTimeLimit", "项目扫描预算已耗尽。"));
    candidate.warnings = normalize_warnings(&candidate.warnings);
}

fn cancelled_candidate(max_depth: u8) -> ScanCandidate {
    ScanCandidate {
        state: ScanState::Cancelled,
        reason: Some(ScanReason::Cancelled),
        max_depth,
        repositories: Vec::new(),
        pruned: Vec::new(),
        warnings: Vec::new(),
        directories: 0,
        entries: 0,
        path_bytes: 0,
        candidate_bytes: 0,
    }
}

fn wire_limit(error: &serde_json::Error) -> bool {
    error.to_string().contains("too large")
}

fn wire_error(error: serde_json::Error) -> AppError {
    if wire_limit(&error) {
        limit_error()
    } else {
        AppError::new("", ErrorCode::ParseError, "项目树回复无效。", false)
    }
}

fn validate_wire<T: serde::Serialize>(value: &T) -> Result<usize, AppError> {
    serde_json::to_vec(value).map(|bytes| bytes.len()).map_err(wire_error)
}

fn valid_relative(path: &Path, project_root: bool) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    if project_root {
        return bytes == b".";
    }
    !bytes.is_empty()
        && bytes != b"."
        && bytes[0] != b'/'
        && !bytes.contains(&0)
        && !bytes.split(|byte| *byte == b'/').any(|part| part.is_empty() || part == b"." || part == b"..")
}

fn same_repositories(left: &[CachedRepository], right: &[CachedRepository]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| {
        left.repository_id == right.repository_id
            && left.repo.root == right.repo.root
            && left.relative_path == right.relative_path
            && left.project_root == right.project_root
    })
}

struct AdoptFailure(ScanReason);

fn complete_repositories(
    project: &CachedProject,
    stored_order: &[RepoKey],
    candidate: &ScanCandidate,
) -> Result<Vec<CachedRepository>, AdoptFailure> {
    use std::os::unix::ffi::OsStrExt;
    if candidate.repositories.len() > crate::types::project_tree::REPOSITORIES {
        return Err(AdoptFailure(ScanReason::RepositoryLimit));
    }
    let bytes = candidate.repositories.iter()
        .map(|repository| candidate_repository_bytes(&repository.repo, &repository.relative_path))
        .fold(0u64, u64::saturating_add);
    if bytes > CANDIDATE_BYTES || candidate.candidate_bytes > CANDIDATE_BYTES {
        return Err(AdoptFailure(ScanReason::ByteLimit));
    }
    let mut remaining = HashMap::new();
    for repository in &candidate.repositories {
        let root = repository.repo.root.as_os_str().as_bytes();
        if !valid_root(root)
            || !valid_root(repository.repo.git_dir.as_os_str().as_bytes())
            || !valid_root(repository.repo.common_dir.as_os_str().as_bytes())
            || !valid_relative(&repository.relative_path, repository.project_root)
            || repository.project_root != (repository.repo.root == project.root)
            || (!repository.project_root && !repository.repo.root.starts_with(&project.root))
        {
            return Err(AdoptFailure(ScanReason::InvalidMetadata));
        }
        if remaining.insert(repo_key(&repository.repo.root), repository.clone()).is_some() {
            return Err(AdoptFailure(ScanReason::InvalidMetadata));
        }
    }
    // The persistent order is the authority; the in-memory cache may be empty
    // after a restart. Retain still-discovered entries in that order, then
    // append fresh entries by original relative-path bytes.
    let mut ordered = Vec::with_capacity(remaining.len());
    for key in stored_order {
        if let Some(repository) = remaining.remove(key.as_str()) {
            ordered.push(repository);
        }
    }
    let mut fresh = remaining.into_values().collect::<Vec<_>>();
    fresh.sort_unstable_by(|left, right| left.relative_path.as_os_str().as_bytes().cmp(right.relative_path.as_os_str().as_bytes()));
    ordered.extend(fresh);
    let old = project.repositories.iter()
        .map(|repository| (repository.repo.root.as_os_str().as_bytes().to_vec(), repository.repository_id.clone()))
        .collect::<HashMap<_, _>>();
    let mut result = Vec::with_capacity(ordered.len());
    for repository in ordered {
        let repository_id = match old.get(repository.repo.root.as_os_str().as_bytes()) {
            Some(repository_id) => repository_id.clone(),
            None => allocate_repository_id().map_err(|_| AdoptFailure(ScanReason::StorageFailed))?,
        };
        result.push(CachedRepository {
            repository_id,
            repo: repository.repo,
            relative_path: repository.relative_path,
            project_root: repository.project_root,
        });
    }
    Ok(result)
}

impl Service {
    pub fn bind_project_tree_paths(&self, new_path: PathBuf, legacy_path: PathBuf) -> Result<(), AppError> {
        ProjectTreeStore::validate_new_path(&new_path)?;
        let mut paths = self.tree.paths.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = paths.as_ref() {
            if existing.new_path != new_path || existing.legacy_path != legacy_path {
                return Err(error(ErrorCode::InvalidRequest, "项目树存储已绑定"));
            }
            return Ok(());
        }
        *paths = Some(TreePaths { new_path, legacy_path });
        let mut init = self.tree.init.lock().unwrap_or_else(|p| p.into_inner());
        if *init == InitState::Unbound {
            *init = InitState::Idle;
        }
        Ok(())
    }

    pub fn attach_project_tree_paths(&self, new_path: PathBuf, legacy_path: PathBuf) -> Result<(), AppError> {
        self.bind_project_tree_paths(new_path, legacy_path)?;
        let lease = self.begin_project_operation()?;
        self.tree_snapshot(None, &lease).map(|_| ())
    }

    /// Bind the project store for a browse-only window. The store is read
    /// through [`ProjectTreeStore::load_new_read_only`]; scans publish only to
    /// the in-memory cache, and every mutating service method stays unavailable.
    pub fn bind_project_tree_paths_read_only(
        &self,
        new_path: PathBuf,
        legacy_path: PathBuf,
    ) -> Result<(), AppError> {
        ProjectTreeStore::validate_new_path(&new_path)?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        if !self.is_project_tree_read_only() && self.data_dir().is_ok() {
            return Err(error(ErrorCode::InvalidRequest, "Data storage is already bound for writing."));
        }
        let mut paths = self.tree.paths.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = paths.as_ref() {
            if !self.is_project_tree_read_only() || existing.new_path != new_path || existing.legacy_path != legacy_path {
                return Err(error(ErrorCode::InvalidRequest, "项目存储已绑定"));
            }
        } else {
            *paths = Some(TreePaths { new_path, legacy_path });
        }
        self.tree.read_only.store(true, Ordering::SeqCst);
        let mut init = self.tree.init.lock().unwrap_or_else(|p| p.into_inner());
        if *init == InitState::Unbound {
            *init = InitState::Idle;
        }
        Ok(())
    }

    pub fn is_project_tree_read_only(&self) -> bool {
        self.tree.read_only.load(Ordering::SeqCst)
    }

    /// Re-read a list the writer saved after this window bound an empty browse
    /// store, so a browse window picks it up without a restart.
    fn reload_read_only_store_if_missing(&self) -> Result<(), AppError> {
        if !self.is_project_tree_read_only() {
            return Ok(());
        }
        let missing = self
            .tree
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .store
            .is_none();
        if !missing {
            return Ok(());
        }
        let paths = self
            .tree
            .paths
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .ok_or_else(not_configured)?;
        match ProjectTreeStore::load_new_read_only(paths.new_path)? {
            Some(store) => self.adopt_store(store),
            // Still no writer list; keep browsing the empty in-memory list.
            None => Ok(()),
        }
    }

    /// The persisted project whose canonical root equals `path`, without
    /// creating or migrating anything. Used for command-line reselection in a
    /// browse-only window; a new path is never registered here.
    pub fn read_only_project_id(&self, path: &Path) -> Result<Option<String>, AppError> {
        if !self.is_project_tree_read_only() {
            return Err(error(ErrorCode::InvalidRequest, "项目列表不是只读模式"));
        }
        let canonical = fs::canonicalize(path).map_err(|_| {
            AppError::new(
                "",
                ErrorCode::InvalidRequest,
                &format!("Project folder is unavailable: {}", path.display()),
                false,
            )
        })?;
        self.read_only_snapshot(None)?;
        let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(store) = inner.store.as_ref() else {
            return Ok(None);
        };
        Ok(store
            .projects()
            .iter()
            .find(|project| project.root == canonical)
            .map(|project| project.project_id.clone()))
    }

    /// Read the saved project list and one optional in-memory tree. This build
    /// never persists revisions, scan states, expansion or migration.
    pub fn read_only_snapshot(&self, project_id: Option<&str>) -> Result<ProjectSnapshot, AppError> {
        if !self.is_project_tree_read_only() {
            return Err(error(ErrorCode::InvalidRequest, "项目列表不是只读模式"));
        }
        if let Some(project_id) = project_id {
            crate::types::validate_id(project_id, 128).map_err(|_| invalid())?;
        }
        let ticket = StoreTicket::new();
        self.ensure_tree_ready(&ticket)?;
        self.reload_read_only_store_if_missing()?;
        let active = {
            let session = self.lock()?;
            let active = session.active_snapshot()?;
            SnapshotActive {
                root: active.root,
                repo_id: active.repo_id,
                stamp: active.stamp,
            }
        };
        let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let TreeInner { store, cache, last_drop } = &*inner;
        let (Some(store), Some(cache)) = (store.as_ref(), cache.as_ref()) else {
            // The writer owns the lease but has not saved a list yet. There is
            // genuinely nothing to browse; report an empty list, not a storage
            // failure.
            return Ok(ProjectSnapshot {
                list: ProjectList {
                    revision: 0,
                    projects: Vec::new(),
                    active_repo_id: None,
                    active_repo_key: None,
                    active_project_ids: Vec::new(),
                    last_drop: None,
                    migration: MigrationReport {
                        source: crate::types::project_tree::MigrationSource::None,
                        entries: Vec::new(),
                    },
                    warnings: Vec::new(),
                },
                tree: None,
            });
        };
        build_snapshot(cache, store, project_id, &active, cache.revision, None, last_drop.as_ref())
    }

    /// Discover and cache one project without touching the store. The result is
    /// visible only to this browse-only window; a later restart rescans.
    pub fn read_only_scan(&self, project_id: &str, cancel: &ReadCancellation) -> Result<ProjectSnapshot, AppError> {
        if !self.is_project_tree_read_only() {
            return Err(error(ErrorCode::InvalidRequest, "项目列表不是只读模式"));
        }
        crate::types::validate_id(project_id, 128).map_err(|_| invalid())?;
        let ticket = StoreTicket::new();
        self.ensure_tree_ready(&ticket)?;
        self.reload_read_only_store_if_missing()?;
        let (root, generation, max_depth) = {
            let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
            let cache = inner.cache.as_ref().ok_or_else(not_configured)?;
            let project = cache.entry(project_id).ok_or_else(invalid)?;
            (project.root.clone(), project.scan.generation, self.scan_depth())
        };
        let budget = self.tree.budget();
        let candidate = self.scan_root(&root, max_depth, &budget, cancel);
        let active = {
            let session = self.lock()?;
            let active = session.active_snapshot()?;
            SnapshotActive {
                root: active.root,
                repo_id: active.repo_id,
                stamp: active.stamp,
            }
        };
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let TreeInner { store, cache, last_drop } = &mut *inner;
        let store = store.as_ref().ok_or_else(not_configured)?;
        let cache = cache.as_mut().ok_or_else(not_configured)?;
        let index = cache
            .projects
            .iter()
            .position(|project| project.project_id == project_id)
            .ok_or_else(invalid)?;
        if cache.projects[index].scan.generation != generation {
            return Err(stale());
        }
        let candidate = if cancel.is_cancelled() { cancelled_candidate(max_depth) } else { candidate };
        let next_generation = next_serial(generation)?;
        let old = cache.projects[index].clone();
        let mut state = candidate.state;
        let mut reason = candidate.reason;
        let warnings = normalize_warnings(&candidate.warnings);
        let mut repositories = old.repositories.clone();
        let mut status = old.status;
        if state == ScanState::Complete {
            let stored_order = store
                .project(project_id)
                .map_err(|_| stale())?
                .repository_order
                .clone();
            match complete_repositories(&old, &stored_order, &candidate) {
                Ok(found) => {
                    repositories = found;
                    status = ProjectStatus::Available;
                    reason = None;
                }
                Err(AdoptFailure(adopt_reason)) => {
                    state = ScanState::Partial;
                    reason = Some(adopt_reason);
                }
            }
        }
        if state != ScanState::Complete {
            if state == ScanState::Cancelled {
                reason = Some(ScanReason::Cancelled);
            } else {
                if !matches!(state, ScanState::Partial | ScanState::Failed) {
                    state = ScanState::Partial;
                    reason = Some(ScanReason::InvalidMetadata);
                }
                let scan_reason = reason.unwrap_or(ScanReason::InvalidMetadata);
                reason = Some(scan_reason);
                let blocked =
                    scan_reason == ScanReason::LinkedWorktree || scan_reason == ScanReason::ForbiddenRoot;
                if blocked {
                    repositories.clear();
                } else {
                    let revoked = candidate
                        .pruned
                        .iter()
                        .filter(|pruned| {
                            matches!(
                                pruned.reason,
                                ScanReason::LinkedWorktree | ScanReason::ForbiddenRoot
                            )
                        })
                        .map(|pruned| pruned.path.clone())
                        .collect::<Vec<_>>();
                    repositories.retain(|repository| {
                        !revoked.iter().any(|path| {
                            repository.repo.root == *path
                                || repository.repo.root.starts_with(path)
                        })
                    });
                }
                status = if blocked {
                    ProjectStatus::Blocked
                } else {
                    match state {
                        ScanState::Partial => ProjectStatus::Available,
                        ScanState::Failed
                            if matches!(
                                scan_reason,
                                ScanReason::RootUnavailable | ScanReason::PermissionDenied
                            ) =>
                        {
                            ProjectStatus::Missing
                        }
                        _ => old.status,
                    }
                };
            }
        }
        let tree_changed = !same_repositories(&old.repositories, &repositories)
            || old.warnings != warnings;
        let revision = cache.next_revision()?;
        {
            let project = &mut cache.projects[index];
            project.scan.generation = next_generation;
            project.scan.state = state;
            project.scan.reason = reason;
            project.scan.max_depth = Some(max_depth);
            project.scan.cached_count = repositories.len() as u64;
            project.repositories = repositories;
            project.status = status;
            project.warnings = warnings;
        }
        if tree_changed {
            cache.projects[index].tree_revision = revision;
        }
        build_snapshot(
            cache,
            store,
            Some(project_id),
            &active,
            cache.revision,
            None,
            last_drop.as_ref(),
        )
    }

    pub(crate) fn ensure_ready(&self, ticket: &StoreTicket) -> Result<(), AppError> {
        self.ensure_tree_ready(ticket)
    }

    fn ensure_tree_ready(&self, ticket: &StoreTicket) -> Result<(), AppError> {
        let paths = self.tree.paths.lock().unwrap_or_else(|p| p.into_inner())
            .clone().ok_or_else(not_configured)?;
        {
            let mut init = self.tree.init.lock().unwrap_or_else(|p| p.into_inner());
            match *init {
                InitState::Ready => return Ok(()),
                InitState::Running => return Err(busy()),
                _ => *init = InitState::Running,
            }
        }
        let result = self.load_tree(&paths, ticket);
        let mut init = self.tree.init.lock().unwrap_or_else(|p| p.into_inner());
        match result {
            Ok(()) => {
                *init = InitState::Ready;
                Ok(())
            }
            Err(error) => {
                *init = InitState::Unavailable;
                Err(error)
            }
        }
    }

    fn load_tree(&self, paths: &TreePaths, ticket: &StoreTicket) -> Result<(), AppError> {
        if self.tree.read_only.load(Ordering::SeqCst) {
            return match ProjectTreeStore::load_new_read_only(paths.new_path.clone())? {
                Some(store) => self.adopt_store(store),
                // Another window owns the lease but has not saved a list yet.
                // Browse an empty in-memory list; a later read retries the file.
                None => Ok(()),
            };
        }
        match ProjectTreeStore::load_new(paths.new_path.clone())? {
            Some(store) => self.adopt_store(store),
            None => self.initialize_migration(paths, ticket),
        }
    }

    fn adopt_store(&self, store: ProjectTreeStore) -> Result<(), AppError> {
        let projects = store.projects().to_vec();
        let statuses = projects.iter().map(initial_status).collect::<Vec<_>>();
        let cached = projects.iter().zip(statuses)
            .map(|(project, status)| CachedProject::new(project, status, 0))
            .collect::<Vec<_>>();
        let cache = TreeCache::new(cached, 0);
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.store = Some(store);
        inner.cache = Some(cache);
        inner.last_drop = None;
        Ok(())
    }

    fn initialize_migration(&self, paths: &TreePaths, ticket: &StoreTicket) -> Result<(), AppError> {
        let legacy = crate::project_tree::read_legacy_v1(&paths.legacy_path)?;
        let budget = Budget::rpc();
        let cancel = ReadCancellation::new();
        let candidate = crate::project_tree::prepare_migration(legacy, |root| {
            #[cfg(debug_assertions)]
            test_support::checkpoint(test_support::Stage::InitClassify);
            self.classify_migration_root(root, &budget, &cancel)
        })?;
        #[cfg(debug_assertions)]
        test_support::checkpoint(test_support::Stage::InitBeforeCommit);
        match ProjectTreeStore::commit_migration_retained(paths.new_path.clone(), candidate, ticket) {
            Ok(store) => self.adopt_store(store),
            Err((_error, Some(store))) => {
                self.adopt_store(store)?;
                Ok(())
            }
            Err((error, None)) => Err(error),
        }
    }

    fn discovery_environment(&self, root: &Path) -> Result<(PathBuf, DiscoveryEnv), AppError> {
        let environment = DiscoveryEnv {
            path: self.environment.path.clone(),
            excluded: self.environment.excluded.clone(),
        };
        let (canonical, mut environment) = selection_environment(&environment, root)?;
        environment.excluded.extend(executable_domains(&canonical)?);
        Ok((canonical, environment))
    }

    fn classify_migration_root(&self, root: &Path, budget: &Budget, cancel: &ReadCancellation) -> crate::project_tree::MigrationDisposition {
        use crate::project_tree::MigrationDisposition;
        if budget.remaining().is_err() {
            return MigrationDisposition::Unavailable(MigrationReason::Unverified);
        }
        match fs::symlink_metadata(root) {
            Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
            Ok(_) => return MigrationDisposition::Unavailable(MigrationReason::Missing),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return MigrationDisposition::Unavailable(MigrationReason::Missing);
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                return MigrationDisposition::Unavailable(MigrationReason::PermissionDenied);
            }
            Err(_) => return MigrationDisposition::Unavailable(MigrationReason::Unverified),
        }
        let (canonical, environment) = match self.discovery_environment(root) {
            Ok(selection) => selection,
            Err(error) if error.code == ErrorCode::Timeout => {
                return MigrationDisposition::Unavailable(MigrationReason::Unverified);
            }
            Err(error) if error.code == ErrorCode::PermissionDenied => {
                return MigrationDisposition::Unavailable(MigrationReason::PermissionDenied);
            }
            Err(_) => return MigrationDisposition::Unavailable(MigrationReason::Unverified),
        };
        if canonical.as_os_str().as_encoded_bytes() != root.as_os_str().as_encoded_bytes() {
            return MigrationDisposition::Unavailable(MigrationReason::Unverified);
        }
        let git = match discover_git_cancellable(&self.runner, &environment, budget, cancel) {
            Ok(git) => git,
            Err(error) if error.code == ErrorCode::Timeout => {
                return MigrationDisposition::Unavailable(MigrationReason::Unverified);
            }
            Err(_) => return MigrationDisposition::Unavailable(MigrationReason::Unverified),
        };
        let cancel = ReadCancellation::new();
        match classify_project_root(&self.runner, &git, &canonical, budget, &cancel) {
            Ok(RootKind::Folder | RootKind::Repository(_)) => MigrationDisposition::Imported,
            Ok(RootKind::Linked) => MigrationDisposition::Linked,
            Ok(RootKind::Bare | RootKind::Forbidden) => {
                MigrationDisposition::Unavailable(MigrationReason::Unverified)
            }
            Err(error) if error.code == ErrorCode::PermissionDenied => {
                MigrationDisposition::Unavailable(MigrationReason::PermissionDenied)
            }
            Err(_) => MigrationDisposition::Unavailable(MigrationReason::Unverified),
        }
    }

    /// Reconcile the in-memory list shell after a write that may have crossed
    /// rename before returning an error. Leaf caches by root are preserved.
    fn rebuild_cache_from_store(inner: &mut TreeInner) -> bool {
        let TreeInner { store: Some(store), cache: Some(cache), .. } = inner else { return false; };
        use std::os::unix::ffi::OsStrExt;
        let mut previous = std::mem::take(&mut cache.projects)
            .into_iter()
            .map(|project| (project.root.as_os_str().as_bytes().to_vec(), project))
            .collect::<HashMap<_, _>>();
        let mut next = Vec::new();
        let mut changed = false;
        for state in store.projects() {
            let mut project = match previous.remove(state.root.as_os_str().as_bytes()) {
                Some(project) => project,
                None => CachedProject::new(state, initial_status(state), cache.revision),
            };
            if project.project_id != state.project_id {
                project.project_id = state.project_id.clone();
                changed = true;
            }
            next.push(project);
        }
        if next.len() != cache.projects.len() || next.iter().zip(&cache.projects).any(|(a, b)| a.project_id != b.project_id) {
            changed = true;
        }
        cache.projects = next;
        changed
    }

    fn sync_cache_after_committed_error(&self, inner: &mut TreeInner) {
        if Self::rebuild_cache_from_store(inner) {
            if let Some(cache) = inner.cache.as_mut() {
                let _ = cache.next_revision();
            }
        }
    }

    pub(crate) fn register_project(&self, root: PathBuf, ticket: &StoreTicket, budget: Option<&Budget>) -> Result<(String, bool), RegisterFailure> {
        self.ensure_tree_ready(ticket).map_err(|error| RegisterFailure { error, committed: false })?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        // Recheck the shared request budget at the real Store admission point:
        // scheduling delay and lock waits consume the same budget as discovery.
        if let Some(budget) = budget {
            budget.remaining().map_err(|error| RegisterFailure { error, committed: false })?;
        }
        let before_expanded = inner.store.as_ref()
            .and_then(|store| store.projects().iter().find(|project| project.root.as_os_str().as_encoded_bytes() == root.as_os_str().as_encoded_bytes()))
            .map(|project| project.expanded);
        let outcome = inner.store.as_mut().ok_or_else(not_configured).map_err(|error| RegisterFailure { error, committed: false })?.add(root, ticket);
        let (project, added) = match outcome {
            Ok(result) => result,
            Err(error) => {
                let committed = inner.store.as_ref().is_some_and(ProjectTreeStore::last_write_committed);
                if committed { self.sync_cache_after_committed_error(&mut inner); }
                return Err(RegisterFailure { error, committed });
            }
        };
        if added {
            let cache = inner.cache.as_mut().ok_or_else(not_configured).map_err(|error| RegisterFailure { error, committed: false })?;
            if !cache.projects.iter().any(|cached| cached.project_id == project.project_id) {
                let revision = cache.next_revision().map_err(|error| RegisterFailure { error, committed: false })?;
                cache.projects.push(CachedProject::new(&project, initial_status(&project), revision));
            }
        } else if before_expanded == Some(false) && project.expanded {
            inner.cache.as_mut().ok_or_else(not_configured).map_err(|error| RegisterFailure { error, committed: false })?.next_revision().map_err(|error| RegisterFailure { error, committed: false })?;
        }
        Ok((project.project_id, added))
    }

    pub(crate) fn open_tree_binding(&self, ticket: &StoreTicket, project_id: &str, repository_id: &str) -> Result<(PathBuf, PathBuf, crate::git::Repo), AppError> {
        ticket.admit()?;
        self.ensure_tree_ready(ticket)?;
        let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let store = inner.store.as_ref().ok_or_else(not_configured)?;
        let cache = inner.cache.as_ref().ok_or_else(not_configured)?;
        let project = store.project(project_id)?;
        let cached = cache.entry(project_id).ok_or_else(storage_error)?;
        let repository = cached.repositories.iter()
            .find(|repository| repository.repository_id == repository_id)
            .ok_or_else(invalid)?;
        let key = repo_key_of(&repository.repo)?;
        if project.hidden_repositories.contains(&key) {
            return Err(invalid());
        }
        Ok((project.root.clone(), repository.repo.root.clone(), repository.repo.clone()))
    }

    /// Discovery domain for an explicit open: the parent project and the cached
    /// candidate root plus every ancestor marker domain of both. This is called
    /// before the first open Git spawn, so a cached executable from an earlier
    /// bootstrap can never be queried and rejected first.
    pub(crate) fn open_discovery_environment(&self, project_root: &Path, candidate_root: &Path) -> Result<(PathBuf, PathBuf, DiscoveryEnv), AppError> {
        let (parent_canonical, mut environment) = selection_environment(&self.environment, project_root)?;
        let (candidate_canonical, _candidate_environment) = selection_environment(&self.environment, candidate_root)?;
        // Ancestor marker domains of both roots are exclusion hints for discovery.
        environment.excluded.extend(executable_domains(&parent_canonical)?);
        environment.excluded.extend(executable_domains(&candidate_canonical)?);
        Ok((parent_canonical, candidate_canonical, environment))
    }

    pub(crate) fn reorder_tree_projects_inner(&self, lease: &MutationLease, project_id: Option<&str>, order: &[String]) -> Result<ProjectSnapshot, AppError> {
        if let Some(project_id) = project_id { crate::types::validate_id(project_id, 128).map_err(|_| invalid())?; }
        for id in order { crate::types::validate_id(id, 128).map_err(|_| invalid())?; }
        if !Arc::ptr_eq(&self.session, &lease.session) { return Err(stale()); }
        let active = {
            let session = self.lock()?;
            self.check_project_operation(&session, lease)?;
            let active = session.active_snapshot()?;
            SnapshotActive { root: active.root, repo_id: active.repo_id, stamp: active.stamp }
        };
        lease.ticket.admit()?;
        self.ensure_tree_ready(&lease.ticket)?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut committed = false;
        let outcome = (|| -> Result<(), AppError> {
            let TreeInner { store, cache, .. } = &mut *inner;
            let store = store.as_mut().ok_or_else(not_configured)?;
            let cache = cache.as_mut().ok_or_else(not_configured)?;
            match project_id {
                None => {
                    if order.len() != store.projects().len() || order.len() > crate::types::project_tree::PROJECTS {
                        return Err(invalid());
                    }
                    let mut seen = std::collections::HashSet::new();
                    if !order.iter().all(|id| seen.insert(id)) { return Err(invalid()); }
                    let changed = !order.iter().eq(store.projects().iter().map(|project| &project.project_id));
                    if changed {
                        if let Err(error) = store.reorder(order, &lease.ticket) {
                            committed = store.last_write_committed();
                            return Err(error);
                        }
                        let reordered = order.iter().map(|id| cache.entry(id).cloned().ok_or_else(invalid)).collect::<Result<Vec<_>, _>>()?;
                        cache.projects = reordered;
                        cache.next_revision()?;
                    }
                }
                Some(project_id) => {
                    let index = cache.projects.iter().position(|project| project.project_id == project_id).ok_or_else(invalid)?;
                    let old_ids = cache.projects[index].repositories.iter().map(|repository| repository.repository_id.clone()).collect::<Vec<_>>();
                    if order.len() != old_ids.len() || order.len() > crate::types::project_tree::REPOSITORIES {
                        return Err(invalid());
                    }
                    let mut seen = std::collections::HashSet::new();
                    if !order.iter().all(|id| seen.insert(id)) { return Err(invalid()); }
                    let mut repositories = Vec::with_capacity(order.len());
                    let mut keys = Vec::with_capacity(order.len());
                    for id in order {
                        let repository = cache.projects[index].repositories.iter()
                            .find(|repository| &repository.repository_id == id)
                            .ok_or_else(invalid)?;
                        repositories.push(repository.clone());
                        keys.push(repo_key_of(&repository.repo)?);
                    }
                    if old_ids.iter().ne(order.iter()) {
                        if let Err(error) = store.reorder_repositories(project_id, &keys, &lease.ticket) {
                            committed = store.last_write_committed();
                            return Err(error);
                        }
                        let revision = cache.next_revision()?;
                        cache.projects[index].repositories = repositories;
                        cache.projects[index].tree_revision = revision;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            if committed { self.sync_cache_after_committed_error(&mut inner); }
            return Err(error);
        }
        let snapshot = build_snapshot(inner.cache.as_ref().ok_or_else(not_configured)?, inner.store.as_ref().ok_or_else(not_configured)?, project_id, &active, inner.cache.as_ref().unwrap().revision, None, inner.last_drop.as_ref())?;
        drop(inner);
        drop(_commit);
        { let session = self.lock()?; self.check_project_operation(&session, lease)?; session.check_active(&active.stamp)?; }
        Ok(snapshot)
    }

    pub(crate) fn update_tree_state_inner(&self, lease: &MutationLease, request: &UpdateProjectTreeStateRequest) -> Result<ProjectSnapshot, AppError> {
        crate::types::validate_id(&request.project_id, 128).map_err(|_| invalid())?;
        request.change.validate().map_err(|_| invalid())?;
        if !Arc::ptr_eq(&self.session, &lease.session) { return Err(stale()); }
        let active = {
            let session = self.lock()?;
            self.check_project_operation(&session, lease)?;
            let active = session.active_snapshot()?;
            SnapshotActive { root: active.root, repo_id: active.repo_id, stamp: active.stamp }
        };
        lease.ticket.admit()?;
        self.ensure_tree_ready(&lease.ticket)?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut committed = false;
        let outcome = (|| -> Result<(), AppError> {
            let TreeInner { store, cache, .. } = &mut *inner;
            let store = store.as_mut().ok_or_else(not_configured)?;
            let cache = cache.as_mut().ok_or_else(not_configured)?;
            let index = cache.projects.iter().position(|project| project.project_id == request.project_id).ok_or_else(invalid)?;
            match &request.change {
                TreeStateChange::Alias { alias } => {
                    let before = store.project(&request.project_id)?.alias.clone();
                    if let Err(error) = store.update_alias(&request.project_id, alias.clone(), &lease.ticket) {
                        committed = store.last_write_committed();
                        return Err(error);
                    }
                    if before != *alias { cache.next_revision()?; }
                }
                TreeStateChange::Expanded { expanded } => {
                    let before = store.project(&request.project_id)?.expanded;
                    if let Err(error) = store.update_expanded(&request.project_id, *expanded, &lease.ticket) {
                        committed = store.last_write_committed();
                        return Err(error);
                    }
                    if before != *expanded { cache.next_revision()?; }
                }
                TreeStateChange::Hidden { repository_id, hidden } => {
                    let repository = cache.projects[index].repositories.iter()
                        .find(|repository| &repository.repository_id == repository_id)
                        .ok_or_else(invalid)?;
                    let key = repo_key_of(&repository.repo)?;
                    let before = store.project(&request.project_id)?.hidden_repositories.contains(&key);
                    if let Err(error) = store.update_hidden(&request.project_id, &key, *hidden, &lease.ticket) {
                        committed = store.last_write_committed();
                        return Err(error);
                    }
                    if before != *hidden {
                        let revision = cache.next_revision()?;
                        cache.projects[index].tree_revision = revision;
                    }
                }
            }
            Ok(())
        })();
        if let Err(error) = outcome {
            if committed { self.sync_cache_after_committed_error(&mut inner); }
            return Err(error);
        }
        let snapshot = build_snapshot(inner.cache.as_ref().ok_or_else(not_configured)?, inner.store.as_ref().ok_or_else(not_configured)?, Some(&request.project_id), &active, inner.cache.as_ref().unwrap().revision, None, inner.last_drop.as_ref())?;
        drop(inner);
        drop(_commit);
        { let session = self.lock()?; self.check_project_operation(&session, lease)?; session.check_active(&active.stamp)?; }
        Ok(snapshot)
    }

    pub(crate) fn record_drop(&self, mut summary: TreeDropSummary, latest: &crate::projects::DropPublishTicket) -> Result<Option<u64>, AppError> {
        serde_json::to_vec(&summary).map_err(|_| invalid())?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let TreeInner { cache, last_drop, .. } = &mut *inner;
        let cache = cache.as_mut().ok_or_else(not_configured)?;
        if last_drop.as_ref().is_some_and(|drop| drop.drop_id > summary.drop_id) { return Ok(None); }
        let same = last_drop.as_ref().is_some_and(|drop| {
            let mut same = summary.clone();
            same.revision = drop.revision;
            same == *drop
        });
        if !latest.publish(summary.drop_id) { return Ok(None); }
        if same { return Ok(Some(cache.revision)); }
        summary.revision = cache.next_revision()?;
        *last_drop = Some(summary);
        Ok(Some(cache.revision))
    }

    pub(crate) fn names_view(&self, ticket: &StoreTicket) -> Result<(u64, Vec<RepoKey>), AppError> {
        ticket.admit()?;
        self.ensure_tree_ready(ticket)?;
        let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let store = inner.store.as_ref().ok_or_else(not_configured)?;
        let cache = inner.cache.as_ref().ok_or_else(not_configured)?;
        let mut keys = Vec::new();
        for state in store.projects() {
            let project = cache.entry(&state.project_id).ok_or_else(storage_error)?;
            for repository in &project.repositories { keys.push(repo_key_of(&repository.repo)?); }
        }
        keys.sort();
        keys.dedup();
        Ok((cache.revision, keys))
    }

    pub(crate) fn tree_snapshot(&self, project_id: Option<&str>, lease: &MutationLease) -> Result<ProjectSnapshot, AppError> {
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        if let Some(project_id) = project_id {
            crate::types::validate_id(project_id, 128).map_err(|_| invalid())?;
        }
        { let session = self.lock()?; self.check_project_operation(&session, lease)?; }
        self.ensure_tree_ready(&lease.ticket)?;
        let active = {
            let session = self.lock()?;
            self.check_project_operation(&session, lease)?;
            let active = session.active_snapshot()?;
            SnapshotActive { root: active.root, repo_id: active.repo_id, stamp: active.stamp }
        };
        let snapshot = {
            let inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
            let store = inner.store.as_ref().ok_or_else(not_configured)?;
            let cache = inner.cache.as_ref().ok_or_else(not_configured)?;
            build_snapshot(cache, store, project_id, &active, cache.revision, None, inner.last_drop.as_ref())?
        };
        {
            let session = self.lock()?;
            self.check_project_operation(&session, lease)?;
            session.check_active(&active.stamp)?;
        }
        Ok(snapshot)
    }

    pub fn begin_tree_scan(&self, request: &RefreshProjectTreeRequest) -> Result<TreeScanLease, AppError> {
        crate::types::validate_id(&request.request_id, 64).map_err(|_| invalid())?;
        crate::types::validate_id(&request.project_id, 128).map_err(|_| invalid())?;
        let page_ticket = {
            let session = self.lock()?;
            session.live()?;
            Self::git(&session)?;
            if session.action_running() {
                return Err(error(ErrorCode::Busy, "已有写操作正在进行"));
            }
            session.project_operation_ticket()?
        };
        page_ticket.admit()?;
        self.ensure_tree_ready(&page_ticket)?;
        let budget = self.tree.budget();
        let cancel = ReadCancellation::new();
        let scan_ticket = StoreTicket::new();
        let owner = scan_owner()?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        // Depth and its generation are captured under the commit coordinator;
        // a settings save cannot commit between this read and the cache update.
        let max_depth = self.scan_depth();
        let settings_generation = self.tree.settings_generation.load(Ordering::SeqCst);
        let mut scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
        if scans.active.is_some() {
            return Err(busy());
        }
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let cache = inner.cache.as_mut().ok_or_else(not_configured)?;
        let index = cache.projects.iter().position(|project| project.project_id == request.project_id)
            .ok_or_else(invalid)?;
        let generation;
        let root;
        {
            let project = &mut cache.projects[index];
            if project.scan.generation != request.expected_generation {
                return Err(stale());
            }
            generation = next_serial(project.scan.generation)?;
            root = project.root.clone();
            project.scan.generation = generation;
            project.scan.state = ScanState::Scanning;
            project.scan.max_depth = Some(max_depth);
            project.scan.reason = None;
            project.scan.cached_count = project.repositories.len() as u64;
        }
        let revision = cache.next_revision()?;
        cache.projects[index].tree_revision = revision;
        scans.active = Some(ActiveScan {
            owner,
            request_id: request.request_id.clone(),
            project_id: request.project_id.clone(),
            generation,
            page_ticket: page_ticket.clone(),
            scan_ticket: scan_ticket.clone(),
            cancel: cancel.clone(),
            cancelled: false,
            publishing: false,
        });
        Ok(TreeScanLease {
            session: self.session.clone(),
            scans: self.tree.scans.clone(),
            owner,
            request_id: request.request_id.clone(),
            project_id: request.project_id.clone(),
            generation,
            page_ticket,
            scan_ticket,
            settings_generation,
            budget,
            cancel,
            max_depth,
            root,
        })
    }

    fn claim_scan(&self, lease: &TreeScanLease) -> Result<ScanGuard, AppError> {
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        {
            let scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
            if !scans.active.as_ref().is_some_and(|active| {
                active.owner == lease.owner && active.request_id == lease.request_id
            }) {
                return Err(stale());
            }
        }
        Ok(ScanGuard { scans: lease.scans.clone(), owner: lease.owner })
    }

    /// Close the cancellation window before any candidate publication. The
    /// scan-slot mutex serializes this decision with cancel_project_scan: a
    /// cancel either wins and is returned here so the candidate is downgraded,
    /// or loses and is refused. The returned bool means a cancellation was
    /// already accepted. The slot stays owned until the ScanGuard settles.
    fn begin_publish(&self, lease: &TreeScanLease) -> Result<bool, AppError> {
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        let mut scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
        let Some(active) = scans.active.as_mut() else {
            return Err(stale());
        };
        if active.owner != lease.owner || active.request_id != lease.request_id {
            return Err(stale());
        }
        if active.publishing {
            return Err(stale());
        }
        active.publishing = true;
        Ok(active.cancelled)
    }

    fn run_scan(&self, lease: &TreeScanLease) -> ScanCandidate {
        self.scan_root(&lease.root, lease.max_depth, &lease.budget, &lease.cancel)
    }

    /// One discovery pass shared by the writer scan and the browse-only
    /// in-memory scan. No file outside the project is written.
    fn scan_root(&self, root: &Path, max_depth: u8, budget: &Budget, cancel: &ReadCancellation) -> ScanCandidate {
        if cancel.is_cancelled() {
            return cancelled_candidate(max_depth);
        }
        if budget.remaining().is_err() {
            return partial_candidate(max_depth, ScanReason::TimeLimit, "treeScanTimeLimit");
        }
        let (canonical, environment) = match self.discovery_environment(root) {
            Ok(selection) => selection,
            Err(error) => {
                let reason = match error.code {
                    ErrorCode::Timeout => return partial_candidate(max_depth, ScanReason::TimeLimit, "treeScanTimeLimit"),
                    ErrorCode::PermissionDenied => ScanReason::PermissionDenied,
                    _ => ScanReason::RootUnavailable,
                };
                return failed_candidate(max_depth, reason, "treeScanRootUnavailable");
            }
        };
        if canonical.as_os_str().as_encoded_bytes() != root.as_os_str().as_encoded_bytes() {
            return failed_candidate(max_depth, ScanReason::RootUnavailable, "treeScanRootUnavailable");
        }
        let git = match discover_git_cancellable(&self.runner, &environment, budget, cancel) {
            Ok(git) => git,
            Err(error) if error.code == ErrorCode::Cancelled || cancel.is_cancelled() => {
                return cancelled_candidate(max_depth);
            }
            Err(error) => {
                let reason = match error.code {
                    ErrorCode::Timeout => return partial_candidate(max_depth, ScanReason::TimeLimit, "treeScanTimeLimit"),
                    ErrorCode::PermissionDenied => ScanReason::PermissionDenied,
                    _ => ScanReason::InvalidMetadata,
                };
                return failed_candidate(max_depth, reason, "treeScanInvalidMetadata");
            }
        };
        crate::project_tree::scan_project(
            &self.runner,
            &git,
            root,
            max_depth,
            budget,
            cancel,
        )
    }

    fn capture_active_for_scan(&self, lease: &TreeScanLease) -> Result<SnapshotActive, AppError> {
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        lease.page_ticket.admit()?;
        let session = self.lock()?;
        let active = session.active_snapshot()?;
        Ok(SnapshotActive { root: active.root, repo_id: active.repo_id, stamp: active.stamp })
    }

    fn recheck_active_for_scan(&self, lease: &TreeScanLease, stamp: &ActiveStamp) -> Result<(), AppError> {
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        lease.page_ticket.admit()?;
        let session = self.lock()?;
        session.check_active(stamp)
    }

    pub fn refresh_project_tree(&self, lease: TreeScanLease) -> Result<ProjectSnapshot, AppError> {
        let _guard = self.claim_scan(&lease)?;
        if lease.page_ticket.admit().is_err() || lease.scan_ticket.admit().is_err() {
            return Err(stale());
        }
        if lease.settings_generation != self.tree.settings_generation.load(Ordering::SeqCst) {
            return Err(stale());
        }
        #[cfg(debug_assertions)]
        test_support::checkpoint(test_support::Stage::ScanStarted);
        let candidate = self.run_scan(&lease);
        #[cfg(debug_assertions)]
        test_support::checkpoint(test_support::Stage::BeforePublish);
        self.publish_candidate(&lease, candidate)
    }

    fn publish_candidate(&self, lease: &TreeScanLease, mut candidate: ScanCandidate) -> Result<ProjectSnapshot, AppError> {
        // Publication starts here. Once this barrier is passed, a cancel is
        // refused instead of being acknowledged while the candidate is saved or
        // published. A cancel that won before the barrier downgrades the
        // candidate now, so an accepted cancel never publishes candidate data.
        if self.begin_publish(lease)? {
            candidate = cancelled_candidate(lease.max_depth);
        }
        let active = self.capture_active_for_scan(lease)?;
        let commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        // True publish admission: recheck the original page/scan tickets, the
        // settings generation and the budget after all traversal is complete.
        if lease.page_ticket.admit().is_err() || lease.scan_ticket.admit().is_err() {
            return Err(stale());
        }
        if lease.settings_generation != self.tree.settings_generation.load(Ordering::SeqCst) {
            return Err(stale());
        }
        if candidate.state == ScanState::Complete && lease.budget.remaining().is_err() {
            expire_candidate(&mut candidate);
        }
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        #[cfg(debug_assertions)]
        test_support::checkpoint(test_support::Stage::PublishLocked);
        // A budget expiry may arrive while waiting for the store lock; never
        // publish a complete result in that window.
        if candidate.state == ScanState::Complete && lease.budget.remaining().is_err() {
            expire_candidate(&mut candidate);
        }
        let snapshot = self.apply_candidate(&mut inner, lease, candidate, &active)?;
        drop(inner);
        drop(commit);
        #[cfg(debug_assertions)]
        test_support::checkpoint(test_support::Stage::PublishApplied);
        self.recheck_active_for_scan(lease, &active.stamp)?;
        Ok(snapshot)
    }

    fn apply_candidate(
        &self,
        inner: &mut TreeInner,
        lease: &TreeScanLease,
        mut candidate: ScanCandidate,
        active: &SnapshotActive,
    ) -> Result<ProjectSnapshot, AppError> {
        let TreeInner { store, cache, last_drop } = inner;
        let store = store.as_mut().ok_or_else(not_configured)?;
        let cache = cache.as_mut().ok_or_else(not_configured)?;
        let index = cache.projects.iter().position(|project| project.project_id == lease.project_id)
            .ok_or_else(stale)?;
        if cache.projects[index].scan.generation != lease.generation {
            return Err(stale());
        }

        if candidate.state == ScanState::Cancelled {
            // Explicit cancellation settles the scan, not its candidate tree.
            let revision = cache.next_revision()?;
            let scan = &mut cache.projects[index].scan;
            scan.state = ScanState::Cancelled;
            scan.reason = Some(ScanReason::Cancelled);
            return build_snapshot(cache, store, Some(&lease.project_id), active, revision, None, last_drop.as_ref());
        }

        let old = cache.projects[index].clone();

        if candidate.state == ScanState::Complete {
            let stored_order = store.project(&lease.project_id).map_err(|_| stale())?.repository_order.clone();
            match complete_repositories(&old, &stored_order, &candidate) {
                Ok(repositories) => match self.preflight_complete(cache, store, active, &old, &repositories, &candidate) {
                    Ok((revision, tree_changed)) => {
                        let order = repositories.iter()
                            .map(|repository| repo_key_of(&repository.repo))
                            .collect::<Result<Vec<_>, _>>()?;
                        if order != store.project(&lease.project_id).map_err(|_| stale())?.repository_order {
                            if let Err(error) = store.reorder_repositories_with_tickets(
                                &lease.project_id,
                                &order,
                                &[&lease.page_ticket, &lease.scan_ticket],
                            ) {
                                self.mark_storage_failed(cache, index, lease.max_depth);
                                return Err(error);
                            }
                        }
                        {
                            let project = &mut cache.projects[index];
                            project.repositories = repositories;
                            project.status = crate::types::project_tree::ProjectStatus::Available;
                            project.scan.state = ScanState::Complete;
                            project.scan.reason = None;
                            project.scan.max_depth = Some(lease.max_depth);
                            project.scan.cached_count = project.repositories.len() as u64;
                            project.warnings = normalize_warnings(&candidate.warnings);
                            if tree_changed {
                                project.tree_revision = revision;
                            }
                        }
                        cache.revision = revision;
                        return build_snapshot(cache, store, Some(&lease.project_id), active, cache.revision, None, last_drop.as_ref());
                    }
                    Err(reason) => {
                        candidate.state = ScanState::Partial;
                        candidate.reason = Some(reason);
                        candidate.repositories.clear();
                    }
                },
                Err(failure) => {
                    candidate.state = ScanState::Partial;
                    candidate.reason = Some(failure.0);
                    candidate.repositories.clear();
                }
            }
        }

        if !matches!(candidate.state, ScanState::Partial | ScanState::Failed) {
            candidate.state = ScanState::Partial;
            candidate.reason = Some(ScanReason::InvalidMetadata);
            candidate.repositories.clear();
        }
        let reason = candidate.reason.unwrap_or(ScanReason::InvalidMetadata);
        let blocked = reason == ScanReason::LinkedWorktree || reason == ScanReason::ForbiddenRoot;
        let mut repositories = old.repositories.clone();
        if blocked {
            repositories.clear();
        } else {
            let revoked = candidate.pruned.iter()
                .filter(|pruned| matches!(pruned.reason, ScanReason::LinkedWorktree | ScanReason::ForbiddenRoot))
                .map(|pruned| pruned.path.clone())
                .collect::<Vec<_>>();
            repositories.retain(|repository| !revoked.iter().any(|path| {
                repository.repo.root == *path || repository.repo.root.starts_with(path)
            }));
        }
        let warnings = normalize_warnings(&candidate.warnings);
        let tree_changed = !same_repositories(&old.repositories, &repositories) || old.warnings != warnings;
        let status = if blocked {
            crate::types::project_tree::ProjectStatus::Blocked
        } else {
            match candidate.state {
                ScanState::Partial => crate::types::project_tree::ProjectStatus::Available,
                ScanState::Failed if matches!(reason, ScanReason::RootUnavailable | ScanReason::PermissionDenied) => {
                    crate::types::project_tree::ProjectStatus::Missing
                }
                _ => old.status,
            }
        };
        let revision = cache.next_revision()?;
        {
            let project = &mut cache.projects[index];
            project.repositories = repositories;
            project.status = status;
            project.scan.state = candidate.state;
            project.scan.reason = Some(reason);
            project.scan.max_depth = Some(lease.max_depth);
            project.scan.cached_count = project.repositories.len() as u64;
            project.warnings = warnings;
            if tree_changed {
                project.tree_revision = revision;
            }
        }
        build_snapshot(cache, store, Some(&lease.project_id), active, revision, None, last_drop.as_ref())
    }

    fn preflight_complete(
        &self,
        cache: &TreeCache,
        store: &ProjectTreeStore,
        active: &SnapshotActive,
        old: &CachedProject,
        repositories: &[CachedRepository],
        candidate: &ScanCandidate,
    ) -> Result<(u64, bool), ScanReason> {
        let other_count = cache.repository_total().saturating_sub(old.repositories.len());
        if other_count.saturating_add(repositories.len()) > GLOBAL_REPOSITORY_LIMIT {
            return Err(ScanReason::CacheLimit);
        }
        let old_bytes = old.repositories.iter().map(cached_repository_bytes).fold(0u64, u64::saturating_add);
        let new_bytes = repositories.iter().map(cached_repository_bytes).fold(0u64, u64::saturating_add);
        if cache.cache_bytes().saturating_sub(old_bytes).saturating_add(new_bytes) > CACHE_BYTES {
            return Err(ScanReason::ByteLimit);
        }
        let revision = next_serial(cache.revision).map_err(|_| ScanReason::StorageFailed)?;
        let warnings = normalize_warnings(&candidate.warnings);
        let tree_changed = !same_repositories(&old.repositories, repositories) || old.warnings != warnings;
        let mut temporary = old.clone();
        temporary.repositories = repositories.to_vec();
        temporary.status = crate::types::project_tree::ProjectStatus::Available;
        temporary.scan.state = ScanState::Complete;
        temporary.scan.reason = None;
        temporary.scan.max_depth = Some(candidate.max_depth);
        temporary.scan.cached_count = repositories.len() as u64;
        temporary.warnings = warnings;
        temporary.tree_revision = revision;
        build_snapshot(cache, store, Some(&old.project_id), active, revision, Some((&old.project_id, &temporary)), None)
            .map_err(|error| {
                if error.code == ErrorCode::OutputLimit {
                    ScanReason::ByteLimit
                } else {
                    ScanReason::InvalidMetadata
                }
            })?;
        Ok((revision, tree_changed))
    }

    fn mark_storage_failed(&self, cache: &mut TreeCache, index: usize, max_depth: u8) {
        let revision = cache.next_revision().ok();
        let project = &mut cache.projects[index];
        project.scan.state = ScanState::Failed;
        project.scan.reason = Some(ScanReason::StorageFailed);
        project.scan.max_depth = Some(max_depth);
        project.scan.cached_count = project.repositories.len() as u64;
        project.warnings = vec![warning("treeScanStorageFailed", "扫描结果无法保存。")];
        if let Some(revision) = revision {
            project.tree_revision = revision;
        }
    }

    pub fn cancel_project_scan(&self, request: CancelProjectScanRequest) -> Result<CancelProjectScanResult, AppError> {
        crate::types::validate_id(&request.request_id, 64).map_err(|_| invalid())?;
        crate::types::validate_id(&request.project_id, 128).map_err(|_| invalid())?;
        crate::types::validate_id(&request.scan_request_id, 64).map_err(|_| invalid())?;
        let current = match self.session.lock() {
            Ok(session) => session.project_operation_ticket().ok(),
            Err(_) => None,
        };
        let Some(current) = current else {
            return Ok(CancelProjectScanResult { cancelled: false });
        };
        let mut scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
        let Some(active) = scans.active.as_mut() else {
            return Ok(CancelProjectScanResult { cancelled: false });
        };
        let matched = active.project_id == request.project_id
            && active.request_id == request.scan_request_id
            && active.generation == request.generation
            && !active.publishing
            && active.page_ticket.same_lifecycle(&current)
            && current.admit().is_ok()
            && active.scan_ticket.admit().is_ok();
        if matched {
            active.cancel.cancel();
            active.cancelled = true;
        }
        Ok(CancelProjectScanResult { cancelled: matched })
    }

    pub fn invalidate_project_scans(&self) {
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        {
            let scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = scans.active.as_ref() {
                active.scan_ticket.revoke();
            }
        }
        let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(cache) = inner.cache.as_mut() else { return; };
        if cache.projects.is_empty() {
            return;
        }
        let Ok(revision) = next_serial(cache.revision) else { return; };
        cache.revision = revision;
        for project in &mut cache.projects {
            if let Ok(generation) = next_serial(project.scan.generation) {
                project.scan.generation = generation;
            }
            project.scan.state = ScanState::Unscanned;
            project.scan.reason = None;
            project.scan.max_depth = None;
            project.tree_revision = revision;
        }
    }

    pub(crate) fn remove_tree_project_inner(&self, lease: &MutationLease, project_id: &str) -> Result<ProjectSnapshot, AppError> {
        crate::types::validate_id(project_id, 128).map_err(|_| invalid())?;
        if !Arc::ptr_eq(&self.session, &lease.session) {
            return Err(stale());
        }
        { let session = self.lock()?; self.check_project_operation(&session, lease)?; }
        self.ensure_tree_ready(&lease.ticket)?;
        let commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut removal_error = None;
        let mut revision_error = None;
        let removed = {
            let mut inner = self.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
            lease.ticket.admit()?;
            let TreeInner { store, cache, last_drop: _ } = &mut *inner;
            let store = store.as_mut().ok_or_else(not_configured)?;
            let cache = cache.as_mut().ok_or_else(not_configured)?;
            let removed = match store.remove(project_id, &lease.ticket) {
                Ok(()) => true,
                Err(error) if store.last_write_committed() => {
                    removal_error = Some(error);
                    true
                }
                Err(error) => return Err(error),
            };
            if removed {
                let before = cache.projects.len();
                cache.projects.retain(|project| project.project_id != project_id);
                if cache.projects.len() != before {
                    if let Err(error) = cache.next_revision() {
                        revision_error = Some(error);
                    }
                }
            }
            removed
        };
        // Revoke only after the durable removal actually committed. A failed
        // pre-rename attempt leaves the project (and its live scan owner) intact.
        if removed {
            let scans = self.tree.scans.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(active) = scans.active.as_ref() {
                if active.project_id == project_id {
                    active.scan_ticket.revoke();
                }
            }
        }
        drop(commit);
        if let Some(error) = removal_error {
            return Err(error);
        }
        if let Some(error) = revision_error {
            return Err(error);
        }
        self.tree_snapshot(None, lease)
    }
}

fn build_snapshot(
    cache: &TreeCache,
    store: &ProjectTreeStore,
    project_id: Option<&str>,
    active: &SnapshotActive,
    revision: u64,
    target: Option<(&str, &CachedProject)>,
    last_drop: Option<&TreeDropSummary>,
) -> Result<ProjectSnapshot, AppError> {
    let list = build_list(cache, store, active, revision, target, last_drop)?;
    let tree = if let Some(project_id) = project_id {
        let project = target
            .filter(|(id, _)| *id == project_id)
            .map(|(_, project)| project)
            .or_else(|| cache.entry(project_id))
            .ok_or_else(invalid)?;
        let state = store.project(project_id)?;
        let tree = project_tree(project, &state.hidden_repositories)?;
        if validate_wire(&tree)? > TREE_BYTES as usize {
            return Err(limit_error());
        }
        Some(tree)
    } else {
        None
    };
    let snapshot = ProjectSnapshot { list, tree };
    if validate_wire(&snapshot)? > SNAPSHOT_BYTES as usize {
        return Err(limit_error());
    }
    Ok(snapshot)
}

fn build_list(
    cache: &TreeCache,
    store: &ProjectTreeStore,
    active: &SnapshotActive,
    revision: u64,
    target: Option<(&str, &CachedProject)>,
    last_drop: Option<&TreeDropSummary>,
) -> Result<ProjectList, AppError> {
    let active_key = active.root.as_ref()
        .map(|root| RepoKey::new(&repo_key(root)).map_err(|_| invalid()))
        .transpose()?;
    let mut projects = Vec::new();
    let mut active_project_ids = Vec::new();
    for state in store.projects() {
        let project = target
            .filter(|(id, _)| *id == state.project_id)
            .map(|(_, project)| project)
            .or_else(|| cache.entry(&state.project_id))
            .ok_or_else(storage_error)?;
        let info = project_info(project, state)?;
        if let Some(key) = &active_key {
            let visible = project.repositories.iter().any(|repository| {
                let key_matches = repo_key(&repository.repo.root) == key.as_str();
                key_matches && !state.hidden_repositories.iter().any(|hidden| hidden.as_str() == key.as_str())
            });
            if visible {
                active_project_ids.push(state.project_id.clone());
            }
        }
        projects.push(info);
    }
    let entries = store.migration_entries().iter().map(|record| {
        let (display_path, path_encoding) = display_bytes(record.root.as_os_str().as_encoded_bytes());
        MigrationEntry {
            display_path,
            path_encoding,
            outcome: record.outcome,
            reason: record.reason,
        }
    }).collect::<Vec<_>>();
    let list = ProjectList {
        revision,
        projects,
        active_repo_id: active.repo_id.clone(),
        active_repo_key: active_key,
        active_project_ids,
        last_drop: last_drop.cloned(),
        migration: MigrationReport { source: store.migration_source(), entries },
        warnings: store.warnings().to_vec(),
    };
    if validate_wire(&list)? > LIST_BYTES as usize {
        return Err(limit_error());
    }
    Ok(list)
}

#[cfg(debug_assertions)]
pub mod test_support {
    use super::*;
    use crate::project_tree::{ScanCandidate, ScannedRepository};
    use crate::types::project_tree::ProjectStatus;
    use std::path::Path;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Stage {
        InitClassify,
        InitBeforeCommit,
        ScanStarted,
        BeforePublish,
        PublishLocked,
        PublishApplied,
        DropSelected,
    }

    thread_local! {
        static HOOK: std::cell::RefCell<Option<Box<dyn FnMut(Stage)>>> = std::cell::RefCell::new(None);
    }

    pub struct TestHook;
    impl Drop for TestHook {
        fn drop(&mut self) {
            HOOK.with(|hook| *hook.borrow_mut() = None);
        }
    }

    pub fn install(hook: impl FnMut(Stage) + 'static) -> TestHook {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        TestHook
    }

    pub(crate) fn checkpoint(stage: Stage) {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() {
                hook(stage);
            }
        });
    }

    pub fn set_scan_budget(service: &Service, duration: Option<Duration>) {
        *service.tree.test_budget.lock().unwrap_or_else(|p| p.into_inner()) = duration;
    }

    #[cfg(feature = "test-support")]
    pub fn before_open(service: &Service, hook: impl FnOnce() + Send + 'static) {
        *service.tree.before_open.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn scan_owner(lease: &TreeScanLease) -> u64 {
        lease.owner
    }

    pub fn scan_active(service: &Service, project_id: &str, request_id: &str) -> bool {
        service.tree.scans.lock().unwrap_or_else(|p| p.into_inner())
            .active.as_ref()
            .is_some_and(|active| active.project_id == project_id && active.request_id == request_id)
    }

    pub fn scan_depth(lease: &TreeScanLease) -> u8 {
        lease.max_depth
    }

    pub fn settings_generation(service: &Service) -> u64 {
        service.tree.settings_generation.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn set_settings_generation(service: &Service, value: u64) {
        service.tree.settings_generation.store(value, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn set_project_generation(service: &Service, project_id: &str, value: u64) -> bool {
        let mut inner = service.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let Some(cache) = inner.cache.as_mut() else { return false; };
        let Some(project) = cache.projects.iter_mut().find(|project| project.project_id == project_id) else {
            return false;
        };
        project.scan.generation = value;
        true
    }

    pub fn budget_remaining(lease: &TreeScanLease) -> Option<Duration> {
        lease.budget.remaining().ok()
    }

    pub fn old_finally(service: &Service, owner: u64) {
        service.tree.scans.lock().unwrap_or_else(|p| p.into_inner()).clear_if(owner);
    }

    pub fn locks_available(service: &Service) -> bool {
        service.session.try_lock().is_ok()
            && service.tree.inner.try_lock().is_ok()
            && service.tree.scans.try_lock().is_ok()
            && service.tree.commit.try_lock().is_ok()
    }

    pub fn add_project(service: &Service, root: PathBuf) -> Result<String, AppError> {
        let lease = service.begin_project_operation()?;
        service.ensure_tree_ready(&lease.ticket)?;
        let mut inner = service.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let TreeInner { store, cache, last_drop: _ } = &mut *inner;
        let store = store.as_mut().ok_or_else(not_configured)?;
        let cache = cache.as_mut().ok_or_else(not_configured)?;
        let (project, added) = store.add(root, &lease.ticket)?;
        if added {
            let revision = cache.next_revision()?;
            cache.projects.push(CachedProject::new(&project, initial_status(&project), revision));
        }
        Ok(project.project_id)
    }

    pub fn reorder_repositories(service: &Service, project_id: &str, order: &[RepoKey]) -> Result<(), AppError> {
        let lease = service.begin_project_operation()?;
        service.ensure_tree_ready(&lease.ticket)?;
        let _commit = service.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut inner = service.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.store.as_mut().ok_or_else(not_configured)?.reorder_repositories(project_id, order, &lease.ticket)
    }

    pub fn commit_available(service: &Service) -> bool {
        service.tree.commit.try_lock().is_ok()
    }

    pub fn seed_git(service: &Service, git: crate::git::GitExec) {
        service.session.lock().unwrap_or_else(|p| p.into_inner()).git = Some(git);
    }

    pub fn cached_git(service: &Service) -> Option<crate::git::GitExec> {
        service.session.lock().unwrap_or_else(|p| p.into_inner()).git.clone()
    }

    /// Test-only first phase of Service::invalidate: revoke the page/picker/open
    /// tickets without waiting for the tree coordination lock. Product
    /// invalidation revokes these before scan cleanup for exactly this reason.
    pub fn revoke_session_tickets(service: &Service) {
        service.session.lock().unwrap_or_else(|p| p.into_inner()).invalidate();
    }

    pub fn cache_view(service: &Service, project_id: &str) -> Option<CacheView> {
        let inner = service.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let cache = inner.cache.as_ref()?;
        let project = cache.entry(project_id)?;
        Some(CacheView {
            generation: project.scan.generation,
            state: project.scan.state,
            cached_count: project.scan.cached_count,
            tree_revision: project.tree_revision,
            status: project.status,
            repository_ids: project.repositories.iter().map(|repository| repository.repository_id.clone()).collect(),
            repository_roots: project.repositories.iter().map(|repository| repository.repo.root.clone()).collect(),
            revision: cache.revision,
        })
    }

    pub struct CacheView {
        pub generation: u64,
        pub state: crate::types::project_tree::ScanState,
        pub cached_count: u64,
        pub tree_revision: u64,
        pub status: ProjectStatus,
        pub repository_ids: Vec<String>,
        pub repository_roots: Vec<PathBuf>,
        pub revision: u64,
    }

    pub fn cache_bytes(service: &Service) -> u64 {
        service.tree.inner.lock().unwrap_or_else(|p| p.into_inner())
            .cache.as_ref().map(TreeCache::cache_bytes).unwrap_or(0)
    }

    pub fn active_snapshot(service: &Service) -> Option<(Option<PathBuf>, Option<String>, ActiveStamp)> {
        let session = service.session.lock().unwrap_or_else(|p| p.into_inner());
        let snapshot = session.active_snapshot().ok()?;
        Some((snapshot.root, snapshot.repo_id, snapshot.stamp))
    }

    pub fn set_repository_counter(value: u64) {
        crate::project_tree::set_repository_counter(value);
    }

    pub fn refresh_with_candidate(service: &Service, lease: TreeScanLease, mut candidate: ScanCandidate) -> Result<ProjectSnapshot, AppError> {
        let _guard = service.claim_scan(&lease)?;
        if service.begin_publish(&lease)? {
            candidate = cancelled_candidate(lease.max_depth);
        }
        let active = service.capture_active_for_scan(&lease)?;
        let commit = service.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        if lease.page_ticket.admit().is_err() || lease.scan_ticket.admit().is_err() {
            return Err(stale());
        }
        if lease.settings_generation != service.tree.settings_generation.load(Ordering::SeqCst) {
            return Err(stale());
        }
        let mut inner = service.tree.inner.lock().unwrap_or_else(|p| p.into_inner());
        let snapshot = service.apply_candidate(&mut inner, &lease, candidate, &active)?;
        drop(inner);
        drop(commit);
        service.recheck_active_for_scan(&lease, &active.stamp)?;
        Ok(snapshot)
    }

    pub fn candidate(repositories: Vec<ScannedRepository>) -> ScanCandidate {
        ScanCandidate {
            state: crate::types::project_tree::ScanState::Complete,
            reason: None,
            max_depth: DEFAULT_DEPTH,
            repositories,
            pruned: Vec::new(),
            warnings: Vec::new(),
            directories: 0,
            entries: 0,
            path_bytes: 0,
            candidate_bytes: 0,
        }
    }

    pub fn repository(root: PathBuf, relative: impl AsRef<Path>, project_root: bool) -> ScannedRepository {
        let git_dir = root.join(".git");
        repository_with_metadata(root, git_dir.clone(), git_dir, relative, project_root)
    }

    pub fn repository_with_metadata(
        root: PathBuf,
        git_dir: PathBuf,
        common_dir: PathBuf,
        relative: impl AsRef<Path>,
        project_root: bool,
    ) -> ScannedRepository {
        ScannedRepository {
            repo: crate::git::test_metadata(root, git_dir, common_dir, crate::types::ObjectFormat::Sha1),
            relative_path: relative.as_ref().to_path_buf(),
            project_root,
        }
    }
}
