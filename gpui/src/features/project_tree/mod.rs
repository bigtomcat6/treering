//! Two-level project-folder → repository sidebar.
//!
//! The sidebar owns a [`Service`] only for the existing project-tree,
//! repository-name and settings stores. Mounting the panel does no storage I/O;
//! the user's explicit **Load projects** action binds the desktop backend. The
//! store is TreeRing's own `io.github.bigtomcat6.treering` application-data
//! directory: it is not probed, copied, migrated or written from any other
//! product namespace. Projects, names and scan settings are therefore not
//! synchronized with any other build.
//!
//! The backend takes a nonblocking, lifetime-exclusive writer lock before it
//! binds the store. A second GPUI instance keeps its graph usable but cannot
//! read or write this sidebar store. The native picker is GPUI's asynchronous
//! `prompt_for_paths` for exactly one directory; a core picker lease is held
//! while it is open and the returned `PathBuf` is passed through unchanged.
//!
//! This module is mounted by exactly one registration line in `mounts.rs`.
//! All blocking core work runs through the shared `Jobs`/`JobSlot` path from
//! `AppState`; the GPUI thread only receives finished values and rechecks the
//! live list revision, scan key or tree revision before applying them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::service::{DropAdmission, PickerLease, Service};
use treering_core::types::{
    AddProjectResult, AppError, CancelProjectScanRequest, ErrorCode, GetRepoNamesRequest,
    ProjectInfo, ProjectSnapshot, ProjectStatus, ProjectTree, RefreshProjectTreeRequest, RepoKey,
    RepoName, RepoNamesResult, ScanReason, ScanState,
};
use gpui::{
    AnyView, App, ClickEvent, Context, Entity, ExternalPaths, IntoElement, PathPromptOptions,
    Render, SharedString, Subscription, Window, div, prelude::*, px, rgb,
};

use crate::app_state::AppState;
use crate::jobs::{JobError, JobSlot};

const PANEL_BG: u32 = 0x1e2126;
const ROW_BG: u32 = 0x1a1d21;
const SELECTED_BG: u32 = 0x2b3037;
const TEXT: u32 = 0xe5e7eb;
const DIM: u32 = 0x9ca3af;
const FAINT: u32 = 0x6b7280;
const ACCENT: u32 = 0x60a5fa;
const WARNING: u32 = 0xfbbf24;
const ERROR: u32 = 0xfca5a5;
const SUCCESS: u32 = 0x86efac;
const ROW_HEIGHT: f32 = 24.0;
const NAME_BATCH: usize = 200;
static REQUEST_IDS: AtomicU64 = AtomicU64::new(0);

fn next_request_id(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        REQUEST_IDS.fetch_add(1, Ordering::Relaxed) + 1
    )
}

/// TreeRing's canonical desktop application-data namespace. The find toolbar
/// owns the separate `io.github.bigtomcat6.treering-find` namespace.
const GPUI_APP_ID: &str = "io.github.bigtomcat6.treering";

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

fn private_app_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        home_dir().map(|home| {
            home.join("Library")
                .join("Application Support")
                .join(GPUI_APP_ID)
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| home_dir().map(|home| home.join(".local").join("share")))
            .map(|root| root.join(GPUI_APP_ID))
    }
}

fn storage_in_use() -> AppError {
    AppError::new(
        "",
        ErrorCode::Busy,
        "Project storage is in use by another instance.",
        true,
    )
}

/// One lifetime-exclusive writer lease for a GPUI store. The per-process map
/// also rejects a second store in this process; `File::try_lock` rejects a
/// second process. The graph is independent of this lock.
static PROCESS_WRITER_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct StoreLock {
    process_flag: Arc<AtomicBool>,
    _file: File,
}

impl StoreLock {
    fn acquire(root: &Path) -> Result<Self, AppError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)
            .map_err(|error| {
                AppError::new(
                    "",
                    ErrorCode::StorageFailed,
                    &format!("Project storage directory could not be created: {error}"),
                    true,
                )
            })?;
        let process_flag = PROCESS_WRITER_LOCKS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .entry(root.to_path_buf())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone();
        if process_flag
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(storage_in_use());
        }
        let path = root.join("writer.lock");
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(error) => {
                process_flag.store(false, Ordering::SeqCst);
                return Err(AppError::new(
                    "",
                    ErrorCode::StorageFailed,
                    &format!("Project storage lock could not be opened: {error}"),
                    true,
                ));
            }
        };
        match file.try_lock() {
            Ok(()) => Ok(Self {
                process_flag,
                _file: file,
            }),
            Err(TryLockError::WouldBlock) => {
                process_flag.store(false, Ordering::SeqCst);
                Err(storage_in_use())
            }
            Err(TryLockError::Error(error)) => {
                process_flag.store(false, Ordering::SeqCst);
                Err(AppError::new(
                    "",
                    ErrorCode::StorageFailed,
                    &format!("Project storage could not be locked: {error}"),
                    true,
                ))
            }
        }
    }
}

impl Drop for StoreLock {
    fn drop(&mut self) {
        self.process_flag.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScanKey {
    project_id: String,
    request_id: String,
    generation: u64,
}

#[derive(Debug, Default)]
struct ScanControl {
    phase: Mutex<ScanPhase>,
}

#[derive(Clone, Debug, Default)]
enum ScanPhase {
    #[default]
    Starting,
    CancelQueued,
    Registered(ScanKey),
    Settled,
}

impl ScanControl {
    fn request_cancel(&self) -> ScanPhase {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if matches!(*phase, ScanPhase::Starting) {
            *phase = ScanPhase::CancelQueued;
        }
        phase.clone()
    }

    fn install(&self, key: ScanKey) -> bool {
        let mut phase = self
            .phase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let queued = matches!(*phase, ScanPhase::CancelQueued);
        *phase = ScanPhase::Registered(key);
        queued
    }

    fn settle(&self) {
        *self
            .phase
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = ScanPhase::Settled;
    }
}

#[derive(Clone, Debug)]
struct ScanRequest {
    project_id: String,
    expected_generation: u64,
    request_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tone {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug)]
struct StatusMessage {
    text: String,
    tone: Tone,
}

#[derive(Debug)]
struct ActiveScan {
    key: ScanKey,
    project_name: String,
    control: Arc<ScanControl>,
    cancel_notice: Option<StatusMessage>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum NameStatus {
    Pending,
    Confirmed,
    Unconfirmed,
}

#[derive(Clone, Debug)]
struct NameEntry {
    name: Option<String>,
    status: NameStatus,
}

struct NamesBatch {
    keys: Vec<RepoKey>,
    list_revision: u64,
    retry_epoch: u64,
}

/// The blocking project-tree operations used by the panel. The real
/// implementation is [`CoreBackend`]; tests may substitute a deterministic
/// backend without changing the panel's job/stale-result path.
trait ProjectTreeBackend: Send + Sync {
    fn initialize(&self) -> Result<ProjectSnapshot, AppError>;
    fn snapshot(&self) -> Result<ProjectSnapshot, AppError>;
    fn tree(&self, project_id: &str) -> Result<ProjectSnapshot, AppError>;
    fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError>;
    fn scan(
        &self,
        request: ScanRequest,
        control: Arc<ScanControl>,
    ) -> Result<ProjectSnapshot, AppError>;
    fn cancel(&self, key: &ScanKey) -> Result<bool, AppError>;
    fn names(&self, keys: &[RepoKey]) -> Result<RepoNamesResult, AppError>;
    fn drop_paths(&self, paths: Vec<PathBuf>) -> Result<ProjectSnapshot, AppError>;
}

/// One core picker lease held while the native dialog is open. The dialog can
/// finish after shutdown or after the panel is gone; dropping the lease without
/// consuming it releases the core picker slot.
trait PickLease: Send {
    fn add_selected(&self, path: PathBuf) -> Result<AddProjectResult, AppError>;
    fn cancel_picker(&self) -> Result<AddProjectResult, AppError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoreInit {
    New,
    Bound,
    Ready,
}

struct CoreBackend {
    service: Service,
    data_dir: PathBuf,
    init: Mutex<CoreInit>,
    writer_lock: Mutex<Option<StoreLock>>,
}

impl CoreBackend {
    fn new(data_dir: PathBuf) -> Self {
        let service = Service::new(
            Runner::new(),
            DiscoveryEnv {
                path: std::env::var_os("PATH"),
                excluded: Vec::new(),
            },
        );
        Self {
            service,
            data_dir,
            init: Mutex::new(CoreInit::New),
            writer_lock: Mutex::new(None),
        }
    }

    /// Bind the private store only after the user asks to load it. The writer
    /// lock is acquired before `bind_data_dir` and kept for this backend's
    /// lifetime and any picker lease that outlives it.
    fn ensure_initialized(&self) -> Result<(), AppError> {
        let mut init = self
            .init
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if *init == CoreInit::New {
            let lock = StoreLock::acquire(&self.data_dir)?;
            self.service.bind_data_dir(self.data_dir.clone())?;
            *self
                .writer_lock
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) = Some(lock);
            *init = CoreInit::Bound;
        }
        if *init == CoreInit::Bound {
            self.service.bind_project_tree_paths(
                self.data_dir.join("project-tree.json"),
                self.data_dir.join("projects.json"),
            )?;
            self.service.bootstrap()?;
            *init = CoreInit::Ready;
        }
        Ok(())
    }

    fn snapshot_with(&self, project_id: Option<&str>) -> Result<ProjectSnapshot, AppError> {
        self.ensure_initialized()?;
        let lease = self.service.begin_project_operation()?;
        self.service.list_projects(&lease, project_id)
    }
}

struct CorePickLease {
    lease: Mutex<Option<PickerLease>>,
    backend: Arc<CoreBackend>,
}

impl CorePickLease {
    fn take(&self) -> Result<PickerLease, AppError> {
        self.lease
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
            .ok_or_else(|| {
                AppError::new(
                    "",
                    ErrorCode::StaleRequest,
                    "Picker callback was already consumed.",
                    false,
                )
            })
    }
}

impl PickLease for CorePickLease {
    fn add_selected(&self, path: PathBuf) -> Result<AddProjectResult, AppError> {
        let lease = self.take()?;
        self.backend.service.add_selected(&lease, &path)
    }

    fn cancel_picker(&self) -> Result<AddProjectResult, AppError> {
        let lease = self.take()?;
        self.backend.service.cancel_picker(&lease)
    }
}

impl ProjectTreeBackend for CoreBackend {
    fn initialize(&self) -> Result<ProjectSnapshot, AppError> {
        self.snapshot_with(None)
    }

    fn snapshot(&self) -> Result<ProjectSnapshot, AppError> {
        self.snapshot_with(None)
    }

    fn tree(&self, project_id: &str) -> Result<ProjectSnapshot, AppError> {
        self.snapshot_with(Some(project_id))
    }

    fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError> {
        self.ensure_initialized()?;
        let lease = self.service.begin_picker()?;
        Ok(Box::new(CorePickLease {
            lease: Mutex::new(Some(lease)),
            backend: self,
        }))
    }

    fn scan(
        &self,
        request: ScanRequest,
        control: Arc<ScanControl>,
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_initialized()?;
        let lease = self.service.begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: request.request_id.clone(),
            project_id: request.project_id.clone(),
            expected_generation: request.expected_generation,
        })?;
        let key = ScanKey {
            project_id: request.project_id.clone(),
            request_id: request.request_id.clone(),
            generation: request.expected_generation.saturating_add(1),
        };
        if control.install(key.clone()) {
            let _ = self.cancel(&key);
        }
        self.service.refresh_project_tree(lease)
    }

    fn cancel(&self, key: &ScanKey) -> Result<bool, AppError> {
        Ok(self
            .service
            .cancel_project_scan(CancelProjectScanRequest {
                request_id: next_request_id("pt_cancel"),
                project_id: key.project_id.clone(),
                scan_request_id: key.request_id.clone(),
                generation: key.generation,
            })?
            .cancelled)
    }

    fn names(&self, keys: &[RepoKey]) -> Result<RepoNamesResult, AppError> {
        self.ensure_initialized()?;
        let lease = self.service.begin_project_operation()?;
        self.service.get_repo_names(
            GetRepoNamesRequest {
                request_id: next_request_id("pt_names"),
                repo_keys: Some(keys.to_vec()),
            },
            &lease,
        )
    }

    fn drop_paths(&self, paths: Vec<PathBuf>) -> Result<ProjectSnapshot, AppError> {
        self.ensure_initialized()?;
        let total = paths.len();
        match self.service.arrive_drop(total)? {
            DropAdmission::Work(lease) => {
                self.service.process_drop(lease, paths)?;
            }
            DropAdmission::Publish(lease) => {
                self.service.publish_drop_rejections(lease)?;
            }
            DropAdmission::SummaryQueued => {
                return Err(AppError::new(
                    "",
                    ErrorCode::Busy,
                    "Another drop is already being registered.",
                    true,
                ));
            }
        }
        self.snapshot_with(None)
    }
}

fn path_from_repo_key(key: &RepoKey) -> Option<PathBuf> {
    let text = key.as_str().as_bytes();
    if text.is_empty() || text.len() % 2 != 0 {
        return None;
    }
    let mut bytes = Vec::with_capacity(text.len() / 2);
    for pair in text.chunks_exact(2) {
        let high = match pair[0] {
            b'0'..=b'9' => pair[0] - b'0',
            b'a'..=b'f' => pair[0] - b'a' + 10,
            _ => return None,
        };
        let low = match pair[1] {
            b'0'..=b'9' => pair[1] - b'0',
            b'a'..=b'f' => pair[1] - b'a' + 10,
            _ => return None,
        };
        bytes.push(high * 16 + low);
    }
    if bytes.first() != Some(&b'/') || bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Some(PathBuf::from(OsString::from_vec(bytes)))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn reason_label(reason: Option<ScanReason>) -> &'static str {
    match reason {
        Some(ScanReason::TimeLimit) => "time limit",
        Some(ScanReason::DirectoryLimit) => "directory limit",
        Some(ScanReason::EntryLimit) => "entry limit",
        Some(ScanReason::RepositoryLimit) => "repository limit",
        Some(ScanReason::CacheLimit) => "cache limit",
        Some(ScanReason::ByteLimit) => "byte limit",
        Some(ScanReason::PermissionDenied) => "permission denied",
        Some(ScanReason::InvalidMetadata) => "invalid metadata",
        Some(ScanReason::RootUnavailable) => "root unavailable",
        Some(ScanReason::LinkedWorktree) => "linked worktree",
        Some(ScanReason::ForbiddenRoot) => "forbidden root",
        Some(ScanReason::StorageFailed) => "storage failed",
        Some(ScanReason::Cancelled) => "cancelled",
        None => "unknown",
    }
}

fn scan_label(project: &ProjectInfo) -> String {
    if project.status == ProjectStatus::Missing {
        return "missing".to_string();
    }
    if project.status == ProjectStatus::Blocked {
        return "blocked".to_string();
    }
    match project.scan.state {
        ScanState::Unscanned => {
            if project.scan.cached_count > 0 {
                format!("unscanned ({} cached)", project.scan.cached_count)
            } else {
                "unscanned".to_string()
            }
        }
        ScanState::Scanning => "scanning".to_string(),
        ScanState::Complete => {
            if project.scan.cached_count == 0 {
                "empty".to_string()
            } else {
                format!("{} repos", project.scan.cached_count)
            }
        }
        ScanState::Partial => format!("partial: {}", reason_label(project.scan.reason)),
        ScanState::Failed => format!("failed: {}", reason_label(project.scan.reason)),
        ScanState::Cancelled => "cancelled".to_string(),
    }
}

fn job_error(error: JobError) -> String {
    match error {
        JobError::Spawn(message) => format!("Background worker could not start: {message}"),
        JobError::Disconnected => "Background worker disconnected.".to_string(),
        JobError::Shutdown => "Application is shutting down.".to_string(),
    }
}

/// The sidebar entity. All state here is feature-owned; the graph only sees
/// `AppState::open_repo`/`refresh_graph`.
pub(super) struct ProjectTreePanel {
    app: Entity<AppState>,
    backend: Option<Arc<dyn ProjectTreeBackend>>,
    initialized: bool,
    loading: bool,
    projects: Vec<ProjectInfo>,
    trees: HashMap<String, ProjectTree>,
    names: HashMap<RepoKey, NameEntry>,
    name_inflight: bool,
    notice: Option<StatusMessage>,
    scan_queue: VecDeque<String>,
    active_scan: Option<ActiveScan>,
    expanded: HashMap<String, bool>,
    action_busy: bool,
    add_generation: u64,
    names_retry_epoch: u64,
    list_revision: u64,
    #[cfg(test)]
    pick_override: Option<PathBuf>,
    init_slot: JobSlot,
    refresh_slot: JobSlot,
    tree_slot: JobSlot,
    action_slot: JobSlot,
    scan_slot: JobSlot,
    names_slot: JobSlot,
    _state_observer: Subscription,
}

#[allow(dead_code)] // the test harness includes this module without calling mount
pub(super) fn mount(state: Entity<AppState>, _window: &mut Window, cx: &mut App) -> AnyView {
    let backend = private_app_data_dir()
        .map(|dir| Arc::new(CoreBackend::new(dir)) as Arc<dyn ProjectTreeBackend>);
    let panel = cx.new(|cx| ProjectTreePanel::new(state, backend, cx));
    // Mounting is inert: the user must choose Load projects before the store
    // directory, writer lock or core stores are touched.
    panel.into()
}

impl ProjectTreePanel {
    fn new(
        app: Entity<AppState>,
        backend: Option<Arc<dyn ProjectTreeBackend>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let observer_state = app.clone();
        Self {
            app,
            backend,
            initialized: false,
            loading: false,
            projects: Vec::new(),
            trees: HashMap::new(),
            names: HashMap::new(),
            name_inflight: false,
            notice: None,
            scan_queue: VecDeque::new(),
            active_scan: None,
            expanded: HashMap::new(),
            action_busy: false,
            add_generation: 0,
            names_retry_epoch: 0,
            list_revision: 0,
            #[cfg(test)]
            pick_override: None,
            init_slot: JobSlot::default(),
            refresh_slot: JobSlot::default(),
            tree_slot: JobSlot::default(),
            action_slot: JobSlot::default(),
            scan_slot: JobSlot::default(),
            names_slot: JobSlot::default(),
            _state_observer: cx.observe(&observer_state, |_, _, cx| cx.notify()),
        }
    }

    fn set_notice(&mut self, text: impl Into<String>, tone: Tone, cx: &mut Context<Self>) {
        self.notice = Some(StatusMessage {
            text: text.into(),
            tone,
        });
        cx.notify();
    }

    fn start_initialize(&mut self, cx: &mut Context<Self>) {
        if self.initialized || self.loading {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.set_notice(
                "Project storage is unavailable in this window.",
                Tone::Info,
                cx,
            );
            return;
        };
        self.loading = true;
        self.notice = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.init_slot.start(
            &jobs,
            cx,
            move |_| backend.initialize(),
            |panel, result, cx| panel.finish_initialize(result, cx),
        );
        cx.notify();
    }

    fn finish_initialize(
        &mut self,
        result: Result<Result<ProjectSnapshot, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        match result {
            Ok(Ok(snapshot)) => {
                self.initialized = true;
                self.adopt_snapshot(snapshot, cx);
                self.enqueue_initial_scans(cx);
                self.start_next_names(cx);
            }
            Ok(Err(error)) => self.set_notice(
                format!("Project list unavailable: {}", error.message),
                Tone::Error,
                cx,
            ),
            Err(error) if error == JobError::Shutdown => {}
            Err(error) => self.set_notice(job_error(error), Tone::Error, cx),
        }
    }

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.initialized {
            self.set_notice("Load projects first.", Tone::Info, cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.refresh_slot.start(
            &jobs,
            cx,
            move |_| backend.snapshot(),
            |panel, result, cx| match result {
                Ok(Ok(snapshot)) => {
                    // Leave the live batch alone; an explicit refresh retries failures once.
                    panel
                        .names
                        .retain(|_, entry| entry.status != NameStatus::Unconfirmed);
                    panel.names_retry_epoch = panel.names_retry_epoch.wrapping_add(1);
                    panel.adopt_snapshot(snapshot, cx);
                    panel.enqueue_all_expanded_scans(cx);
                    panel.start_next_names(cx);
                }
                Ok(Err(error)) => panel.set_notice(
                    format!("Project list refresh failed: {}", error.message),
                    Tone::Error,
                    cx,
                ),
                Err(error) if error == JobError::Shutdown => {}
                Err(error) => panel.set_notice(job_error(error), Tone::Error, cx),
            },
        );
        cx.notify();
    }

    fn start_add(&mut self, cx: &mut Context<Self>) {
        if self.action_busy {
            return;
        }
        if !self.initialized {
            self.set_notice("Load projects first.", Tone::Info, cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let lease = match backend.begin_picker() {
            Ok(lease) => lease,
            Err(error) => {
                self.set_notice(
                    format!("Could not start the folder picker: {}", error.message),
                    Tone::Error,
                    cx,
                );
                return;
            }
        };
        self.action_busy = true;
        self.notice = None;
        self.add_generation = self.add_generation.wrapping_add(1);
        let generation = self.add_generation;

        #[cfg(test)]
        if let Some(path) = self.pick_override.take() {
            self.start_add_worker(lease, path, generation, cx);
            cx.notify();
            return;
        }

        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        cx.spawn(async move |this, cx| {
            let prompt = match cx.update(|app| {
                app.prompt_for_paths(PathPromptOptions {
                    files: false,
                    directories: true,
                    multiple: false,
                    prompt: Some(SharedString::from("Add project folder")),
                })
            }) {
                Ok(prompt) => prompt,
                Err(error) => {
                    let _ = lease.cancel_picker();
                    let _ = this.update(cx, |panel, cx| {
                        panel.finish_add_cancel(
                            generation,
                            Some((
                                format!("The folder picker is unavailable: {error}"),
                                Tone::Error,
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            let selected = match prompt.await {
                Ok(Ok(Some(mut paths))) if paths.len() == 1 => paths.pop(),
                Ok(Ok(None)) => None,
                Ok(Ok(Some(_))) => {
                    let _ = lease.cancel_picker();
                    let _ = this.update(cx, |panel, cx| {
                        panel.finish_add_cancel(
                            generation,
                            Some(("Select exactly one folder.".to_string(), Tone::Error)),
                            cx,
                        );
                    });
                    return;
                }
                Ok(Err(error)) => {
                    let _ = lease.cancel_picker();
                    let _ = this.update(cx, |panel, cx| {
                        panel.finish_add_cancel(
                            generation,
                            Some((format!("Folder picker failed: {error}"), Tone::Error)),
                            cx,
                        );
                    });
                    return;
                }
                Err(error) => {
                    let _ = lease.cancel_picker();
                    let _ = this.update(cx, |panel, cx| {
                        panel.finish_add_cancel(
                            generation,
                            Some((
                                format!("Folder picker was interrupted: {error}"),
                                Tone::Error,
                            )),
                            cx,
                        );
                    });
                    return;
                }
            };
            if jobs.is_shutdown() {
                let _ = lease.cancel_picker();
                let _ = this.update(cx, |panel, cx| {
                    panel.finish_add_cancel(
                        generation,
                        Some(("Application is shutting down.".to_string(), Tone::Info)),
                        cx,
                    );
                });
                return;
            }
            let Some(path) = selected else {
                let _ = lease.cancel_picker();
                let _ = this.update(cx, |panel, cx| {
                    panel.finish_add_cancel(generation, None, cx);
                });
                return;
            };
            let mut lease = Some(lease);
            let updated = this.update(cx, |panel, cx| {
                if panel.add_generation != generation || !panel.action_busy {
                    return;
                }
                let Some(lease) = lease.take() else {
                    return;
                };
                panel.start_add_worker(lease, path, generation, cx);
            });
            if updated.is_err() {
                if let Some(lease) = lease.take() {
                    let _ = lease.cancel_picker();
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn start_add_worker(
        &mut self,
        lease: Box<dyn PickLease>,
        path: PathBuf,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        if !self.action_busy || self.add_generation != generation {
            let _ = lease.cancel_picker();
            return;
        }
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.action_slot.start(
            &jobs,
            cx,
            move |_| lease.add_selected(path),
            |panel, result, cx| panel.finish_add(result, cx),
        );
    }

    fn finish_add_cancel(
        &mut self,
        generation: u64,
        notice: Option<(String, Tone)>,
        cx: &mut Context<Self>,
    ) {
        if self.add_generation != generation {
            return;
        }
        self.action_busy = false;
        match notice {
            Some((text, tone)) => self.set_notice(text, tone, cx),
            None => cx.notify(),
        }
    }

    fn finish_add(
        &mut self,
        result: Result<Result<AddProjectResult, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.action_busy = false;
        match result {
            Ok(Ok(AddProjectResult::Cancelled {})) => {}
            Ok(Ok(AddProjectResult::Added {
                project_id,
                existing,
                snapshot,
            })) => {
                self.adopt_snapshot(snapshot, cx);
                self.expanded.insert(project_id.clone(), true);
                self.set_notice(
                    if existing {
                        "Project already added."
                    } else {
                        "Project added."
                    },
                    Tone::Info,
                    cx,
                );
                self.scan_if_needed(&project_id, cx);
                self.start_next_names(cx);
            }
            Ok(Err(error)) => self.set_notice(
                format!("Could not add project: {}", error.message),
                Tone::Error,
                cx,
            ),
            Err(error) if error == JobError::Shutdown => {}
            Err(error) => self.set_notice(job_error(error), Tone::Error, cx),
        }
    }

    fn start_drop(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if self.action_busy || paths.is_empty() {
            return;
        }
        if !self.initialized {
            self.set_notice("Load projects first.", Tone::Info, cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.action_busy = true;
        self.notice = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.action_slot.start(
            &jobs,
            cx,
            move |_| backend.drop_paths(paths),
            |panel, result, cx| match result {
                Ok(Ok(snapshot)) => {
                    panel.action_busy = false;
                    let expanded = snapshot
                        .list
                        .last_drop
                        .as_ref()
                        .map(|drop| drop.expanded_project_ids.clone())
                        .unwrap_or_default();
                    let summary = snapshot.list.last_drop.as_ref().map(|drop| {
                        format!(
                            "Drop registered {} new and {} existing project(s); {} rejected.",
                            drop.added, drop.existing, drop.rejected
                        )
                    });
                    panel.adopt_snapshot(snapshot, cx);
                    for project_id in expanded {
                        panel.expanded.insert(project_id.clone(), true);
                        panel.scan_if_needed(&project_id, cx);
                    }
                    panel.start_next_names(cx);
                    if let Some(summary) = summary {
                        panel.set_notice(summary, Tone::Success, cx);
                    }
                }
                Ok(Err(error)) => {
                    panel.action_busy = false;
                    panel.set_notice(
                        format!("Could not register dropped folder: {}", error.message),
                        Tone::Error,
                        cx,
                    );
                }
                Err(error) if error == JobError::Shutdown => panel.action_busy = false,
                Err(error) => {
                    panel.action_busy = false;
                    let text = job_error(error);
                    panel.set_notice(text, Tone::Error, cx);
                }
            },
        );
        cx.notify();
    }

    fn adopt_snapshot(&mut self, snapshot: ProjectSnapshot, cx: &mut Context<Self>) {
        if snapshot.list.revision < self.list_revision {
            return;
        }
        self.list_revision = snapshot.list.revision;
        self.projects = snapshot.list.projects;
        let live: HashSet<String> = self
            .projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect();
        self.trees.retain(|id, _| live.contains(id));
        for project in &self.projects {
            let Some(tree) = self.trees.get(&project.project_id) else {
                continue;
            };
            if tree.revision != project.tree_revision || tree.generation != project.scan.generation
            {
                self.trees.remove(&project.project_id);
            }
        }
        if let Some(tree) = snapshot.tree {
            self.trees.insert(tree.project_id.clone(), tree);
        }
        cx.notify();
    }

    fn enqueue_initial_scans(&mut self, cx: &mut Context<Self>) {
        let ids = self
            .projects
            .iter()
            .filter(|project| {
                project.expanded
                    && project.status == ProjectStatus::Available
                    && project.scan.state == ScanState::Unscanned
            })
            .map(|project| project.project_id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.enqueue_scan(id, cx);
        }
    }

    fn enqueue_all_expanded_scans(&mut self, cx: &mut Context<Self>) {
        let ids = self
            .projects
            .iter()
            .filter(|project| project.expanded && project.status == ProjectStatus::Available)
            .map(|project| project.project_id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.enqueue_scan(id, cx);
        }
    }

    fn scan_if_needed(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        if project.scan.state == ScanState::Unscanned {
            self.enqueue_scan(project_id.to_string(), cx);
        } else if self.trees.get(project_id).is_none() && project.scan.cached_count > 0 {
            self.ensure_tree(project_id, cx);
        }
    }

    fn ensure_tree(&mut self, project_id: &str, cx: &mut Context<Self>) {
        if self.trees.contains_key(project_id) {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let id = project_id.to_string();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.tree_slot.start(
            &jobs,
            cx,
            {
                let id = id.clone();
                move |_| backend.tree(&id)
            },
            move |panel, result, cx| {
                if let Ok(Ok(snapshot)) = result {
                    panel.adopt_snapshot(snapshot, cx);
                    panel.start_next_names(cx);
                }
            },
        );
    }

    fn enqueue_scan(&mut self, project_id: String, cx: &mut Context<Self>) {
        if self
            .active_scan
            .as_ref()
            .is_some_and(|active| active.key.project_id == project_id)
            || self.scan_queue.contains(&project_id)
        {
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        if project.status != ProjectStatus::Available {
            return;
        }
        self.scan_queue.push_back(project_id);
        self.start_next_scan(cx);
    }

    fn start_next_scan(&mut self, cx: &mut Context<Self>) {
        if self.active_scan.is_some() {
            return;
        }
        loop {
            let Some(project_id) = self.scan_queue.pop_front() else {
                return;
            };
            let Some(project) = self
                .projects
                .iter()
                .find(|project| project.project_id == project_id)
                .cloned()
            else {
                continue;
            };
            if project.status != ProjectStatus::Available {
                continue;
            }
            let Some(backend) = self.backend.clone() else {
                return;
            };
            let key = ScanKey {
                project_id: project_id.clone(),
                request_id: next_request_id("pt_scan"),
                generation: project.scan.generation.saturating_add(1),
            };
            let control = Arc::new(ScanControl::default());
            self.active_scan = Some(ActiveScan {
                key: key.clone(),
                project_name: project
                    .alias
                    .clone()
                    .unwrap_or(project.display_name.clone()),
                control: control.clone(),
                cancel_notice: None,
            });
            let request = ScanRequest {
                project_id: project_id.clone(),
                expected_generation: project.scan.generation,
                request_id: key.request_id.clone(),
            };
            let jobs = self.app.read_with(cx, |state, _| state.jobs());
            let delivery_key = key.clone();
            self.scan_slot.start(
                &jobs,
                cx,
                move |_| {
                    let result = backend.scan(request, control.clone());
                    control.settle();
                    result
                },
                move |panel, result, cx| panel.finish_scan(delivery_key, result, cx),
            );
            cx.notify();
            return;
        }
    }

    fn finish_scan(
        &mut self,
        key: ScanKey,
        result: Result<Result<ProjectSnapshot, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        if self
            .active_scan
            .as_ref()
            .is_none_or(|active| active.key != key)
        {
            return;
        }
        self.active_scan = None;
        self.names_retry_epoch = self.names_retry_epoch.wrapping_add(1);
        match result {
            Ok(Ok(snapshot)) => {
                let cancelled = snapshot
                    .list
                    .projects
                    .iter()
                    .find(|project| project.project_id == key.project_id)
                    .is_some_and(|project| project.scan.state == ScanState::Cancelled);
                self.adopt_snapshot(snapshot, cx);
                if cancelled {
                    self.set_notice("Scan cancelled.", Tone::Info, cx);
                }
            }
            Ok(Err(error)) if error.code == ErrorCode::StaleRequest => {
                self.set_notice(
                    "Project changed during the scan; the list will be reloaded.",
                    Tone::Error,
                    cx,
                );
                self.start_refresh(cx);
            }
            Ok(Err(error)) => self.set_notice(
                format!("Project scan failed: {}", error.message),
                Tone::Error,
                cx,
            ),
            Err(error) if error == JobError::Shutdown => {}
            Err(error) => self.set_notice(job_error(error), Tone::Error, cx),
        }
        self.start_next_scan(cx);
        self.start_next_names(cx);
        cx.notify();
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_scan.as_mut() else {
            return;
        };
        let finishing = "The scan is already finishing; it cannot be cancelled.";
        let (text, tone) = match active.control.request_cancel() {
            ScanPhase::CancelQueued => (
                "Cancel queued; waiting for the scan to start…".into(),
                Tone::Info,
            ),
            ScanPhase::Registered(key) => {
                let Some(backend) = &self.backend else { return };
                match backend.cancel(&key) {
                    Ok(true) => ("Cancelling scan…".into(), Tone::Info),
                    Ok(false) => (finishing.into(), Tone::Info),
                    Err(error) => (
                        format!("Could not cancel the scan: {}", error.message),
                        Tone::Error,
                    ),
                }
            }
            ScanPhase::Settled => (finishing.into(), Tone::Info),
            ScanPhase::Starting => unreachable!("request_cancel latches a starting scan"),
        };
        active.cancel_notice = Some(StatusMessage { text, tone });
        cx.notify();
    }

    fn current_repo_keys(&self) -> HashSet<RepoKey> {
        self.projects
            .iter()
            .filter(|project| self.is_expanded(project))
            .filter_map(|project| self.trees.get(&project.project_id))
            .flat_map(|tree| tree.repositories.iter())
            .filter(|repository| !repository.hidden)
            .map(|repository| repository.repo_key.clone())
            .collect()
    }

    fn start_next_names(&mut self, cx: &mut Context<Self>) {
        if self.name_inflight || self.active_scan.is_some() {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let mut keys: Vec<_> = self
            .current_repo_keys()
            .into_iter()
            .filter(|key| !self.names.contains_key(key))
            .collect();
        if keys.is_empty() {
            return;
        }
        keys.sort();
        keys.truncate(NAME_BATCH);
        for key in &keys {
            self.names.insert(
                key.clone(),
                NameEntry {
                    name: None,
                    status: NameStatus::Pending,
                },
            );
        }
        let batch = NamesBatch {
            keys: keys.clone(),
            list_revision: self.list_revision,
            retry_epoch: self.names_retry_epoch,
        };
        self.name_inflight = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.names_slot.start(
            &jobs,
            cx,
            move |_| backend.names(&keys),
            move |panel, result, cx| panel.finish_names(batch, result, cx),
        );
    }

    fn finish_names(
        &mut self,
        batch: NamesBatch,
        result: Result<Result<RepoNamesResult, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.name_inflight = false;
        let current = self.current_repo_keys();
        let mut keys = batch.keys;
        for key in &keys {
            self.names.remove(key);
        }
        keys.retain(|key| current.contains(key));
        // Retry obsolete reads after inventory work, not failures at the same revision/epoch.
        let inventory_changed = self.active_scan.is_some()
            || batch.list_revision != self.list_revision
            || batch.retry_epoch != self.names_retry_epoch;
        let problem = match result {
            Ok(Ok(result)) if result.project_revision == self.list_revision => {
                if let Some(warning) = result.warnings.first() {
                    Some(if warning.message.is_empty() {
                        warning.code.clone()
                    } else {
                        warning.message.clone()
                    })
                } else {
                    for RepoName { repo_key, name } in result.names {
                        if keys.contains(&repo_key) {
                            self.names.insert(
                                repo_key,
                                NameEntry {
                                    name,
                                    status: NameStatus::Confirmed,
                                },
                            );
                        }
                    }
                    keys.iter()
                        .any(|key| !self.names.contains_key(key))
                        .then(|| "incomplete result".into())
                }
            }
            Ok(Ok(_)) if inventory_changed => None,
            // The changed whitelist can also reject keys removed during a scan.
            Ok(Err(error))
                if inventory_changed
                    && matches!(
                        error.code,
                        ErrorCode::StaleRequest | ErrorCode::InvalidRequest
                    ) =>
            {
                None
            }
            Ok(Ok(_)) => Some("stale inventory".into()),
            Ok(Err(error)) => Some(error.message),
            Err(error) if error == JobError::Shutdown => return,
            Err(error) => Some(job_error(error)),
        };
        if let Some(problem) = problem.filter(|_| !keys.is_empty()) {
            for key in keys {
                self.names.entry(key).or_insert(NameEntry {
                    name: None,
                    status: NameStatus::Unconfirmed,
                });
            }
            self.set_notice(
                format!("Repository names are unconfirmed: {problem}. Refresh to retry."),
                Tone::Error,
                cx,
            );
        }
        self.start_next_names(cx);
        cx.notify();
    }

    fn is_expanded(&self, project: &ProjectInfo) -> bool {
        self.expanded
            .get(&project.project_id)
            .copied()
            .unwrap_or(project.expanded)
    }

    fn toggle_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        let next = !self.is_expanded(project);
        self.expanded.insert(project_id.to_string(), next);
        if next {
            self.scan_if_needed(project_id, cx);
            self.ensure_tree(project_id, cx);
            self.start_next_names(cx);
        }
        cx.notify();
    }

    fn open_repository(&mut self, project_id: &str, repository_id: &str, cx: &mut Context<Self>) {
        let Some(tree) = self.trees.get(project_id) else {
            self.set_notice("Repository list is not loaded yet.", Tone::Info, cx);
            return;
        };
        let Some(repository) = tree
            .repositories
            .iter()
            .find(|repository| repository.repository_id == repository_id)
        else {
            self.set_notice(
                "Repository is no longer in the project tree.",
                Tone::Error,
                cx,
            );
            return;
        };
        if repository.hidden {
            self.set_notice("Hidden repositories cannot be opened.", Tone::Info, cx);
            return;
        }
        let Some(path) = path_from_repo_key(&repository.repo_key) else {
            self.set_notice("Repository root key is invalid.", Tone::Error, cx);
            return;
        };
        let same = self
            .app
            .read_with(cx, |state, _| state.requested_path() == path);
        self.app.update(cx, |state, cx| {
            if same {
                state.refresh_graph(cx);
            } else {
                state.open_repo(path, cx);
            }
        });
        self.notice = None;
        cx.notify();
    }

    /// Effective display name plus an explicit "the latest read failed" flag.
    /// A pending or never-requested name is not an error; it simply keeps the
    /// filesystem source name.
    fn effective_name(&self, display_name: &str, key: &RepoKey) -> (String, bool) {
        match self.names.get(key) {
            Some(entry) if entry.status == NameStatus::Confirmed => (
                entry
                    .name
                    .clone()
                    .unwrap_or_else(|| display_name.to_string()),
                false,
            ),
            Some(entry) => (
                entry
                    .name
                    .clone()
                    .unwrap_or_else(|| display_name.to_string()),
                entry.status == NameStatus::Unconfirmed,
            ),
            None => (display_name.to_string(), false),
        }
    }
}

impl Render for ProjectTreePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .id("treering-project-tree")
            .debug_selector(|| "treering-project-tree".to_string())
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(PANEL_BG))
            .text_color(rgb(TEXT))
            .text_xs()
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.start_drop(paths.paths().to_vec(), cx);
            }));

        let mut controls = div().flex().items_center().gap_1();
        if self.backend.is_some() && !self.initialized {
            controls = controls.child(
                div()
                    .id("pt-load")
                    .debug_selector(|| "treering-project-tree-load".to_string())
                    .px_1()
                    .rounded_sm()
                    .bg(rgb(0x2b3644))
                    .text_color(rgb(ACCENT))
                    .child(if self.loading {
                        "Loading…"
                    } else {
                        "Load projects"
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_initialize(cx))),
            );
        } else if self.backend.is_some() {
            controls = controls
                .child(
                    div()
                        .id("pt-add")
                        .debug_selector(|| "treering-project-tree-add".to_string())
                        .px_1()
                        .rounded_sm()
                        .bg(rgb(0x2b3644))
                        .text_color(rgb(ACCENT))
                        .child(if self.action_busy {
                            "Adding…"
                        } else {
                            "+ Add"
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_add(cx))),
                )
                .child(
                    div()
                        .id("pt-refresh")
                        .debug_selector(|| "treering-project-tree-refresh".to_string())
                        .px_1()
                        .rounded_sm()
                        .text_color(rgb(DIM))
                        .child("Refresh")
                        .on_click(
                            cx.listener(|this, _: &ClickEvent, _, cx| this.start_refresh(cx)),
                        ),
                );
            if self.active_scan.is_some() {
                controls = controls.child(
                    div()
                        .id("pt-cancel")
                        .debug_selector(|| "treering-project-tree-cancel".to_string())
                        .px_1()
                        .rounded_sm()
                        .text_color(rgb(WARNING))
                        .child("Cancel")
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.cancel_scan(cx))),
                );
            }
        }
        root = root.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .h(px(32.0))
                .px_2()
                .border_b_1()
                .border_color(rgb(0x2a2f36))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child("Projects"),
                )
                .child(controls),
        );

        let notice = self
            .active_scan
            .as_ref()
            .and_then(|scan| scan.cancel_notice.as_ref())
            .or(self.notice.as_ref());
        let status = if let Some(notice) = notice {
            Some((notice.text.clone(), notice.tone))
        } else if let Some(active) = &self.active_scan {
            Some((format!("Scanning {}", active.project_name), Tone::Info))
        } else if self.loading {
            Some(("Loading projects…".to_string(), Tone::Info))
        } else {
            None
        };
        if let Some((text, tone)) = status {
            let colour = match tone {
                Tone::Info => DIM,
                Tone::Success => SUCCESS,
                Tone::Error => ERROR,
            };
            root = root.child(
                div()
                    .debug_selector(|| "treering-project-tree-status".to_string())
                    .px_2()
                    .py_1()
                    .text_xs()
                    .text_color(rgb(colour))
                    .child(SharedString::from(text)),
            );
        }

        let mut body = div()
            .id("pt-body")
            .debug_selector(|| "treering-project-tree-body".to_string())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_1();

        if self.backend.is_none() {
            body = body.child(
                div()
                    .px_2()
                    .py_2()
                    .text_color(rgb(DIM))
                    .child("Project storage is unavailable."),
            );
        } else if !self.initialized {
            body = body.child(
                div()
                    .px_2()
                    .py_2()
                    .text_color(rgb(DIM))
                    .child("Project list is not loaded. Choose Load projects."),
            );
        } else if self.projects.is_empty() {
            body = body.child(
                div()
                    .px_2()
                    .py_2()
                    .text_color(rgb(DIM))
                    .child("No projects. Add a folder or drop one here."),
            );
        }

        for project in &self.projects {
            let project_id = project.project_id.clone();
            let expanded = self.is_expanded(project);
            let display_name = project
                .alias
                .clone()
                .unwrap_or(project.display_name.clone());
            let chip = match &self.active_scan {
                Some(active) if active.key.project_id == project_id => "scanning".to_string(),
                _ => scan_label(project),
            };
            let row = div()
                .id(SharedString::from(format!("pt-project-{project_id}")))
                .debug_selector({
                    let id = project_id.clone();
                    move || format!("treering-project-tree-project-{id}")
                })
                .h(px(ROW_HEIGHT))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .bg(rgb(ROW_BG))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.toggle_project(&project_id, cx);
                }))
                .child(if expanded { "▾" } else { "▸" })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(SharedString::from(display_name)),
                )
                .child(div().text_color(rgb(DIM)).child(SharedString::from(chip)));
            body = body.child(row);

            if !expanded {
                continue;
            }
            match self.trees.get(&project.project_id) {
                Some(tree) if !tree.repositories.is_empty() => {
                    for repository in tree.repositories.iter().filter(|node| !node.hidden) {
                        let repository_id = repository.repository_id.clone();
                        let repo_key = repository.repo_key.clone();
                        let display = repository.display_name.clone();
                        let (name, unconfirmed) = self.effective_name(&display, &repo_key);
                        let relative = if repository.is_project_root {
                            "project root".to_string()
                        } else {
                            repository.relative_path.clone()
                        };
                        let current = path_from_repo_key(&repo_key).is_some_and(|path| {
                            self.app
                                .read_with(cx, |state, _| state.requested_path() == path)
                        });
                        let pid = project.project_id.clone();
                        let rid = repository_id.clone();
                        let mut repo_row = div()
                            .id(SharedString::from(format!("pt-repo-{repository_id}")))
                            .debug_selector({
                                let pid = pid.clone();
                                let rid = rid.clone();
                                move || format!("treering-project-tree-repo-{pid}-{rid}")
                            })
                            .h(px(ROW_HEIGHT))
                            .flex()
                            .items_center()
                            .gap_1()
                            .pl(px(28.0))
                            .pr_2()
                            .bg(if current {
                                rgb(SELECTED_BG)
                            } else {
                                rgb(PANEL_BG)
                            })
                            .text_color(if current { rgb(ACCENT) } else { rgb(TEXT) })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.open_repository(&pid, &rid, cx);
                            }))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(SharedString::from(name)),
                            )
                            .child(
                                div()
                                    .max_w(px(90.0))
                                    .truncate()
                                    .text_color(rgb(DIM))
                                    .child(SharedString::from(relative)),
                            );
                        if unconfirmed {
                            repo_row = repo_row.child(
                                div()
                                    .debug_selector({
                                        let rid = repository.repository_id.clone();
                                        move || format!("treering-project-tree-name-unconfirmed-{rid}")
                                    })
                                    .text_color(rgb(WARNING))
                                    .child("name unconfirmed"),
                            );
                        }
                        body = body.child(repo_row);
                    }
                }
                Some(_) => {
                    body = body.child(
                        div()
                            .pl(px(28.0))
                            .py_1()
                            .text_color(rgb(FAINT))
                            .child("No repositories in this range."),
                    );
                }
                None => {
                    let text = if project.scan.state == ScanState::Scanning
                        || self
                            .active_scan
                            .as_ref()
                            .is_some_and(|active| active.key.project_id == project.project_id)
                    {
                        "Scanning…".to_string()
                    } else if project.status == ProjectStatus::Missing {
                        "Project folder is missing or inaccessible.".to_string()
                    } else if project.status == ProjectStatus::Blocked {
                        "Project root is blocked; no cached repositories.".to_string()
                    } else if project.scan.state == ScanState::Partial
                        || project.scan.state == ScanState::Failed
                    {
                        format!("Scan incomplete: {}", reason_label(project.scan.reason))
                    } else if project.scan.state == ScanState::Complete {
                        "No repositories in this range.".to_string()
                    } else if project.scan.state == ScanState::Cancelled {
                        "Scan cancelled; no cached repositories.".to_string()
                    } else if project.scan.cached_count > 0 {
                        "Repository list has not been read yet.".to_string()
                    } else {
                        "Not scanned yet.".to_string()
                    };
                    body = body.child(
                        div()
                            .pl(px(28.0))
                            .py_1()
                            .text_color(rgb(FAINT))
                            .child(SharedString::from(text)),
                    );
                }
            }
        }

        root.child(body)
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;
    use std::time::Duration;

    use crate::app_state::AppState;
    use crate::jobs::Jobs;
    use crate::view::WindowView;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, point, px};

    // Every application-data root below is an explicit temporary directory, and
    // fixture Git runs with HOME/XDG_CONFIG_HOME inside the fixture. No test can
    // read or rewrite the user's real desktop stores.
    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
            let path = base.join(format!(
                "treering-project-tree-{}-{}-{label}",
                std::process::id(),
                NEXT_DIR.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("HOME", dir)
            .env("XDG_CONFIG_HOME", dir.join(".config"))
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
            .output()
            .expect("run fixture git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo(path: &Path) {
        fs::create_dir_all(path).unwrap();
        git(path, &["init", "-q", "-b", "main"]);
        fs::write(path.join("tracked.txt"), b"one\n").unwrap();
        git(path, &["add", "tracked.txt"]);
        git(path, &["commit", "-q", "-m", "one"]);
    }

    fn mount_panel<'a>(
        cx: &'a mut TestAppContext,
        state: Entity<AppState>,
        backend: Arc<dyn ProjectTreeBackend>,
    ) -> (Entity<ProjectTreePanel>, &'a mut VisualTestContext) {
        cx.add_window_view(move |_, cx| ProjectTreePanel::new(state, Some(backend), cx))
    }

    fn load_panel(cx: &mut VisualTestContext, panel: &Entity<ProjectTreePanel>) {
        click(cx, "treering-project-tree-load");
        wait_for(cx, panel, |panel| panel.initialized);
    }

    fn state_for(cx: &mut TestAppContext) -> Entity<AppState> {
        cx.new(|cx| AppState::new("initial".into(), Jobs::default(), cx))
    }

    fn leaked(selector: String) -> &'static str {
        Box::leak(selector.into_boxed_str())
    }

    fn click(cx: &mut VisualTestContext, selector: &'static str) {
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing debug selector {selector}"));
        cx.simulate_click(
            point(
                bounds.origin.x + px(4.0),
                bounds.origin.y + bounds.size.height / 2.0,
            ),
            Modifiers::none(),
        );
        cx.run_until_parked();
    }

    fn wait_for(
        cx: &mut VisualTestContext,
        panel: &Entity<ProjectTreePanel>,
        mut predicate: impl FnMut(&ProjectTreePanel) -> bool,
    ) {
        for _ in 0..6000 {
            if panel.read_with(cx, |panel, _| predicate(panel)) {
                return;
            }
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        let dump = panel.read_with(cx, |panel, _| {
            format!(
                "initialized={} loading={} action_busy={} projects={:?} trees={:?} active={:?} notice={:?} scans={:?}",
                panel.initialized,
                panel.loading,
                panel.action_busy,
                panel.projects.iter().map(|project| (
                    project.project_id.clone(),
                    project.status,
                    project.scan.state,
                    project.scan.reason,
                    project.scan.generation,
                    project.scan.max_depth,
                )).collect::<Vec<_>>(),
                panel.trees.keys().collect::<Vec<_>>(),
                panel.active_scan.as_ref().map(|active| active.key.clone()),
                panel.notice,
                panel.projects.iter().map(|project| project.scan.state).collect::<Vec<_>>(),
            )
        });
        panic!("panel condition was not reached: {dump}");
    }

    fn wait_for_state(
        cx: &mut VisualTestContext,
        state: &Entity<AppState>,
        mut predicate: impl FnMut(&AppState) -> bool,
    ) {
        for _ in 0..6000 {
            if state.read_with(cx, |state, _| predicate(state)) {
                return;
            }
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("state condition was not reached");
    }

    fn hex_path(path: &Path) -> String {
        use std::os::unix::ffi::OsStrExt;
        path.as_os_str()
            .as_bytes()
            .iter()
            .flat_map(|byte| {
                let digits = b"0123456789abcdef";
                [
                    digits[(byte >> 4) as usize] as char,
                    digits[(byte & 0x0f) as usize] as char,
                ]
            })
            .collect()
    }

    fn fake_key(path: &Path) -> RepoKey {
        RepoKey::new(&hex_path(path)).unwrap()
    }

    fn scan_info(
        generation: u64,
        state: ScanState,
        cached_count: u64,
        reason: Option<ScanReason>,
    ) -> treering_core::types::ScanInfo {
        treering_core::types::ScanInfo {
            generation,
            state,
            max_depth: Some(3),
            cached_count,
            reason,
        }
    }

    fn project_info(
        id: &str,
        name: &str,
        path: &str,
        expanded: bool,
        tree_revision: u64,
        scan: treering_core::types::ScanInfo,
    ) -> ProjectInfo {
        ProjectInfo {
            project_id: id.to_string(),
            display_name: name.to_string(),
            display_path: path.to_string(),
            path_encoding: treering_core::types::PathEncoding::Utf8,
            alias: None,
            expanded,
            status: ProjectStatus::Available,
            tree_revision,
            scan,
        }
    }

    fn repository_node(
        id: &str,
        key: &RepoKey,
        name: &str,
    ) -> treering_core::types::RepositoryNode {
        treering_core::types::RepositoryNode {
            repository_id: id.to_string(),
            repo_key: key.clone(),
            display_name: name.to_string(),
            display_path: format!("/fixture/{name}"),
            relative_path: ".".to_string(),
            path_encoding: treering_core::types::PathEncoding::Utf8,
            is_project_root: true,
            hidden: false,
        }
    }

    fn snapshot(
        revision: u64,
        projects: Vec<ProjectInfo>,
        tree: Option<ProjectTree>,
    ) -> ProjectSnapshot {
        ProjectSnapshot {
            list: treering_core::types::ProjectList {
                revision,
                projects,
                active_repo_id: None,
                active_repo_key: None,
                active_project_ids: Vec::new(),
                last_drop: None,
                migration: treering_core::types::MigrationReport {
                    source: treering_core::types::MigrationSource::None,
                    entries: Vec::new(),
                },
                warnings: Vec::new(),
            },
            tree,
        }
    }

    struct FakeBackend {
        initial: Mutex<ProjectSnapshot>,
        after_scan: Mutex<ProjectSnapshot>,
        started: Mutex<Option<mpsc::Sender<()>>>,
        release: Mutex<Option<mpsc::Receiver<()>>>,
        cancels: AtomicUsize,
        cancelled: AtomicBool,
        names_calls: AtomicUsize,
        names_error: Option<ErrorCode>,
        names_warning: bool,
        names_retry_confirmed: bool,
    }

    impl FakeBackend {
        fn new(
            initial: ProjectSnapshot,
            after_scan: ProjectSnapshot,
            started: Option<mpsc::Sender<()>>,
            release: Option<mpsc::Receiver<()>>,
            names_error: Option<ErrorCode>,
        ) -> Self {
            Self {
                initial: Mutex::new(initial),
                after_scan: Mutex::new(after_scan),
                started: Mutex::new(started),
                release: Mutex::new(release),
                cancels: AtomicUsize::new(0),
                cancelled: AtomicBool::new(false),
                names_calls: AtomicUsize::new(0),
                names_error,
                names_warning: false,
                names_retry_confirmed: false,
            }
        }

        fn with_names(mut self, warning: bool, retry_confirmed: bool) -> Self {
            self.names_warning = warning;
            self.names_retry_confirmed = retry_confirmed;
            self
        }
    }

    impl ProjectTreeBackend for FakeBackend {
        fn initialize(&self) -> Result<ProjectSnapshot, AppError> {
            Ok(self.initial.lock().unwrap().clone())
        }

        fn snapshot(&self) -> Result<ProjectSnapshot, AppError> {
            Ok(self.initial.lock().unwrap().clone())
        }

        fn tree(&self, _project_id: &str) -> Result<ProjectSnapshot, AppError> {
            Ok(self.initial.lock().unwrap().clone())
        }

        fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError> {
            unimplemented!("fake backend does not pick paths")
        }

        fn scan(
            &self,
            request: ScanRequest,
            control: Arc<ScanControl>,
        ) -> Result<ProjectSnapshot, AppError> {
            let key = ScanKey {
                project_id: request.project_id,
                request_id: request.request_id,
                generation: request.expected_generation + 1,
            };
            if control.install(key.clone()) {
                self.cancel(&key)?;
            }
            if let Some(sender) = self.started.lock().unwrap().take() {
                let _ = sender.send(());
            }
            if let Some(release) = self.release.lock().unwrap().take() {
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
            if self.cancelled.load(Ordering::SeqCst) {
                Ok(self.after_scan.lock().unwrap().clone())
            } else {
                Ok(self.initial.lock().unwrap().clone())
            }
        }

        fn cancel(&self, _key: &ScanKey) -> Result<bool, AppError> {
            self.cancels.fetch_add(1, Ordering::SeqCst);
            self.cancelled.store(true, Ordering::SeqCst);
            Ok(true)
        }

        fn names(&self, keys: &[RepoKey]) -> Result<RepoNamesResult, AppError> {
            let call = self.names_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(code) = self.names_error {
                return Err(AppError::new(
                    "",
                    code,
                    "fixture repository names are unavailable",
                    false,
                ));
            }
            let project_revision = self.initial.lock().unwrap().list.revision;
            if self.names_warning && (call == 0 || !self.names_retry_confirmed) {
                return Ok(RepoNamesResult {
                    project_revision,
                    bindings: Vec::new(),
                    names: keys
                        .iter()
                        .map(|repo_key| RepoName {
                            repo_key: repo_key.clone(),
                            name: None,
                        })
                        .collect(),
                    warnings: vec![treering_core::types::Warning {
                        code: "storeQuarantined".to_string(),
                        message: "fixture names store quarantined".to_string(),
                    }],
                });
            }
            if self.names_retry_confirmed {
                return Ok(RepoNamesResult {
                    project_revision,
                    bindings: Vec::new(),
                    names: keys
                        .iter()
                        .map(|repo_key| RepoName {
                            repo_key: repo_key.clone(),
                            name: Some("Stored".to_string()),
                        })
                        .collect(),
                    warnings: Vec::new(),
                });
            }
            Ok(RepoNamesResult {
                project_revision,
                bindings: Vec::new(),
                names: Vec::new(),
                warnings: Vec::new(),
            })
        }

        fn drop_paths(&self, _paths: Vec<PathBuf>) -> Result<ProjectSnapshot, AppError> {
            unimplemented!("fake backend does not accept drops")
        }
    }

    #[gpui::test]
    fn add_scan_switch_and_duplicate_use_the_real_core_tree(cx: &mut TestAppContext) {
        let temp = TempDir::new("add");
        let project = temp.path.join("project");
        let repo = project.join("repo");
        init_repo(&repo);
        let data = temp.path.join("data");
        fs::create_dir_all(&data).unwrap();

        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state.clone(), backend);
        panel.update(cx, |panel, _| panel.pick_override = Some(project.clone()));
        load_panel(cx, &panel);
        assert!(panel.read_with(cx, |panel, _| panel.projects.is_empty()));

        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
        });
        let (project_id, repository) = panel.read_with(cx, |panel, _| {
            let project = &panel.projects[0];
            let tree = panel
                .trees
                .get(&project.project_id)
                .expect("tree must be read");
            assert_eq!(tree.repositories.len(), 1);
            (project.project_id.clone(), tree.repositories[0].clone())
        });
        assert_eq!(repository.display_name, "repo");
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.projects[0].scan.max_depth),
            Some(3)
        );

        panel.update(cx, |panel, _| panel.pick_override = Some(project.clone()));
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.text.contains("already added"))
        });

        let before = state.read_with(cx, |state, _| state.graph_revision());
        click(
            cx,
            leaked(format!(
                "treering-project-tree-repo-{project_id}-{}",
                repository.repository_id
            )),
        );
        let expected = fs::canonicalize(&repo).unwrap();
        assert_eq!(
            state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
            expected
        );
        assert!(
            state.read_with(cx, |state, _| state.graph_revision()) > before,
            "clicking a leaf must invalidate/reload the graph"
        );
        assert_eq!(panel.read_with(cx, |panel, _| panel.projects.len()), 1);
    }

    #[gpui::test]
    fn project_tree_honors_the_max_depth_setting(cx: &mut TestAppContext) {
        let temp = TempDir::new("depth");
        let project = temp.path.join("project");
        let repo = project.join("nested").join("repo");
        init_repo(&repo);
        let data = temp.path.join("data");
        fs::create_dir_all(&data).unwrap();
        fs::write(
            data.join("settings.json"),
            br#"{"version":1,"settings":{"maxDepthOfRepoSearch":0},"uiState":null}"#,
        )
        .unwrap();

        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        panel.update(cx, |panel, _| panel.pick_override = Some(project.clone()));
        load_panel(cx, &panel);
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        let snapshot = panel.read_with(cx, |panel, _| {
            let project = &panel.projects[0];
            (
                project.scan.max_depth,
                panel
                    .trees
                    .get(&project.project_id)
                    .expect("complete tree")
                    .repositories
                    .len(),
            )
        });
        assert_eq!(snapshot.0, Some(0));
        assert_eq!(
            snapshot.1, 0,
            "depth 0 must not discover the nested repository"
        );
    }

    #[gpui::test]
    fn permission_denied_scan_surfaces_a_partial_reason(cx: &mut TestAppContext) {
        let temp = TempDir::new("permission");
        let project = temp.path.join("project");
        let locked = project.join("locked");
        let repo = locked.join("repo");
        init_repo(&repo);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let data = temp.path.join("data");
        fs::create_dir_all(&data).unwrap();

        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        panel.update(cx, |panel, _| panel.pick_override = Some(project.clone()));
        load_panel(cx, &panel);
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && matches!(
                    panel.projects[0].scan.state,
                    ScanState::Partial | ScanState::Failed
                )
        });
        let project = panel.read_with(cx, |panel, _| panel.projects[0].clone());
        assert_eq!(project.scan.state, ScanState::Partial);
        assert_eq!(project.scan.reason, Some(ScanReason::PermissionDenied));
        assert!(scan_label(&project).contains("permission denied"));
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[gpui::test]
    fn drop_registers_and_scans_without_opening(cx: &mut TestAppContext) {
        let temp = TempDir::new("drop");
        let project = temp.path.join("project");
        init_repo(&project.join("repo"));
        let data = temp.path.join("data");
        fs::create_dir_all(&data).unwrap();

        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state.clone(), backend);
        load_panel(cx, &panel);
        panel.update(cx, |panel, cx| {
            panel.start_drop(vec![project.clone()], cx);
        });
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| {
                let project = &panel.projects[0];
                panel
                    .trees
                    .get(&project.project_id)
                    .expect("tree")
                    .repositories
                    .len()
            }),
            1
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
            PathBuf::from("initial"),
            "Drop must register and scan without opening a repository"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice
                .as_ref()
                .is_some_and(|notice| notice.text.contains("Drop registered"))),
            "the drop summary must be visible"
        );
    }

    #[gpui::test]
    fn cancel_midscan_keeps_the_cancelled_publication(cx: &mut TestAppContext) {
        let project_id = "project_1".to_string();
        let initial = snapshot(
            1,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                0,
                scan_info(0, ScanState::Unscanned, 0, None),
            )],
            None,
        );
        let cancelled = snapshot(
            2,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                2,
                scan_info(1, ScanState::Cancelled, 0, Some(ScanReason::Cancelled)),
            )],
            None,
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fake = Arc::new(FakeBackend::new(
            initial,
            cancelled,
            Some(started_tx),
            Some(release_rx),
            None,
        ));
        let backend: Arc<dyn ProjectTreeBackend> = fake.clone();
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        load_panel(cx, &panel);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the fake scan must start");
        cx.run_until_parked();
        click(cx, "treering-project-tree-cancel");
        assert_eq!(
            fake.cancels.load(Ordering::SeqCst),
            1,
            "the cancel button must call the backend cancel path"
        );
        assert!(
            fake.cancelled.load(Ordering::SeqCst),
            "the fake scan result must depend on the cancel request"
        );
        release_tx.send(()).unwrap();
        wait_for(cx, &panel, |panel| {
            panel.active_scan.is_none() && panel.projects[0].scan.state == ScanState::Cancelled
        });
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice
                .as_ref()
                .is_some_and(|notice| notice.text.contains("cancelled"))),
            "a cancelled scan must be visible"
        );
    }

    #[gpui::test]
    fn cancel_before_scan_admission_is_queued_only_until_settlement(cx: &mut TestAppContext) {
        let initial = snapshot(1, Vec::new(), None);
        let fake = Arc::new(FakeBackend::new(initial.clone(), initial, None, None, None));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake.clone());
        let key = ScanKey {
            project_id: "project_1".into(),
            request_id: "pt_scan_queued".into(),
            generation: 1,
        };
        let control = Arc::new(ScanControl::default());
        panel.update(cx, |panel, cx| {
            panel.initialized = true;
            panel.active_scan = Some(ActiveScan {
                key: key.clone(),
                project_name: "fixture".into(),
                control: control.clone(),
                cancel_notice: None,
            });
            cx.notify();
        });
        cx.run_until_parked();
        click(cx, "treering-project-tree-cancel");
        assert_eq!(
            fake.cancels.load(Ordering::SeqCst),
            0,
            "no core scan key yet"
        );
        assert!(panel.read_with(cx, |panel, _| {
            panel
                .active_scan
                .as_ref()
                .and_then(|scan| scan.cancel_notice.as_ref())
                .is_some_and(|notice| notice.text.contains("queued"))
        }));
        assert!(
            control.install(key.clone()),
            "early cancel must reach the scan worker"
        );

        panel.update(cx, |panel, cx| {
            panel.finish_scan(key, Ok(Ok(snapshot(2, Vec::new(), None))), cx);
        });
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.active_scan.is_none()
            && panel.notice.is_none()));
    }

    #[gpui::test]
    fn picker_worker_keeps_exclusive_writer_after_panel_release(cx: &mut TestAppContext) {
        struct GatedPicker {
            inner: Box<dyn PickLease>,
            started: mpsc::Sender<()>,
            release: mpsc::Receiver<()>,
        }

        impl PickLease for GatedPicker {
            fn add_selected(&self, path: PathBuf) -> Result<AddProjectResult, AppError> {
                self.started.send(()).unwrap();
                self.release.recv_timeout(Duration::from_secs(5)).unwrap();
                self.inner.add_selected(path)
            }

            fn cancel_picker(&self) -> Result<AddProjectResult, AppError> {
                self.inner.cancel_picker()
            }
        }

        let temp = TempDir::new("writer-worker");
        let project = temp.path.join("project");
        init_repo(&project);
        let data = temp.path.join("data");
        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().unwrap();
        let (started, wait_started) = mpsc::channel();
        let (release, wait_release) = mpsc::channel();
        let lease = Box::new(GatedPicker {
            inner: first.clone().begin_picker().unwrap(),
            started,
            release: wait_release,
        });
        let state = state_for(cx);
        let jobs = state.read_with(cx, |state, _| state.jobs());
        let panel = cx.new(|cx| ProjectTreePanel::new(state, Some(first), cx));
        panel.update(cx, |panel, cx| {
            panel.action_busy = true;
            panel.start_add_worker(lease, project, 0, cx);
        });
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let weak = panel.downgrade();
        drop(panel);
        cx.update(|_| {});
        assert!(weak.upgrade().is_none(), "worker must outlive the panel");

        let second = CoreBackend::new(data);
        let admission = second.initialize();
        release.send(()).unwrap();
        jobs.join_after_exit();
        assert_eq!(admission.unwrap_err().code, ErrorCode::Busy);
        assert_eq!(second.initialize().unwrap().list.projects.len(), 1);
    }

    #[gpui::test]
    fn old_name_revision_is_not_applied_after_inventory_refresh(cx: &mut TestAppContext) {
        name_completion_racing_scan(cx, false);
    }

    #[gpui::test]
    fn stale_name_error_retries_visible_key_once_after_scan(cx: &mut TestAppContext) {
        name_completion_racing_scan(cx, true);
    }

    fn name_completion_racing_scan(cx: &mut TestAppContext, stale_error: bool) {
        let key = fake_key(Path::new("/fixture/repo"));
        let project_id = "project_1".to_string();
        let current = snapshot(
            3,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                3,
                scan_info(2, ScanState::Complete, 1, None),
            )],
            Some(ProjectTree {
                project_id: project_id.clone(),
                revision: 3,
                generation: 2,
                repositories: vec![repository_node("repository_1", &key, "repo")],
                warnings: Vec::new(),
            }),
        );
        let fake = Arc::new(
            FakeBackend::new(
                current.clone(),
                current.clone(),
                None,
                None,
                stale_error.then_some(ErrorCode::StaleRequest),
            )
            .with_names(false, true),
        );
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake.clone());
        let scan_key = ScanKey {
            project_id,
            request_id: "pt_scan_names".into(),
            generation: 2,
        };
        panel.update(cx, |panel, cx| {
            // Deliver a scan publication before the earlier names worker's result.
            panel.initialized = true;
            panel.list_revision = 1;
            panel.name_inflight = true;
            panel.names.insert(
                key.clone(),
                NameEntry {
                    name: None,
                    status: NameStatus::Pending,
                },
            );
            panel.active_scan = Some(ActiveScan {
                key: scan_key.clone(),
                project_name: "fixture".into(),
                control: Arc::new(ScanControl::default()),
                cancel_notice: None,
            });
            panel.finish_scan(scan_key, Ok(Ok(current)), cx);
            panel.finish_names(
                NamesBatch {
                    keys: vec![key.clone()],
                    list_revision: 1,
                    retry_epoch: 0,
                },
                Ok(if stale_error {
                    Err(AppError::new(
                        "",
                        ErrorCode::StaleRequest,
                        "old inventory",
                        true,
                    ))
                } else {
                    Ok(RepoNamesResult {
                        project_revision: 1,
                        bindings: Vec::new(),
                        names: vec![RepoName {
                            repo_key: key.clone(),
                            name: Some("Outdated".into()),
                        }],
                        warnings: Vec::new(),
                    })
                }),
                cx,
            );
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.effective_name("repo", &key).0),
            "repo"
        );
        wait_for(cx, &panel, |panel| !panel.name_inflight);
        assert_eq!(
            fake.names_calls.load(Ordering::SeqCst),
            1,
            "one retry, even if it fails"
        );
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.effective_name("repo", &key)),
            if stale_error {
                ("repo".into(), true)
            } else {
                ("Stored".into(), false)
            }
        );
    }

    #[gpui::test]
    fn unconfirmed_names_keep_the_filesystem_name_visible(cx: &mut TestAppContext) {
        let project_id = "project_1".to_string();
        let key = fake_key(Path::new("/fixture/repo"));
        let tree = ProjectTree {
            project_id: project_id.clone(),
            revision: 1,
            generation: 1,
            repositories: vec![repository_node("repository_1", &key, "repo")],
            warnings: Vec::new(),
        };
        let initial = snapshot(
            1,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                1,
                scan_info(1, ScanState::Complete, 1, None),
            )],
            Some(tree),
        );
        let backend: Arc<dyn ProjectTreeBackend> = Arc::new(FakeBackend::new(
            initial.clone(),
            initial,
            None,
            None,
            Some(ErrorCode::StorageFailed),
        ));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        load_panel(cx, &panel);
        wait_for(cx, &panel, |panel| {
            panel
                .names
                .get(&key)
                .is_some_and(|entry| entry.status == NameStatus::Unconfirmed)
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.effective_name("repo", &key)),
            ("repo".to_string(), true)
        );
        assert!(
            cx.debug_bounds("treering-project-tree-name-unconfirmed-repository_1")
                .is_some(),
            "the unconfirmed name must stay visibly marked without hiding the source name"
        );
    }

    #[gpui::test]
    fn mounting_is_inert_until_load_projects(cx: &mut TestAppContext) {
        let temp = TempDir::new("lazy");
        let data = temp.path.join("data");
        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);

        assert!(panel.read_with(cx, |panel, _| !panel.initialized));
        assert!(
            !data.exists(),
            "mounting the panel must not create or open the private store"
        );
        click(cx, "treering-project-tree-load");
        wait_for(cx, &panel, |panel| panel.initialized);
        assert!(panel.read_with(cx, |panel, _| panel.projects.is_empty()));
        assert!(
            data.join("writer.lock").exists(),
            "Load projects must acquire the lifetime writer lock"
        );
    }

    #[test]
    fn private_store_uses_the_app_namespace_not_the_find_store() {
        if let Some(dir) = private_app_data_dir() {
            assert_eq!(
                dir.file_name().and_then(|name| name.to_str()),
                Some(GPUI_APP_ID)
            );
            assert_ne!(
                dir.file_name().and_then(|name| name.to_str()),
                Some("io.github.bigtomcat6.treering-find")
            );
        }
    }

    #[gpui::test]
    fn second_writer_is_refused_without_affecting_the_graph(cx: &mut TestAppContext) {
        let temp = TempDir::new("writer");
        let data = temp.path.join("data");
        let initial = temp.path.join("initial");
        init_repo(&initial);
        let initial_oid = git(&initial, &["rev-parse", "HEAD"]);

        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().expect("first writer must load");
        let second = Arc::new(CoreBackend::new(data.clone()));
        assert_eq!(
            second.initialize().unwrap_err().code,
            ErrorCode::Busy,
            "a second writer must be refused"
        );

        let jobs = Jobs::default();
        let (window_view, _) =
            cx.add_window_view(|window, cx| WindowView::new(initial.clone(), jobs, window, cx));
        let state = window_view.read_with(cx, |view, _| view.state());
        let (panel, cx) = mount_panel(cx, state.clone(), second);
        click(cx, "treering-project-tree-load");
        wait_for(cx, &panel, |panel| {
            !panel.loading
                && !panel.initialized
                && panel
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.text.contains("in use by another instance"))
        });
        wait_for_state(cx, &state, |state| {
            state
                .graph()
                .is_some_and(|graph| graph.head.as_deref() == Some(initial_oid.as_str()))
        });
        assert!(
            first.initialize().is_ok(),
            "the first writer still owns the store"
        );
    }

    #[gpui::test]
    fn mounted_sidebar_click_reloads_the_window_graph(cx: &mut TestAppContext) {
        const FIXTURE_HOME: &str = "TREERING_TEST_MOUNTED_PROJECT_TREE_HOME";
        if std::env::var_os(FIXTURE_HOME).is_none() {
            let home = TempDir::new("mounted-home");
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "project_tree::tests::mounted_sidebar_click_reloads_the_window_graph",
                ])
                .env(FIXTURE_HOME, &home.path)
                .env("HOME", &home.path)
                .env("XDG_DATA_HOME", &home.path)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "mounted sidebar child: {stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let home = PathBuf::from(std::env::var_os(FIXTURE_HOME).unwrap());
        assert_eq!(
            home.parent(),
            Some(fs::canonicalize(std::env::temp_dir()).unwrap().as_path())
        );
        assert!(
            home.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-mounted-home")
        );
        assert_eq!(home_dir().as_deref(), Some(home.as_path()));
        let data = private_app_data_dir().unwrap();
        assert!(data.starts_with(&home));
        let temp = TempDir::new("mounted");
        let initial = temp.path.join("initial");
        init_repo(&initial);
        let initial_oid = git(&initial, &["rev-parse", "HEAD"]);
        let target = temp.path.join("target");
        init_repo(&target);
        fs::write(target.join("target.txt"), b"target\n").unwrap();
        git(&target, &["add", "target.txt"]);
        git(&target, &["commit", "-q", "-m", "target commit"]);
        let target_oid = git(&target, &["rev-parse", "HEAD"]);

        {
            let seed = Arc::new(CoreBackend::new(data));
            let lease = seed.begin_picker().unwrap();
            assert!(matches!(
                lease.add_selected(target.clone()).unwrap(),
                AddProjectResult::Added { .. }
            ));
        }

        let jobs = Jobs::default();
        let (window_view, cx) =
            cx.add_window_view(|window, cx| WindowView::new(initial, jobs.clone(), window, cx));
        let state = window_view.read_with(cx, |view, _| view.state());
        wait_for_state(cx, &state, |state| {
            state
                .graph()
                .is_some_and(|graph| graph.head.as_deref() == Some(initial_oid.as_str()))
        });

        click(cx, "treering-project-tree-load");
        for _ in 0..6000 {
            // Drain the scan's delivery, not just the OS worker. GPUI's debug
            // bounds can retain selectors from earlier frames.
            let finished = jobs.is_finished();
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            if finished && jobs.is_finished() && cx.debug_bounds("treering-project-tree-add").is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            cx.debug_bounds("treering-project-tree-add").is_some(),
            "WindowView sidebar must load"
        );
        let bounds = cx
            .debug_bounds("treering-project-tree-body")
            .expect("WindowView sidebar body");
        assert!(jobs.is_finished(), "fixture scan must settle");
        // There is exactly one project and one repository, the row just below it.
        cx.simulate_click(
            point(
                bounds.origin.x + px(48.0),
                bounds.origin.y + px(4.0 + ROW_HEIGHT * 1.5),
            ),
            Modifiers::none(),
        );
        wait_for_state(cx, &state, |state| {
            state
                .graph()
                .is_some_and(|graph| graph.head.as_deref() == Some(target_oid.as_str()))
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
            target
        );
        assert!(state.read_with(cx, |state, _| {
            state.graph().is_some_and(|graph| {
                graph
                    .commits
                    .iter()
                    .any(|commit| commit.subject == "target commit")
            })
        }));
    }

    #[gpui::test]
    fn name_warnings_are_visible_and_refresh_retries(cx: &mut TestAppContext) {
        let project_id = "project_1".to_string();
        let key = fake_key(Path::new("/fixture/repo"));
        let tree = ProjectTree {
            project_id: project_id.clone(),
            revision: 1,
            generation: 1,
            repositories: vec![repository_node("repository_1", &key, "repo")],
            warnings: Vec::new(),
        };
        let initial = snapshot(
            1,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                1,
                scan_info(1, ScanState::Complete, 1, None),
            )],
            Some(tree),
        );
        let fake = Arc::new(
            FakeBackend::new(initial.clone(), initial, None, None, None).with_names(true, true),
        );
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake);
        load_panel(cx, &panel);
        wait_for(cx, &panel, |panel| {
            panel
                .names
                .get(&key)
                .is_some_and(|entry| entry.status == NameStatus::Unconfirmed)
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.effective_name("repo", &key)),
            ("repo".to_string(), true)
        );
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice
                .as_ref()
                .is_some_and(|notice| notice.text.contains("unconfirmed"))),
            "a name-store warning must be visible"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-name-unconfirmed-repository_1")
                .is_some(),
            "a name-store warning must stay visibly marked"
        );

        click(cx, "treering-project-tree-refresh");
        wait_for(cx, &panel, |panel| {
            panel.names.get(&key).is_some_and(|entry| {
                entry.status == NameStatus::Confirmed && entry.name.as_deref() == Some("Stored")
            })
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.effective_name("repo", &key)),
            ("Stored".to_string(), false)
        );
    }
}
