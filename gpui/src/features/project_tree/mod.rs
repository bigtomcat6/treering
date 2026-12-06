//! Two-level project-folder → repository sidebar.
//!
//! The sidebar owns a [`Service`] only for the existing project-tree,
//! repository-name and settings stores. Mounting the panel starts the desktop
//! backend so a fresh profile shows its empty call to action and saved projects
//! are available without any click; the store is TreeRing's own
//! `io.github.bigtomcat6.treering` application-data directory: it is not probed,
//! copied, migrated or written from any other product namespace. Projects, names
//! and scan settings are therefore not synchronized with any other build.
//!
//! The backend takes a nonblocking, lifetime-exclusive writer lock before it
//! binds the store. When another instance already owns that lock, this window
//! falls back to the read-only browse seam: it reads the saved project list and
//! scans expanded projects into memory, but never creates, chmods, quarantines
//! or writes the store, and every mutation is refused with the shared
//! explanation. A command-line folder that is already registered is
//! reselected; a new folder needs the writer lease. The native picker is GPUI's
//! asynchronous `prompt_for_paths` for exactly one directory; a core picker
//! lease is held while it is open and the returned `PathBuf` is passed through
//! unchanged.
//!
//! This module is mounted by exactly one registration line in `mounts.rs`.
//! All blocking core work runs through the shared `Jobs`/`JobSlot` path from
//! `AppState`; the GPUI thread only receives finished values and rechecks the
//! live list revision, scan key or tree revision before applying them.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use gpui::{
    AnyView, App, ClickEvent, Context, Entity, ExternalPaths, FocusHandle, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, PathPromptOptions, Render, SharedString,
    Subscription, Window, div, prelude::*, px, rgb,
};
use treering_core::exec::CancelToken;
use treering_core::git::{DiscoveryEnv, ReadCancellation, Runner};
use treering_core::service::{DropAdmission, PickerLease, Service};
use treering_core::types::{
    AddProjectResult, AppError, CancelProjectScanRequest, DiscoveryPatch, ErrorCode,
    GetRepoNamesRequest, GetSettingsRequest, PreferencesPatch, ProjectInfo, ProjectSnapshot,
    ProjectStatus, ProjectTree, RefreshProjectTreeRequest, RepoKey, RepoName, RepoNamesResult,
    RepositoryNode, ScanReason, ScanState, TreeStateChange, UpdateProjectTreeStateRequest,
    UpdateSettingsRequest,
};

use crate::app_state::{AppState, CoreSession, StorageMode};
use crate::jobs::{JobError, JobSlot};
use crate::widgets::TextInput;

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
/// Discovery depth stepper range, kept in sync with core validation.
const DEPTH_MIN: u8 = 0;
const DEPTH_MAX: u8 = 16;
/// Focus rescan rescans expanded projects whose last scan is older than this.
const FOCUS_RESCAN_AGE_SECS: u64 = 60;
static REQUEST_IDS: AtomicU64 = AtomicU64::new(0);

fn next_request_id(prefix: &str) -> String {
    format!(
        "{prefix}_{}",
        REQUEST_IDS.fetch_add(1, Ordering::Relaxed) + 1
    )
}

/// Per-project repository order in the sidebar. Manual means the order stored
/// through the project-tree service; Name and FullPath are derived views over
/// the same repository identities and do not rewrite stored order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum RepoSort {
    #[default]
    Manual,
    Name,
    FullPath,
}

impl RepoSort {
    fn label(self) -> &'static str {
        match self {
            Self::Manual => "Manual",
            Self::Name => "Name",
            Self::FullPath => "Full path",
        }
    }

    fn file_value(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Name => "name",
            Self::FullPath => "fullPath",
        }
    }

    fn from_file_value(value: &str) -> Option<Self> {
        match value {
            "manual" => Some(Self::Manual),
            "name" => Some(Self::Name),
            "fullPath" => Some(Self::FullPath),
            _ => None,
        }
    }
}

/// Feature-owned presentation preferences. Only per-project repository sort
/// modes are stored here; core owns project order, aliases and hidden leaves.
/// The file is a bounded tab-separated format so no new dependency enters the
/// GPUI crate. Its key is the hex-encoded display path: core project ids are
/// allocated per process and therefore not stable across a restart, and the
/// hex form keeps the user's absolute path out of plain text.
const SIDEBAR_FILE: &str = "sidebar-v1";
const SIDEBAR_HEADER: &str = "treering-sidebar-v1";

fn encode_sidebar_key(key: &str) -> String {
    let digits = b"0123456789abcdef";
    key.as_bytes()
        .iter()
        .flat_map(|byte| {
            [
                digits[(byte >> 4) as usize] as char,
                digits[(byte & 0x0f) as usize] as char,
            ]
        })
        .collect()
}

fn decode_sidebar_key(key: &str) -> Option<String> {
    let bytes = key.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut decoded = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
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
        decoded.push(high * 16 + low);
    }
    String::from_utf8(decoded).ok()
}

/// Upper bound for the one feature-owned preferences file. The real document
/// is a short header plus one line per project, so this is generous while
/// still refusing an unbounded or hostile read.
const SIDEBAR_MAX_BYTES: usize = 256 * 1024;

fn sidebar_preferences_error(message: &str) -> AppError {
    AppError::new(
        "",
        ErrorCode::StorageFailed,
        &format!("Sidebar preferences {message}"),
        true,
    )
}

fn sidebar_format_error() -> AppError {
    sidebar_preferences_error("are invalid; they were not changed.")
}

/// Bounded, no-follow read of the one sidebar preferences file. Only a truly
/// missing file is treated as empty; an unreadable, oversized, symlinked or
/// malformed file is an error so an unrelated save cannot overwrite it.
fn read_sidebar_bytes(root: &Path) -> Result<Option<Vec<u8>>, AppError> {
    let path = root.join(SIDEBAR_FILE);
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink reports NotFound on open; only a genuinely
            // absent entry defaults empty.
            return match fs::symlink_metadata(&path) {
                Err(entry) if entry.kind() == std::io::ErrorKind::NotFound => Ok(None),
                _ => Err(sidebar_preferences_error("could not be read.")),
            };
        }
        Err(_) => return Err(sidebar_preferences_error("could not be read.")),
    };
    if !file
        .metadata()
        .map_err(|_| sidebar_preferences_error("could not be read."))?
        .is_file()
    {
        return Err(sidebar_preferences_error("could not be read."));
    }
    let mut bytes = Vec::new();
    file.take(SIDEBAR_MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| sidebar_preferences_error("could not be read."))?;
    if bytes.len() > SIDEBAR_MAX_BYTES {
        return Err(sidebar_preferences_error("exceed the size limit."));
    }
    Ok(Some(bytes))
}

fn parse_sidebar_sorts(bytes: &[u8]) -> Result<BTreeMap<String, RepoSort>, AppError> {
    let text = std::str::from_utf8(bytes).map_err(|_| sidebar_format_error())?;
    let mut lines = text.lines();
    if lines.next() != Some(SIDEBAR_HEADER) {
        return Err(sidebar_format_error());
    }
    let mut sorts = BTreeMap::new();
    for line in lines {
        let mut parts = line.splitn(3, '\t');
        let (Some("sort"), Some(key), Some(mode)) = (parts.next(), parts.next(), parts.next())
        else {
            return Err(sidebar_format_error());
        };
        let key = decode_sidebar_key(key).ok_or_else(sidebar_format_error)?;
        let sort = RepoSort::from_file_value(mode).ok_or_else(sidebar_format_error)?;
        if sorts.insert(key, sort).is_some() {
            return Err(sidebar_format_error());
        }
    }
    Ok(sorts)
}

fn read_sidebar_sorts(root: &Path) -> Result<BTreeMap<String, RepoSort>, AppError> {
    match read_sidebar_bytes(root)? {
        None => Ok(BTreeMap::new()),
        Some(bytes) => parse_sidebar_sorts(&bytes),
    }
}

fn sidebar_document(sorts: &BTreeMap<String, RepoSort>) -> String {
    let mut document = format!("{SIDEBAR_HEADER}\n");
    for (key, sort) in sorts {
        document.push_str(&format!(
            "sort\t{}\t{}\n",
            encode_sidebar_key(key),
            sort.file_value()
        ));
    }
    document
}

#[cfg(test)]
thread_local! {
    static SIDEBAR_BEFORE_COMMIT: std::cell::RefCell<Option<Box<dyn FnOnce(&Path)>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn set_sidebar_before_commit_for_test(hook: impl FnOnce(&Path) + 'static) {
    SIDEBAR_BEFORE_COMMIT.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

fn write_sidebar_sort(root: &Path, key: &str, sort: RepoSort) -> Result<(), AppError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(root)
        .map_err(|error| {
            AppError::new(
                "",
                ErrorCode::StorageFailed,
                &format!("Sidebar preferences directory could not be created: {error}"),
                true,
            )
        })?;
    // The lifetime store lease excludes other instances, not sibling jobs
    // using the same backend. Keep this lock file in place across transactions.
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("sidebar-v1.lock"))
        .map_err(|_| sidebar_preferences_error("lock could not be opened."))?;
    if !lock.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(sidebar_preferences_error("lock is not a regular file."));
    }
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            return Err(AppError::new(
                "",
                ErrorCode::Busy,
                "Sidebar preferences are being saved; try again.",
                true,
            ));
        }
        Err(TryLockError::Error(_)) => {
            return Err(sidebar_preferences_error("could not be locked."));
        }
    }
    // The whole existing document is read up front. A missing file is the
    // only case that starts empty; a malformed or unreadable one stops the
    // save before any temp file could replace it.
    let original = read_sidebar_bytes(root)?;
    let mut sorts = match &original {
        None => BTreeMap::new(),
        Some(bytes) => parse_sidebar_sorts(bytes)?,
    };
    sorts.insert(key.to_string(), sort);
    let document = sidebar_document(&sorts);
    if document.len() > SIDEBAR_MAX_BYTES {
        return Err(sidebar_preferences_error("exceed the size limit."));
    }
    let path = root.join(SIDEBAR_FILE);
    // Open the directory before renaming so a directory we cannot sync fails
    // while the old file is still intact.
    let directory = File::open(root)
        .map_err(|_| sidebar_preferences_error("directory could not be opened."))?;
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let temporary = root.join(format!(
        ".{SIDEBAR_FILE}.tmp-{}-{}",
        std::process::id(),
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)
        .map_err(|_| sidebar_preferences_error("could not be saved."))?;
    let write = file
        .write_all(document.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if write.is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(sidebar_preferences_error("could not be saved."));
    }
    #[cfg(test)]
    SIDEBAR_BEFORE_COMMIT.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook(&path);
        }
    });
    // Best effort for editors ignoring the lock: this detects changes already
    // visible, but comparison and rename cannot atomically exclude such editors.
    let destination_changed = match (&original, read_sidebar_bytes(root)) {
        (None, Ok(None)) => false,
        (Some(expected), Ok(Some(current))) => current != *expected,
        _ => true,
    };
    if destination_changed {
        let _ = fs::remove_file(&temporary);
        return Err(sidebar_preferences_error(
            "changed while saving; the save was refused. Reopen the sidebar and try again.",
        ));
    }
    // Rename is atomic within one directory; a failed write never truncates the
    // last good sidebar preferences.
    if fs::rename(&temporary, &path).is_err() {
        let _ = fs::remove_file(&temporary);
        return Err(sidebar_preferences_error("could not be saved."));
    }
    directory.sync_all().map_err(|_| {
        sidebar_preferences_error("were replaced, but durability could not be confirmed.")
    })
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

fn in_use_message() -> String {
    "The project list is in use by another TreeRing window. This window can browse but cannot change projects."
        .to_string()
}

fn is_busy(error: &AppError) -> bool {
    error.code == ErrorCode::Busy
}

/// One lifetime-exclusive writer lease for a GPUI store. The per-process map
/// also rejects a second store in this process; `File::try_lock` rejects a
/// second process. The graph is independent of this lock.
static PROCESS_WRITER_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<AtomicBool>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct StoreLock {
    process_flag: Arc<AtomicBool>,
    // Dropped explicitly before the process flag is cleared. Field order alone
    // is not enough because `Drop::drop` runs first: a new attempt could see
    // the flag free while this handle still held the OS lock.
    file: Option<File>,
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
                file: Some(file),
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
        // Release the OS lease before publishing the in-process slot as free.
        drop(self.file.take());
        self.process_flag.store(false, Ordering::SeqCst);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ScanKey {
    project_id: String,
    request_id: String,
    generation: u64,
}

#[derive(Debug, Default)]
pub(super) struct ScanControl {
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
pub(super) struct ScanRequest {
    project_id: String,
    expected_generation: u64,
    request_id: String,
}

impl ScanRequest {
    #[cfg(test)]
    pub(super) fn project_id(&self) -> &str {
        &self.project_id
    }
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
    search_only: bool,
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
pub(super) trait ProjectTreeBackend: Send + Sync {
    fn initialize(&self) -> Result<ProjectSnapshot, AppError>;
    fn snapshot(&self) -> Result<ProjectSnapshot, AppError>;
    fn tree(&self, project_id: &str) -> Result<ProjectSnapshot, AppError>;
    fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError>;
    fn add_path(&self, path: PathBuf) -> Result<AddProjectResult, AppError>;
    fn scan(
        &self,
        request: ScanRequest,
        control: Arc<ScanControl>,
        cancel: CancelToken,
    ) -> Result<ProjectSnapshot, AppError>;
    fn cancel(&self, key: &ScanKey) -> Result<bool, AppError>;
    fn names(&self, keys: &[RepoKey]) -> Result<RepoNamesResult, AppError>;
    fn drop_paths(&self, paths: Vec<PathBuf>) -> Result<ProjectSnapshot, AppError>;
    fn update_expanded(
        &self,
        project_id: &str,
        expanded: bool,
    ) -> Result<ProjectSnapshot, AppError>;
    fn remove_project(&self, project_id: &str) -> Result<ProjectSnapshot, AppError>;
    fn scan_depth(&self) -> Result<u8, AppError>;
    fn set_scan_depth(&self, depth: u8) -> Result<u8, AppError>;
    /// Open one registered repository through the core project registry. The
    /// default fake backends keep the historical path-only flow.
    fn open_project(
        &self,
        _project_id: &str,
        _repository_id: &str,
        _cancel: CancelToken,
    ) -> Result<Option<(Arc<Service>, treering_core::service::PreparedProjectOpen)>, AppError> {
        Ok(None)
    }
    /// Whether the store is being browsed without the writer lease.
    fn read_only(&self) -> bool {
        false
    }
    /// Persist the complete project order (every project id, once).
    fn reorder_projects(&self, _order: &[String]) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported_seam("project reordering"))
    }
    /// Persist the complete manual repository order for one project.
    fn reorder_repositories(
        &self,
        _project_id: &str,
        _order: &[String],
    ) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported_seam("repository reordering"))
    }
    /// Persist a display alias; `None` restores the folder name.
    fn update_alias(
        &self,
        _project_id: &str,
        _alias: Option<String>,
    ) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported_seam("project aliases"))
    }
    /// Persist the hidden flag for one repository; repository files never change.
    fn set_repository_hidden(
        &self,
        _project_id: &str,
        _repository_id: &str,
        _hidden: bool,
    ) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported_seam("repository hiding"))
    }
    /// The stored per-project repository sort modes, keyed by the project's
    /// display path (stable across restarts), read in one batch. Absence from
    /// the map is Manual.
    fn sidebar_sorts(&self) -> Result<BTreeMap<String, RepoSort>, AppError> {
        Ok(BTreeMap::new())
    }
    /// Persist one project's repository sort mode under its display path.
    fn set_sidebar_sort(&self, _project_path: &str, _sort: RepoSort) -> Result<(), AppError> {
        Ok(())
    }
}

fn unsupported_seam(operation: &str) -> AppError {
    AppError::new(
        "",
        ErrorCode::InvalidRequest,
        &format!("This fixture backend does not support {operation}."),
        false,
    )
}

/// One core picker lease held while the native dialog is open. The dialog can
/// finish after shutdown or after the panel is gone; dropping the lease without
/// consuming it releases the core picker slot.
pub(super) trait PickLease: Send {
    fn add_selected(&self, path: PathBuf) -> Result<AddProjectResult, AppError>;
    fn cancel_picker(&self) -> Result<AddProjectResult, AppError>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CoreInit {
    New,
    Bound,
    Ready,
    ReadOnly,
}

pub(super) struct CoreBackend {
    service: Arc<Service>,
    session: Option<Arc<CoreSession>>,
    data_dir: PathBuf,
    init: Mutex<CoreInit>,
    writer_lock: Mutex<Option<StoreLock>>,
}

impl CoreBackend {
    #[cfg(test)]
    pub(super) fn service_for_test(&self) -> Arc<Service> {
        self.service.clone()
    }

    pub(super) fn new(data_dir: PathBuf) -> Self {
        let service = Service::new(
            Runner::new(),
            DiscoveryEnv {
                path: std::env::var_os("PATH"),
                excluded: Vec::new(),
            },
        );
        Self {
            service: Arc::new(service),
            session: None,
            data_dir,
            init: Mutex::new(CoreInit::New),
            writer_lock: Mutex::new(None),
        }
    }

    /// Production backend over the one application session. The session
    /// already bound the store, acquired the writer lease and bootstrapped Git;
    /// this adapter must never bind or lock a second time.
    fn from_session(session: Arc<CoreSession>) -> Self {
        let init = if session.storage_mode() == StorageMode::Writable {
            CoreInit::Ready
        } else {
            CoreInit::ReadOnly
        };
        Self {
            service: session.service().clone(),
            data_dir: session.data_dir().to_path_buf(),
            session: Some(session),
            init: Mutex::new(init),
            writer_lock: Mutex::new(None),
        }
    }

    /// Bind the private store only after the user asks to load it. The writer
    /// lock is acquired before `bind_data_dir` and kept for this backend's
    /// lifetime and any picker lease that outlives it. When another instance
    /// owns the writer lock, fall back to the read-only browse seam: the
    /// sidebar can still read the saved list and scan projects into memory, but
    /// every mutation is refused.
    fn ensure_initialized(&self) -> Result<(), AppError> {
        if self.session.is_some() {
            return Ok(());
        }
        let mut init = self
            .init
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if *init == CoreInit::New {
            match StoreLock::acquire(&self.data_dir) {
                Ok(lock) => {
                    self.service.bind_data_dir(self.data_dir.clone())?;
                    *self
                        .writer_lock
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner()) = Some(lock);
                    *init = CoreInit::Bound;
                }
                Err(error) if is_busy(&error) => {
                    self.service
                        .bind_data_dir_read_only(self.data_dir.clone())?;
                    self.service.bind_project_tree_paths_read_only(
                        self.data_dir.join("project-tree.json"),
                        self.data_dir.join("projects.json"),
                    )?;
                    *init = CoreInit::ReadOnly;
                }
                Err(error) => return Err(error),
            }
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

    fn is_read_only(&self) -> bool {
        if let Some(session) = &self.session {
            return session.storage_mode() == StorageMode::ReadOnly;
        }
        *self
            .init
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            == CoreInit::ReadOnly
    }

    fn ensure_writable(&self) -> Result<(), AppError> {
        self.ensure_initialized()?;
        if self.is_read_only() {
            return Err(storage_in_use());
        }
        Ok(())
    }

    fn snapshot_with(&self, project_id: Option<&str>) -> Result<ProjectSnapshot, AppError> {
        self.ensure_initialized()?;
        if self.is_read_only() {
            return self.service.read_only_snapshot(project_id);
        }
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

    fn add_path(&self, path: PathBuf) -> Result<AddProjectResult, AppError> {
        self.ensure_initialized()?;
        if self.is_read_only() {
            // Command-line reselection: an already registered project can be
            // browsed (its saved state is authoritative), but a new folder
            // needs the writer lease and is refused distinctly.
            if let Some(project_id) = self.service.read_only_project_id(&path)? {
                let snapshot = self.service.read_only_snapshot(Some(&project_id))?;
                return Ok(AddProjectResult::Added {
                    project_id,
                    existing: true,
                    snapshot,
                });
            }
            return Err(storage_in_use());
        }
        let lease = self.service.begin_picker()?;
        self.service.add_selected(&lease, &path)
    }

    fn read_only(&self) -> bool {
        self.is_read_only()
    }

    fn update_expanded(
        &self,
        project_id: &str,
        expanded: bool,
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service.update_project_tree_state(
            &lease,
            &UpdateProjectTreeStateRequest {
                request_id: next_request_id("pt_expand"),
                project_id: project_id.to_string(),
                change: TreeStateChange::Expanded { expanded },
            },
        )
    }

    fn remove_project(&self, project_id: &str) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service.remove_project(&lease, project_id)
    }

    fn reorder_projects(&self, order: &[String]) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service.reorder_projects(&lease, None, order)
    }

    fn reorder_repositories(
        &self,
        project_id: &str,
        order: &[String],
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service
            .reorder_projects(&lease, Some(project_id), order)
    }

    fn update_alias(
        &self,
        project_id: &str,
        alias: Option<String>,
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service.update_project_tree_state(
            &lease,
            &UpdateProjectTreeStateRequest {
                request_id: next_request_id("pt_alias"),
                project_id: project_id.to_string(),
                change: TreeStateChange::Alias { alias },
            },
        )
    }

    fn set_repository_hidden(
        &self,
        project_id: &str,
        repository_id: &str,
        hidden: bool,
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_writable()?;
        let lease = self.service.begin_project_operation()?;
        self.service.update_project_tree_state(
            &lease,
            &UpdateProjectTreeStateRequest {
                request_id: next_request_id("pt_hidden"),
                project_id: project_id.to_string(),
                change: TreeStateChange::Hidden {
                    repository_id: repository_id.to_string(),
                    hidden,
                },
            },
        )
    }

    fn sidebar_sorts(&self) -> Result<BTreeMap<String, RepoSort>, AppError> {
        self.ensure_initialized()?;
        read_sidebar_sorts(&self.data_dir)
    }

    fn set_sidebar_sort(&self, project_path: &str, sort: RepoSort) -> Result<(), AppError> {
        self.ensure_writable()?;
        write_sidebar_sort(&self.data_dir, project_path, sort)
    }

    fn scan_depth(&self) -> Result<u8, AppError> {
        self.ensure_initialized()?;
        if let Some(session) = &self.session {
            return Ok(session.preferences().discovery.scan_depth);
        }
        Ok(self
            .service
            .get_settings(GetSettingsRequest {
                request_id: next_request_id("pt_depth"),
            })?
            .preferences
            .discovery
            .scan_depth)
    }

    fn set_scan_depth(&self, depth: u8) -> Result<u8, AppError> {
        self.ensure_writable()?;
        if let Some(session) = &self.session {
            session
                .update_preferences(PreferencesPatch {
                    discovery: Some(DiscoveryPatch {
                        scan_depth: Some(depth),
                    }),
                    ..PreferencesPatch::default()
                })
                .map_err(|error| {
                    AppError::new("", ErrorCode::StorageFailed, error.message(), false)
                })?;
            return Ok(session.preferences().discovery.scan_depth);
        }
        Ok(self
            .service
            .update_settings(UpdateSettingsRequest {
                request_id: next_request_id("pt_depth"),
                changes: PreferencesPatch {
                    discovery: Some(DiscoveryPatch {
                        scan_depth: Some(depth),
                    }),
                    ..PreferencesPatch::default()
                },
            })?
            .preferences
            .discovery
            .scan_depth)
    }

    fn open_project(
        &self,
        project_id: &str,
        repository_id: &str,
        cancel: CancelToken,
    ) -> Result<Option<(Arc<Service>, treering_core::service::PreparedProjectOpen)>, AppError> {
        self.ensure_initialized()?;
        // A fixture backend may have bound the store without discovering Git
        // yet. This is a read-only probe and is retried only when missing.
        if self.session.is_none() && !cancel.is_cancelled() && self.service.current_git().is_none()
        {
            let _ = self.service.bootstrap();
        }
        let prepared = self
            .service
            .prepare_project_open(project_id, repository_id, cancel)?;
        Ok(Some((self.service.clone(), prepared)))
    }

    fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError> {
        self.ensure_writable()?;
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
        cancel: CancelToken,
    ) -> Result<ProjectSnapshot, AppError> {
        self.ensure_initialized()?;
        if self.is_read_only() {
            return self
                .service
                .read_only_scan(&request.project_id, &ReadCancellation::from(cancel));
        }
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
        if self.is_read_only() {
            return Ok(false);
        }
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
        self.ensure_writable()?;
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
        self.ensure_writable()?;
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

/// One row in the caller-visible, filtered and ordered sidebar. Identity is
/// always the full project/repository id; display names and aliases never
/// replace the identity used for selection and actions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum RowKey {
    Project(String),
    Repository {
        project_id: String,
        repository_id: String,
    },
    HiddenGroup(String),
    HiddenRepository {
        project_id: String,
        repository_id: String,
    },
}

/// One menu opened by a right click. It is drawn inline below its row so it
/// needs no floating overlay and cannot outlive the row that produced it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum RowMenu {
    Project(String),
    Repository {
        project_id: String,
        repository_id: String,
    },
}

/// The alias editor state. It owns one shared text field entity so keyboard
/// focus and IME state survive every sidebar repaint.
struct AliasEditor {
    project_id: String,
    input: Entity<TextInput>,
    saving: bool,
    /// Monotonic generation so a stale callback from an earlier editor cannot
    /// clear or replace a newer one that the user already started.
    generation: u64,
}

#[derive(Clone, Debug)]
struct DragProject {
    project_id: String,
    label: SharedString,
}

#[derive(Clone, Debug)]
struct DragRepository {
    project_id: String,
    repository_id: String,
    label: SharedString,
}

struct DragPreview {
    label: SharedString,
}

impl Render for DragPreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_sm()
            .bg(rgb(SELECTED_BG))
            .text_color(rgb(ACCENT))
            .text_xs()
            .child(self.label.clone())
    }
}

/// The sidebar entity. All state here is feature-owned; the graph only sees
/// `AppState::open_repo`/`refresh_graph`.
pub(super) struct ProjectTreePanel {
    app: Entity<AppState>,
    backend: Option<Arc<dyn ProjectTreeBackend>>,
    initialized: bool,
    read_only: bool,
    loading: bool,
    projects: Vec<ProjectInfo>,
    trees: HashMap<String, ProjectTree>,
    names: HashMap<RepoKey, NameEntry>,
    name_inflight: bool,
    notice: Option<StatusMessage>,
    scan_queue: VecDeque<(String, bool)>,
    active_scan: Option<ActiveScan>,
    /// Projects whose cached inventory is being read in the background for
    /// the active search. At most one read runs; the rest wait here.
    inventory_queue: VecDeque<String>,
    inventory_inflight: Option<String>,
    expanded: HashMap<String, bool>,
    last_scan: HashMap<String, Instant>,
    state_inflight: bool,
    depth_rescan_pending: bool,
    activation_seen: bool,
    action_busy: bool,
    add_generation: u64,
    names_retry_epoch: u64,
    list_revision: u64,
    startup_folder: Option<PathBuf>,
    startup_done: bool,
    pending_open_project: Option<String>,
    pending_open_repository: Option<(String, String)>,
    pending_remove: Option<String>,
    depth: u8,
    depth_loaded: bool,
    depth_busy: bool,
    /// Case-insensitive substring filter over names and paths. Empty shows all.
    query: String,
    search_input: Entity<TextInput>,
    /// Keyboard cursor over the filtered/ordered visible rows. It stores exact
    /// identities so a filtered view never aliases two repositories.
    selected: Option<RowKey>,
    body_focus: FocusHandle,
    /// Per-project repository sort, mirrored from the feature-owned
    /// application-data file.
    sorts: Option<BTreeMap<String, RepoSort>>,
    hidden_group_expanded: HashMap<String, bool>,
    menu: Option<RowMenu>,
    alias_editor: Option<AliasEditor>,
    alias_generation: u64,
    #[cfg(test)]
    pick_override: Option<PathBuf>,
    init_slot: JobSlot,
    open_slot: JobSlot,
    watch_slot: JobSlot,
    refresh_slot: JobSlot,
    tree_slot: JobSlot,
    inventory_slot: JobSlot,
    action_slot: JobSlot,
    state_slot: JobSlot,
    sort_slot: JobSlot,
    scan_slot: JobSlot,
    names_slot: JobSlot,
    depth_slot: JobSlot,
    _state_observer: Subscription,
    _search_observer: Subscription,
    _preferences_subscription: Subscription,
    _activation_observer: Option<Subscription>,
}

#[allow(dead_code)] // the test harness includes this module without calling mount
pub(super) fn mount(state: Entity<AppState>, window: &mut Window, cx: &mut App) -> AnyView {
    let backend = {
        let (session, unavailable) = state.read_with(cx, |state, _| {
            (state.session(), state.session_unavailable())
        });
        if unavailable {
            None
        } else {
            session
                .map(|session| {
                    Arc::new(CoreBackend::from_session(session)) as Arc<dyn ProjectTreeBackend>
                })
                .or_else(|| {
                    private_app_data_dir()
                        .map(|dir| Arc::new(CoreBackend::new(dir)) as Arc<dyn ProjectTreeBackend>)
                })
        }
    };
    let panel = cx.new(|cx| ProjectTreePanel::new(state, backend, cx));
    panel.update(cx, |panel, cx| panel.observe_activation(window, cx));
    panel.into()
}

impl ProjectTreePanel {
    pub(super) fn new(
        app: Entity<AppState>,
        backend: Option<Arc<dyn ProjectTreeBackend>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut panel = Self::build(app, backend, cx);
        panel.start_initialize(cx);
        panel
    }

    #[cfg(test)]
    fn new_paused(
        app: Entity<AppState>,
        backend: Option<Arc<dyn ProjectTreeBackend>>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(app, backend, cx)
    }

    fn build(
        app: Entity<AppState>,
        backend: Option<Arc<dyn ProjectTreeBackend>>,
        cx: &mut Context<Self>,
    ) -> Self {
        let observer_state = app.clone();
        let startup_folder = app.read_with(cx, |state, _| {
            state.startup_path().map(std::path::Path::to_path_buf)
        });
        let search_input = cx.new(|cx| {
            TextInput::with_selector(
                "",
                "Search projects and repositories",
                "treering-sidebar-search",
                cx,
            )
        });
        Self {
            app,
            backend,
            initialized: false,
            read_only: false,
            loading: false,
            projects: Vec::new(),
            trees: HashMap::new(),
            names: HashMap::new(),
            name_inflight: false,
            notice: None,
            scan_queue: VecDeque::new(),
            active_scan: None,
            inventory_queue: VecDeque::new(),
            inventory_inflight: None,
            expanded: HashMap::new(),
            last_scan: HashMap::new(),
            state_inflight: false,
            depth_rescan_pending: false,
            activation_seen: false,
            action_busy: false,
            add_generation: 0,
            names_retry_epoch: 0,
            list_revision: 0,
            startup_folder,
            startup_done: false,
            pending_open_project: None,
            pending_open_repository: None,
            pending_remove: None,
            depth: 3,
            depth_loaded: false,
            depth_busy: false,
            query: String::new(),
            search_input: search_input.clone(),
            selected: None,
            body_focus: cx.focus_handle(),
            sorts: None,
            hidden_group_expanded: HashMap::new(),
            menu: None,
            alias_editor: None,
            alias_generation: 0,
            #[cfg(test)]
            pick_override: None,
            init_slot: JobSlot::default(),
            open_slot: JobSlot::default(),
            watch_slot: JobSlot::default(),
            refresh_slot: JobSlot::default(),
            tree_slot: JobSlot::default(),
            inventory_slot: JobSlot::default(),
            action_slot: JobSlot::default(),
            state_slot: JobSlot::default(),
            sort_slot: JobSlot::default(),
            scan_slot: JobSlot::default(),
            names_slot: JobSlot::default(),
            depth_slot: JobSlot::default(),
            _state_observer: cx.observe(&observer_state, |_, _, cx| cx.notify()),
            _search_observer: cx.observe(&search_input, |panel, input, cx| {
                let query = input.read(cx).value();
                if panel.query != query {
                    let search_toggled = panel.query.is_empty() != query.is_empty();
                    panel.query = query;
                    if search_toggled {
                        panel.request_search_inventories(cx);
                    }
                    panel.start_next_names(cx);
                    cx.notify();
                }
            }),
            _preferences_subscription: cx.subscribe(
                &observer_state,
                |panel: &mut Self, state, event: &crate::app_state::AppEvent, cx| {
                    if matches!(event, crate::app_state::AppEvent::PreferencesChanged { .. }) {
                        panel.depth = state.read(cx).preferences().discovery.scan_depth;
                        panel.depth_loaded = true;
                        cx.notify();
                    }
                },
            ),
            _activation_observer: None,
        }
    }

    fn observe_activation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self._activation_observer =
            Some(cx.observe_window_activation(window, |panel, window, cx| {
                observe_activation_event(panel, window, cx);
            }));
    }

    fn finish_initialize(
        &mut self,
        result: Result<Result<ProjectSnapshot, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        self.loading = false;
        match result {
            Ok(Ok(snapshot)) => {
                self.read_only = self
                    .backend
                    .as_ref()
                    .is_some_and(|backend| backend.read_only());
                self.initialized = true;
                self.adopt_snapshot(snapshot, cx);
                self.seed_last_scans();
                if self.read_only {
                    // Keep the contention explanation visible while saved
                    // projects are browsed and rescanned in memory.
                    self.set_notice(in_use_message(), Tone::Info, cx);
                }
                self.enqueue_initial_scans(cx);
                self.request_search_inventories(cx);
                self.start_next_names(cx);
                self.start_depth_read(cx);
                self.start_load_sorts(cx);
                self.start_startup_folder(cx);
            }
            Ok(Err(error)) => {
                let text = if is_busy(&error) {
                    in_use_message()
                } else {
                    format!("Project list unavailable: {}", error.message)
                };
                self.set_notice(text.clone(), Tone::Error, cx);
                // A concurrent save is retryable on Refresh, including the
                // pending command-line selection.
                if error.code != ErrorCode::StaleRequest {
                    self.start_startup_folder_error(&text, cx);
                }
            }
            Err(error) if error == JobError::Shutdown => {}
            Err(error) => self.set_notice(job_error(error), Tone::Error, cx),
        }
    }

    fn seed_last_scans(&mut self) {
        let now = Instant::now();
        for project in &self.projects {
            self.last_scan
                .entry(project.project_id.clone())
                .or_insert(now);
        }
    }

    fn start_depth_read(&mut self, cx: &mut Context<Self>) {
        if self.depth_loaded || self.depth_busy {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.depth_busy = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.depth_slot.start(
            &jobs,
            cx,
            move |_| backend.scan_depth(),
            |panel, result, cx| {
                panel.depth_busy = false;
                match result {
                    Ok(Ok(depth)) => {
                        panel.depth = depth;
                        panel.depth_loaded = true;
                        cx.notify();
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Discovery depth is unavailable: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => panel.set_notice(job_error(error), Tone::Error, cx),
                }
            },
        );
    }

    fn start_startup_folder(&mut self, cx: &mut Context<Self>) {
        if self.startup_done {
            return;
        }
        let Some(path) = self.startup_folder.clone() else {
            self.startup_done = true;
            return;
        };
        let Some(backend) = self.backend.clone() else {
            self.startup_done = true;
            self.set_notice("Project storage is unavailable.", Tone::Error, cx);
            return;
        };
        self.startup_done = true;
        self.action_busy = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.action_slot.start(
            &jobs,
            cx,
            move |_| backend.add_path(path),
            |panel, result, cx| panel.finish_startup_add(result, cx),
        );
    }

    fn start_startup_folder_error(&mut self, message: &str, cx: &mut Context<Self>) {
        if !self.startup_done {
            self.startup_done = true;
            self.app.update(cx, |state, cx| {
                state.report_startup_error(message, cx);
            });
        }
    }

    fn finish_startup_add(
        &mut self,
        result: Result<Result<AddProjectResult, AppError>, JobError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(Ok(AddProjectResult::Cancelled {})) => {
                self.action_busy = false;
                cx.notify();
            }
            Ok(Ok(AddProjectResult::Added {
                project_id,
                existing,
                snapshot,
            })) => {
                self.action_busy = false;
                self.adopt_snapshot(snapshot, cx);
                self.expanded.insert(project_id.clone(), true);
                if self.read_only {
                    self.set_notice(in_use_message(), Tone::Info, cx);
                } else {
                    self.set_notice(
                        if existing {
                            "Project already added."
                        } else {
                            "Project added."
                        },
                        Tone::Info,
                        cx,
                    );
                }
                self.pending_open_project = Some(project_id.clone());
                self.enqueue_scan(project_id.clone(), cx);
                self.start_next_names(cx);
            }
            Ok(Err(error)) => {
                self.action_busy = false;
                let text = if is_busy(&error) {
                    in_use_message()
                } else {
                    // Show the core's verbatim reason for linked worktree etc.
                    error.message.clone()
                };
                self.set_notice(text.clone(), Tone::Error, cx);
                self.app
                    .update(cx, |state, cx| state.report_startup_error(text, cx));
            }
            Err(JobError::Shutdown) => {
                self.action_busy = false;
            }
            Err(error) => {
                self.action_busy = false;
                let text = job_error(error);
                self.set_notice(text.clone(), Tone::Error, cx);
                self.app
                    .update(cx, |state, cx| state.report_startup_error(text, cx));
            }
        }
    }

    fn focus_regained(&mut self, cx: &mut Context<Self>) {
        if !self.initialized {
            return;
        }
        let now = Instant::now();
        let stale_ids: Vec<String> = self
            .projects
            .iter()
            .filter(|project| {
                self.is_expanded(project)
                    && project.status == ProjectStatus::Available
                    && self.last_scan.get(&project.project_id).is_none_or(|last| {
                        now.duration_since(*last).as_secs() >= FOCUS_RESCAN_AGE_SECS
                    })
            })
            .map(|project| project.project_id.clone())
            .collect();
        for id in stale_ids {
            self.enqueue_scan(id, cx);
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
        if !self
            .app
            .read_with(cx, |state, _| state.should_auto_load_projects())
        {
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

    fn start_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.initialized {
            self.start_initialize(cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        if !self.state_inflight {
            self.start_load_sorts(cx);
        }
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
                    panel.request_search_inventories(cx);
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
        if self.read_only {
            // Read-only mode makes the add affordance visibly unavailable; a
            // click that still arrives explains why nothing will change.
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if !self.initialized {
            self.set_notice("The project list is still loading.", Tone::Info, cx);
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
                self.pending_open_project = Some(project_id.clone());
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
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if !self.initialized {
            self.set_notice("The project list is still loading.", Tone::Info, cx);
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
                self.is_expanded(project)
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
            .filter(|project| {
                self.is_expanded(project) && project.status == ProjectStatus::Available
            })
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

    /// Inventory is query-independent: edits reuse work and render only the
    /// live filter. Clearing the search cancels work owned only by search.
    fn request_search_inventories(&mut self, cx: &mut Context<Self>) {
        if self.query.is_empty() {
            self.inventory_queue.clear();
            self.inventory_slot.invalidate();
            self.inventory_inflight = None;
            self.scan_queue.retain(|(_, search_only)| !search_only);
            if self
                .active_scan
                .as_ref()
                .is_some_and(|active| active.search_only && active.cancel_notice.is_none())
            {
                self.cancel_scan(cx);
            }
            return;
        }
        let mut discover = Vec::new();
        for project in &self.projects {
            if project.status != ProjectStatus::Available {
                continue;
            }
            let id = &project.project_id;
            if project.scan.cached_count > 0 {
                if !self.trees.contains_key(id)
                    && self.inventory_inflight.as_ref() != Some(id)
                    && !self.inventory_queue.contains(id)
                {
                    self.inventory_queue.push_back(id.clone());
                }
            } else if !self.is_expanded(project)
                && matches!(project.scan.state, ScanState::Unscanned | ScanState::Cancelled)
            {
                discover.push(id.clone());
            }
        }
        for id in discover {
            self.queue_scan(id, true, cx);
        }
        self.start_next_inventory(cx);
    }

    fn start_next_inventory(&mut self, cx: &mut Context<Self>) {
        if self.inventory_inflight.is_some() {
            return;
        }
        let Some(project_id) = self.inventory_queue.pop_front() else {
            return;
        };
        // A settled query clears its queued reads; only load while filter
        // results can actually use them.
        if self.query.is_empty() {
            self.inventory_queue.clear();
            return;
        }
        // The project may have disappeared or been loaded by another path.
        if !self
            .projects
            .iter()
            .any(|project| project.project_id == project_id)
            || self.trees.contains_key(&project_id)
        {
            self.start_next_inventory(cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.inventory_inflight = Some(project_id.clone());
        let callback_id = project_id.clone();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.inventory_slot.start(
            &jobs,
            cx,
            move |_| backend.tree(&project_id),
            move |panel, result, cx| {
                if panel.inventory_inflight.as_deref() == Some(callback_id.as_str()) {
                    panel.inventory_inflight = None;
                }
                if let Ok(Ok(snapshot)) = result {
                    panel.adopt_snapshot(snapshot, cx);
                    panel.start_next_names(cx);
                }
                panel.start_next_inventory(cx);
            },
        );
    }

    fn enqueue_scan(&mut self, project_id: String, cx: &mut Context<Self>) {
        self.queue_scan(project_id, false, cx);
    }

    fn queue_scan(&mut self, project_id: String, search_only: bool, cx: &mut Context<Self>) {
        if let Some(active) = self
            .active_scan
            .as_mut()
            .filter(|active| {
                active.key.project_id == project_id
                    && (!active.search_only || active.cancel_notice.is_none())
            })
        {
            active.search_only &= search_only;
            return;
        }
        if let Some((_, queued_search_only)) =
            self.scan_queue.iter_mut().find(|(id, _)| *id == project_id)
        {
            *queued_search_only &= search_only;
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
        self.scan_queue.push_back((project_id, search_only));
        self.start_next_scan(cx);
    }

    fn start_next_scan(&mut self, cx: &mut Context<Self>) {
        if self.active_scan.is_some() {
            return;
        }
        loop {
            let Some((project_id, search_only)) = self.scan_queue.pop_front() else {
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
            if search_only
                && (self.query.is_empty()
                    || project.scan.cached_count > 0
                    || !matches!(project.scan.state, ScanState::Unscanned | ScanState::Cancelled))
            {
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
                search_only,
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
                move |cancel| {
                    let result = backend.scan(request, control.clone(), cancel);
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
        let depth_pending = self.depth_rescan_pending;
        self.depth_rescan_pending = false;
        self.active_scan = None;
        self.names_retry_epoch = self.names_retry_epoch.wrapping_add(1);
        let project_id = key.project_id.clone();
        self.last_scan.insert(project_id.clone(), Instant::now());
        match result {
            Ok(Ok(snapshot)) => {
                let cancelled = snapshot
                    .list
                    .projects
                    .iter()
                    .find(|project| project.project_id == project_id)
                    .is_some_and(|project| project.scan.state == ScanState::Cancelled);
                self.adopt_snapshot(snapshot, cx);
                if cancelled {
                    self.set_notice("Scan cancelled.", Tone::Info, cx);
                }
                self.finish_startup_scan(&project_id, cx);
            }
            Ok(Err(error)) if error.code == ErrorCode::StaleRequest => {
                if depth_pending {
                    // The expected revocation from this window's own depth
                    // change is not a user-visible scan failure.
                    self.notice = None;
                } else {
                    self.set_notice(
                        "Project changed during the scan; the list will be reloaded.",
                        Tone::Error,
                        cx,
                    );
                    self.start_refresh(cx);
                }
            }
            Ok(Err(error)) => self.set_notice(
                format!("Project scan failed: {}", error.message),
                Tone::Error,
                cx,
            ),
            Err(error) if error == JobError::Shutdown => {}
            Err(error) => self.set_notice(job_error(error), Tone::Error, cx),
        }
        if depth_pending {
            self.scan_queue.clear();
            self.start_refresh(cx);
        } else {
            self.start_next_scan(cx);
        }
        self.start_next_names(cx);
        cx.notify();
    }

    fn finish_startup_scan(&mut self, project_id: &str, cx: &mut Context<Self>) {
        if self.pending_open_project.as_deref() != Some(project_id)
            || self.pending_open_repository.is_some()
        {
            return;
        }
        self.pending_open_project = None;
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .cloned()
        else {
            return;
        };
        let root = self.trees.get(project_id).and_then(|tree| {
            tree.repositories
                .iter()
                .find(|repository| repository.is_project_root && !repository.hidden)
                .map(|repository| repository.repository_id.clone())
        });
        if let Some(repository_id) = root {
            self.open_repository(project_id, &repository_id, cx);
            return;
        }
        if project.scan.state == ScanState::Complete && project.scan.cached_count == 0 {
            let depth = project.scan.max_depth.unwrap_or(self.depth);
            let name = project
                .alias
                .clone()
                .unwrap_or_else(|| project.display_name.clone());
            self.set_notice(
                format!(
                    "No repositories found under {name} (depth {depth}). If this folder is inside a repository, add the repository root instead; or increase the scan depth."
                ),
                Tone::Info,
                cx,
            );
        }
    }

    fn cancel_scan(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.active_scan.as_mut() else {
            return;
        };
        if self.read_only {
            self.scan_slot.request_cancel();
            active.cancel_notice = Some(StatusMessage {
                text: "Cancelling scan…".into(),
                tone: Tone::Info,
            });
            cx.notify();
            return;
        }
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
        // A filtered project can reveal its repositories without changing the
        // stored expanded flag, and hidden rows still display effective names.
        // Request names for every repository the panel can render.
        self.projects
            .iter()
            .filter(|project| self.display_expanded(project))
            .filter_map(|project| self.trees.get(&project.project_id))
            .flat_map(|tree| tree.repositories.iter())
            .map(|repository| repository.repo_key.clone())
            .collect()
    }

    fn start_next_names(&mut self, cx: &mut Context<Self>) {
        if self.read_only || self.name_inflight || self.active_scan.is_some() {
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
        // A save in flight owns the stored expansion order. Dropping a newer
        // click would let two writers race on the same store, so ignore toggles
        // until the current save settles. The UI keeps showing the accepted
        // value and a failed save still rolls back in its callback.
        if self.state_inflight && !self.read_only {
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        let previous = self.is_expanded(project);
        let next = !previous;
        self.expanded.insert(project_id.to_string(), next);
        if next {
            self.scan_if_needed(project_id, cx);
            self.ensure_tree(project_id, cx);
            self.start_next_names(cx);
        }
        cx.notify();
        if !self.read_only {
            self.persist_expanded(project_id, previous, next, cx);
        }
    }

    fn persist_expanded(
        &mut self,
        project_id: &str,
        previous: bool,
        next: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let id = project_id.to_string();
        let callback_id = project_id.to_string();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.state_inflight = true;
        self.state_slot.start(
            &jobs,
            cx,
            move |_| backend.update_expanded(&id, next),
            move |panel, result, cx| {
                panel.state_inflight = false;
                match result {
                    Ok(Ok(snapshot)) => {
                        panel.adopt_snapshot(snapshot, cx);
                        cx.notify();
                    }
                    Ok(Err(error)) => {
                        let current = panel.expanded.get(&callback_id).copied();
                        if current == Some(next) {
                            panel.expanded.insert(callback_id.clone(), previous);
                        }
                        panel.set_notice(
                            format!("Could not save the expanded state: {}", error.message),
                            Tone::Error,
                            cx,
                        );
                    }
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let current = panel.expanded.get(&callback_id).copied();
                        if current == Some(next) {
                            panel.expanded.insert(callback_id.clone(), previous);
                        }
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
            },
        );
    }

    fn rescan_project(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .cloned()
        else {
            return;
        };
        if project.status != ProjectStatus::Available {
            self.set_notice(
                "This project folder is missing or blocked; scanning is unavailable.",
                Tone::Info,
                cx,
            );
            return;
        }
        self.enqueue_scan(project_id.to_string(), cx);
        cx.notify();
    }

    fn request_remove(&mut self, project_id: &str, cx: &mut Context<Self>) {
        self.pending_remove = Some(project_id.to_string());
        cx.notify();
    }

    fn cancel_remove(&mut self, cx: &mut Context<Self>) {
        self.pending_remove = None;
        cx.notify();
    }

    fn start_remove(&mut self, project_id: &str, cx: &mut Context<Self>) {
        if self.action_busy {
            return;
        }
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let id = project_id.to_string();
        let removed_id = id.clone();
        self.action_busy = true;
        self.pending_remove = None;
        self.notice = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.action_slot.start(
            &jobs,
            cx,
            move |_| backend.remove_project(&id),
            move |panel, result, cx| {
                panel.action_busy = false;
                match result {
                    Ok(Ok(snapshot)) => {
                        panel.adopt_snapshot(snapshot, cx);
                        panel.expanded.remove(&removed_id);
                        panel.trees.remove(&removed_id);
                        panel.last_scan.remove(&removed_id);
                        panel.scan_queue.retain(|(id, _)| id != &removed_id);
                        panel.pending_open_project = None;
                        panel.set_notice(
                            "Project removed. Files on disk were not deleted.",
                            Tone::Success,
                            cx,
                        );
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Could not remove the project: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
            },
        );
        cx.notify();
    }

    fn change_depth(&mut self, delta: i8, cx: &mut Context<Self>) {
        if self.depth_busy || self.read_only {
            return;
        }
        let next = (i16::from(self.depth) + i16::from(delta))
            .clamp(i16::from(DEPTH_MIN), i16::from(DEPTH_MAX)) as u8;
        if next == self.depth {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.depth_busy = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.depth_slot.start(
            &jobs,
            cx,
            move |_| backend.set_scan_depth(next),
            |panel, result, cx| {
                panel.depth_busy = false;
                match result {
                    Ok(Ok(depth)) => {
                        panel.depth = depth;
                        panel.depth_loaded = true;
                        panel.app.update(cx, |state, cx| {
                            state.adopt_session_preferences(cx);
                        });
                        panel.schedule_depth_rescan(cx);
                        cx.notify();
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!(
                            "Could not change the discovery depth; it is still {}. {}",
                            panel.depth, error.message
                        ),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
            },
        );
        cx.notify();
    }

    fn schedule_depth_rescan(&mut self, cx: &mut Context<Self>) {
        // The depth worker already revoked and signalled the in-flight scan.
        // Keep its receiver until the worker releases the core slot.
        if self.active_scan.is_some() {
            self.depth_rescan_pending = true;
        } else {
            self.start_refresh(cx);
        }
        self.scan_queue.clear();
        cx.notify();
    }

    fn open_repository(&mut self, project_id: &str, repository_id: &str, cx: &mut Context<Self>) {
        // A hide/restore/order save owns the tree and may hide this row before
        // this open could publish. Wait for that owner to settle instead of
        // racing it, so the pre-publish hidden check stays meaningful.
        if self.state_inflight {
            self.set_notice("A sidebar change is still saving; try again.", Tone::Info, cx);
            return;
        }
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
        if same {
            self.open_slot.invalidate();
            self.pending_open_repository = None;
            self.app.update(cx, |state, cx| {
                if state.repo_session().is_some() {
                    state.refresh_now(cx);
                } else {
                    state.refresh_graph(cx);
                }
                state.set_repo_switch_pending(false, cx);
            });
            if !self.read_only {
                self.notice = None;
            }
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            self.app.update(cx, |state, cx| state.open_repo(path, cx));
            return;
        };
        let key = (project_id.to_string(), repository_id.to_string());
        if self.pending_open_repository.as_ref() == Some(&key) {
            return;
        }
        self.pending_open_repository = Some(key.clone());
        self.app
            .update(cx, |state, cx| state.set_repo_switch_pending(true, cx));
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        let project = project_id.to_string();
        let repository = repository_id.to_string();
        let callback_key = key.clone();
        self.open_slot.start(
            &jobs,
            cx,
            move |cancel| backend.open_project(&project, &repository, cancel),
            move |panel, result, cx| {
                // Hiding the exact row invalidates this slot and clears the
                // pending identity; a late worker result must be declined
                // instead of touching the switch or the core registry.
                if panel.pending_open_repository.as_ref() != Some(&callback_key) {
                    cx.notify();
                    return;
                }
                let row_openable = |panel: &ProjectTreePanel| {
                    panel
                        .trees
                        .get(&callback_key.0)
                        .and_then(|tree| {
                            tree.repositories
                                .iter()
                                .find(|repository| repository.repository_id == callback_key.1)
                        })
                        .is_some_and(|repository| !repository.hidden)
                };
                if !row_openable(panel) {
                    panel.pending_open_repository = None;
                    panel
                        .app
                        .update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                    panel.set_notice(
                        "The repository was hidden before it could open; nothing was switched.",
                        Tone::Info,
                        cx,
                    );
                    return;
                }
                panel.pending_open_repository = None;
                match result {
                    Ok(Ok(Some((service, candidate)))) => {
                        if candidate.root() != path {
                            panel.app.update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                            panel.set_notice("The registered repository path changed. Refresh the project tree and try again.", Tone::Error, cx);
                            return;
                        }
                        if panel.app.read_with(cx, |state, _| state.action_running()) {
                            panel.app.update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                            panel.set_notice("Wait for the current action before switching repositories.", Tone::Info, cx);
                            return;
                        }
                        // Recheck after the worker: the row could have become
                        // hidden while this result waited on the UI thread.
                        // Never admit a core binding for a hidden row.
                        if !row_openable(panel) {
                            panel.app.update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                            panel.set_notice(
                                "The repository was hidden before it could open; nothing was switched.",
                                Tone::Info,
                                cx,
                            );
                            return;
                        }
                        let opened = match service.publish_project_open(candidate) {
                            Ok(opened) => opened,
                            Err(error) => {
                                panel.app.update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                                panel.set_notice(format!("Could not open the repository: {}", error.message), Tone::Error, cx);
                                return;
                            }
                        };
                        let repo_id = opened.repo.repo_id;
                        panel.app.update(cx, |state, cx| {
                            state.open_session_repo(path.clone(), repo_id.clone(), None, cx);
                        });
                        let jobs = panel.app.read_with(cx, |state, _| state.jobs());
                        panel.watch_slot.start(&jobs, cx, move |cancel| {
                            if !cancel.is_cancelled() { service.restart_watcher(&repo_id); }
                        }, |_, _, _| {});
                        if !panel.read_only {
                            panel.notice = None;
                        }
                    }
                    Ok(Ok(None)) => {
                        // Same late-hidden recheck for the path-only fallback.
                        if !row_openable(panel) {
                            panel
                                .app
                                .update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                            panel.set_notice(
                                "The repository was hidden before it could open; nothing was switched.",
                                Tone::Info,
                                cx,
                            );
                            cx.notify();
                            return;
                        }
                        panel
                            .app
                            .update(cx, |state, cx| state.open_repo(path.clone(), cx));
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Could not open the repository: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(error) => panel.set_notice(job_error(error), Tone::Error, cx),
                }
                panel.app.update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
                cx.notify();
            },
        );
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

    /// The name used for Name sorting. Only a confirmed stored name may
    /// reorder rows; a pending or failed read keeps the filesystem name.
    fn sorting_name(&self, display_name: &str, key: &RepoKey) -> String {
        match self.names.get(key) {
            Some(entry) if entry.status == NameStatus::Confirmed => entry
                .name
                .clone()
                .unwrap_or_else(|| display_name.to_string()),
            _ => display_name.to_string(),
        }
    }

    fn project_name(&self, project: &ProjectInfo) -> String {
        project
            .alias
            .clone()
            .unwrap_or_else(|| project.display_name.clone())
    }

    fn query_lower(&self) -> String {
        self.query.to_lowercase()
    }

    fn project_matches(&self, project: &ProjectInfo, query: &str) -> bool {
        self.project_name(project).to_lowercase().contains(query)
            || project.display_path.to_lowercase().contains(query)
    }

    fn repository_matches(&self, repository: &RepositoryNode, query: &str) -> bool {
        let (name, _) = self.effective_name(&repository.display_name, &repository.repo_key);
        name.to_lowercase().contains(query)
            || repository.relative_path.to_lowercase().contains(query)
            || repository.display_path.to_lowercase().contains(query)
    }

    /// Repositories in the current per-project order, including hidden ones.
    /// Manual order is the stored core order; the derived modes are stable
    /// views over the same identities.
    fn visible_repository_ids_for(&self, tree: &ProjectTree, project_id: &str) -> Vec<String> {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return Vec::new();
        };
        self.visible_repositories(tree, project)
            .into_iter()
            .map(|repository| repository.repository_id.clone())
            .collect()
    }

    fn repository_sort_for(&self, project: &ProjectInfo) -> Option<RepoSort> {
        let sorts = self.sorts.as_ref()?;
        Some(sorts.get(&project.display_path).copied().unwrap_or_default())
    }

    fn ordered_repositories<'a>(
        &self,
        tree: &'a ProjectTree,
        project: &ProjectInfo,
    ) -> Vec<&'a RepositoryNode> {
        let mut repositories: Vec<&RepositoryNode> = tree.repositories.iter().collect();
        match self.repository_sort_for(project).unwrap_or_default() {
            RepoSort::Manual => {}
            RepoSort::Name => repositories.sort_by(|left, right| {
                let left_name = self.sorting_name(&left.display_name, &left.repo_key);
                let right_name = self.sorting_name(&right.display_name, &right.repo_key);
                left_name
                    .to_lowercase()
                    .cmp(&right_name.to_lowercase())
                    .then_with(|| left_name.cmp(&right_name))
                    .then_with(|| left.repo_key.as_str().cmp(right.repo_key.as_str()))
            }),
            RepoSort::FullPath => repositories.sort_by(|left, right| {
                left.display_path
                    .to_lowercase()
                    .cmp(&right.display_path.to_lowercase())
                    .then_with(|| left.display_path.cmp(&right.display_path))
                    .then_with(|| left.repo_key.as_str().cmp(right.repo_key.as_str()))
            }),
        }
        repositories
    }

    fn visible_repositories<'a>(
        &self,
        tree: &'a ProjectTree,
        project: &ProjectInfo,
    ) -> Vec<&'a RepositoryNode> {
        let query = self.query_lower();
        let project_matches = query.is_empty() || self.project_matches(project, &query);
        let all = self.ordered_repositories(tree, project);
        all.into_iter()
            .filter(|repository| !repository.hidden)
            .filter(|repository| project_matches || self.repository_matches(repository, &query))
            .collect()
    }

    fn hidden_repositories<'a>(
        &self,
        tree: &'a ProjectTree,
        project: &ProjectInfo,
    ) -> Vec<&'a RepositoryNode> {
        let query = self.query_lower();
        let project_matches = query.is_empty() || self.project_matches(project, &query);
        self.ordered_repositories(tree, project)
            .into_iter()
            .filter(|repository| repository.hidden)
            .filter(|repository| project_matches || self.repository_matches(repository, &query))
            .collect()
    }

    fn project_visible(&self, project: &ProjectInfo) -> bool {
        let query = self.query_lower();
        if query.is_empty() || self.project_matches(project, &query) {
            return true;
        }
        self.trees.get(&project.project_id).is_some_and(|tree| {
            tree.repositories
                .iter()
                .any(|repository| self.repository_matches(repository, &query))
        })
    }

    /// A project is expanded for display when the user expanded it. While a
    /// filter is active every visible project expands to reveal its matching
    /// repositories, without changing the stored expanded flag.
    fn display_expanded(&self, project: &ProjectInfo) -> bool {
        !self.query.is_empty() || self.is_expanded(project)
    }

    fn hidden_group_visible(&self, tree: &ProjectTree, project: &ProjectInfo) -> bool {
        let query = self.query_lower();
        let project_matches = query.is_empty() || self.project_matches(project, &query);
        tree.repositories.iter().any(|repository| {
            repository.hidden && (project_matches || self.repository_matches(repository, &query))
        })
    }

    fn visible_hidden_group_expanded(&self, project_id: &str) -> bool {
        // An active filter reveals its matching hidden rows; Escape restores
        // the user's stored group expansion without changing it.
        !self.query.is_empty()
            || self
                .hidden_group_expanded
                .get(project_id)
                .copied()
                .unwrap_or(false)
    }

    /// The exact keyboard-navigation rows, matching the rendered filter and
    /// order. Identities are full ids, never row indexes.
    fn visible_rows(&self) -> Vec<RowKey> {
        let mut rows = Vec::new();
        for project in self
            .projects
            .iter()
            .filter(|project| self.project_visible(project))
        {
            rows.push(RowKey::Project(project.project_id.clone()));
            if !self.display_expanded(project) {
                continue;
            }
            if let Some(tree) = self.trees.get(&project.project_id) {
                for repository in self.visible_repositories(tree, project) {
                    rows.push(RowKey::Repository {
                        project_id: project.project_id.clone(),
                        repository_id: repository.repository_id.clone(),
                    });
                }
                if self.hidden_group_visible(tree, project) {
                    rows.push(RowKey::HiddenGroup(project.project_id.clone()));
                    if self.visible_hidden_group_expanded(&project.project_id) {
                        for repository in self.hidden_repositories(tree, project) {
                            rows.push(RowKey::HiddenRepository {
                                project_id: project.project_id.clone(),
                                repository_id: repository.repository_id.clone(),
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.visible_rows().iter().position(|row| row == selected)
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let rows = self.visible_rows();
        if rows.is_empty() {
            self.selected = None;
            cx.notify();
            return;
        }
        let next = match self.selected_index() {
            Some(index) => (index as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
            None if delta >= 0 => 0,
            None => rows.len() - 1,
        };
        self.selected = Some(rows[next].clone());
        cx.notify();
    }

    fn selected_project_id(&self) -> Option<String> {
        match self.selected.as_ref()? {
            RowKey::Project(project_id)
            | RowKey::HiddenGroup(project_id)
            | RowKey::Repository { project_id, .. }
            | RowKey::HiddenRepository { project_id, .. } => Some(project_id.clone()),
        }
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.query.is_empty() && self.search_input.read(cx).value().is_empty() {
            window.focus(&self.body_focus);
            return;
        }
        self.search_input
            .update(cx, |input, cx| input.set_value("", cx));
        self.query.clear();
        self.request_search_inventories(cx);
        window.focus(&self.body_focus);
        cx.notify();
    }

    fn on_search_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                self.clear_search(window, cx);
                cx.stop_propagation();
            }
            // Arrows navigate the filtered rows without leaving the field, so
            // a user can type and then inspect matches from the keyboard.
            "up" => {
                self.move_selection(-1, cx);
                cx.stop_propagation();
            }
            "down" => {
                self.move_selection(1, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn on_body_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.alias_editor.is_some() {
            return;
        }
        let keystroke = &event.keystroke;
        if keystroke.modifiers.alt {
            match keystroke.key.as_str() {
                "up" => {
                    self.move_current_row(-1, cx);
                    cx.stop_propagation();
                }
                "down" => {
                    self.move_current_row(1, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        if keystroke.modifiers.platform || keystroke.modifiers.control {
            return;
        }
        match keystroke.key.as_str() {
            "up" => {
                self.move_selection(-1, cx);
                cx.stop_propagation();
            }
            "down" => {
                self.move_selection(1, cx);
                cx.stop_propagation();
            }
            "left" => {
                self.keyboard_collapse(cx);
                cx.stop_propagation();
            }
            "right" => {
                self.keyboard_expand(cx);
                cx.stop_propagation();
            }
            "enter" => {
                self.keyboard_activate(cx);
                cx.stop_propagation();
            }
            "escape" => {
                self.clear_search(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn keyboard_collapse(&mut self, cx: &mut Context<Self>) {
        match self.selected.clone() {
            Some(RowKey::Project(project_id)) => {
                let expanded = self
                    .projects
                    .iter()
                    .find(|project| project.project_id == project_id)
                    .is_some_and(|project| self.is_expanded(project));
                if expanded {
                    self.toggle_project(&project_id, cx);
                }
            }
            Some(RowKey::HiddenGroup(project_id)) => {
                self.hidden_group_expanded.insert(project_id, false);
                cx.notify();
            }
            Some(RowKey::Repository { project_id, .. }) => {
                self.selected = Some(RowKey::Project(project_id));
                cx.notify();
            }
            Some(RowKey::HiddenRepository { project_id, .. }) => {
                self.selected = Some(RowKey::HiddenGroup(project_id));
                cx.notify();
            }
            None => {}
        }
    }

    fn keyboard_expand(&mut self, cx: &mut Context<Self>) {
        match self.selected.clone() {
            Some(RowKey::Project(project_id)) => {
                let expanded = self
                    .projects
                    .iter()
                    .find(|project| project.project_id == project_id)
                    .is_some_and(|project| self.is_expanded(project));
                if !expanded {
                    self.toggle_project(&project_id, cx);
                }
            }
            Some(RowKey::HiddenGroup(project_id)) => {
                self.hidden_group_expanded.insert(project_id, true);
                cx.notify();
            }
            Some(RowKey::Repository { project_id, .. }) => {
                let collapsed = self
                    .projects
                    .iter()
                    .find(|project| project.project_id == project_id)
                    .is_some_and(|project| !self.is_expanded(project));
                if collapsed {
                    self.toggle_project(&project_id, cx);
                }
            }
            Some(RowKey::HiddenRepository { project_id, .. }) => {
                self.hidden_group_expanded.insert(project_id, true);
                cx.notify();
            }
            None => {}
        }
    }

    fn keyboard_activate(&mut self, cx: &mut Context<Self>) {
        match self.selected.clone() {
            Some(RowKey::Project(project_id)) => self.toggle_project(&project_id, cx),
            Some(RowKey::HiddenGroup(project_id)) => {
                let expanded = self.visible_hidden_group_expanded(&project_id);
                self.hidden_group_expanded.insert(project_id, !expanded);
                cx.notify();
            }
            Some(RowKey::Repository {
                project_id,
                repository_id,
            })
            | Some(RowKey::HiddenRepository {
                project_id,
                repository_id,
            }) => self.open_repository(&project_id, &repository_id, cx),
            None => {}
        }
    }

    fn start_load_sorts(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.sorts = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.sort_slot.start(
            &jobs,
            cx,
            move |_| backend.sidebar_sorts(),
            move |panel, result, cx| match result {
                Ok(Ok(sorts)) => {
                    panel.sorts = Some(sorts);
                    cx.notify();
                }
                Ok(Err(error)) => panel.set_notice(
                    format!(
                        "Could not load repository sort modes: {} Refresh to retry.",
                        error.message
                    ),
                    Tone::Error,
                    cx,
                ),
                Err(JobError::Shutdown) => {}
                Err(error) => panel.set_notice(job_error(error), Tone::Error, cx),
            },
        );
    }

    fn set_repository_sort(&mut self, project_id: &str, sort: RepoSort, cx: &mut Context<Self>) {
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if self.state_inflight {
            return;
        }
        let Some(project_path) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .map(|project| project.display_path.clone())
        else {
            return;
        };
        let Some(sorts) = &self.sorts else {
            self.set_notice(
                "Repository sort mode is unavailable. Refresh to retry.",
                Tone::Info,
                cx,
            );
            return;
        };
        let previous = sorts.get(&project_path).copied();
        self.menu = None;
        if previous.unwrap_or_default() == sort {
            cx.notify();
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let key = project_path.clone();
        let callback_project_id = project_id.to_string();
        self.state_inflight = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.state_slot.start(
            &jobs,
            cx,
            move |_| backend.set_sidebar_sort(&key, sort),
            move |panel, result, cx| {
                panel.state_inflight = false;
                match result {
                    Ok(Ok(())) => {
                        if let Some(sorts) = &mut panel.sorts {
                            sorts.insert(project_path, sort);
                        }
                        panel.hidden_group_expanded.remove(&callback_project_id);
                        cx.notify();
                    }
                    Ok(Err(error)) => {
                        panel.sorts = None;
                        panel.set_notice(
                            format!("Could not save the repository sort mode: {} Refresh to retry.", error.message),
                            Tone::Error,
                            cx,
                        );
                    }
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        panel.sorts = None;
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
            },
        );
    }

    fn full_project_order(&self) -> Vec<String> {
        self.projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect()
    }

    fn move_current_project(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(project_id) = self.selected_project_id() else {
            return;
        };
        let visible: Vec<String> = self
            .projects
            .iter()
            .filter(|project| self.project_visible(project))
            .map(|project| project.project_id.clone())
            .collect();
        let Some(index) = visible.iter().position(|id| id == &project_id) else {
            return;
        };
        let neighbor = (index as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
        if neighbor == index {
            return;
        }
        let target_id = visible[neighbor].clone();
        let order = self.full_project_order();
        let Some(target) = order.iter().position(|id| id == &target_id) else {
            return;
        };
        self.persist_project_order(&project_id, target, cx);
    }

    fn move_current_row(&mut self, delta: isize, cx: &mut Context<Self>) {
        match self.selected.clone() {
            Some(RowKey::Repository { .. }) => self.move_current_repository(delta, cx),
            Some(RowKey::Project(_)) | Some(RowKey::HiddenGroup(_)) => {
                self.move_current_project(delta, cx)
            }
            // Hidden rows do not participate in the manual order.
            Some(RowKey::HiddenRepository { .. }) | None => {}
        }
    }

    fn drop_project(&mut self, project_id: &str, target_id: &str, cx: &mut Context<Self>) {
        if project_id == target_id {
            return;
        }
        let order = self.full_project_order();
        let Some(target) = order.iter().position(|id| id == target_id) else {
            return;
        };
        self.persist_project_order(project_id, target, cx);
    }

    fn persist_project_order(
        &mut self,
        project_id: &str,
        target_index: usize,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if self.state_inflight {
            self.set_notice(
                "A sidebar change is still saving; try again.",
                Tone::Info,
                cx,
            );
            return;
        }
        let mut order = self.full_project_order();
        let Some(index) = order.iter().position(|id| id == project_id) else {
            return;
        };
        order.remove(index);
        let target = target_index.min(order.len());
        order.insert(target, project_id.to_string());
        if order == self.full_project_order() {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.state_inflight = true;
        self.menu = None;
        self.notice = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.state_slot.start(
            &jobs,
            cx,
            move |_| backend.reorder_projects(&order),
            |panel, result, cx| {
                panel.state_inflight = false;
                match result {
                    Ok(Ok(snapshot)) => {
                        panel.adopt_snapshot(snapshot, cx);
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Could not save the project order: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn drop_repository(
        &mut self,
        drag_project: &str,
        drag_repository: &str,
        target_project: &str,
        target_repository: &str,
        cx: &mut Context<Self>,
    ) {
        if drag_project != target_project || drag_repository == target_repository {
            return;
        }
        let Some(tree) = self.trees.get(target_project) else {
            return;
        };
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == target_project)
        else {
            return;
        };
        // A derived sort is a view over the same identities. A drag cannot
        // define an order while Name/FullPath decides the sequence, and it
        // must never flip the stored mode to Manual as a side effect.
        if self.repository_sort_for(project) != Some(RepoSort::Manual) {
            self.set_notice(
                "Switch this project to Manual sort before dragging repositories.",
                Tone::Info,
                cx,
            );
            return;
        }
        let mut visible: Vec<String> = self
            .visible_repositories(tree, project)
            .into_iter()
            .map(|repository| repository.repository_id.clone())
            .collect();
        let Some(from) = visible.iter().position(|id| id == drag_repository) else {
            return;
        };
        let Some(target) = visible.iter().position(|id| id == target_repository) else {
            return;
        };
        visible.remove(from);
        let insert_at = if from < target {
            target.saturating_sub(1) + 1
        } else {
            target
        };
        visible.insert(insert_at.min(visible.len()), drag_repository.to_string());
        self.persist_repository_order(target_project, &visible, cx);
    }

    fn move_current_repository(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(RowKey::Repository {
            project_id,
            repository_id,
        }) = self.selected.clone()
        else {
            return;
        };
        let Some(tree) = self.trees.get(&project_id) else {
            return;
        };
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        if self.repository_sort_for(project) != Some(RepoSort::Manual) {
            self.set_notice(
                "Switch this project to Manual sort before reordering repositories.",
                Tone::Info,
                cx,
            );
            return;
        }
        let mut visible: Vec<String> = self
            .visible_repositories(tree, project)
            .into_iter()
            .map(|repository| repository.repository_id.clone())
            .collect();
        let Some(index) = visible.iter().position(|id| id == &repository_id) else {
            return;
        };
        let neighbor = (index as isize + delta).clamp(0, visible.len() as isize - 1) as usize;
        if neighbor == index {
            return;
        }
        visible.swap(index, neighbor);
        self.persist_repository_order(&project_id, &visible, cx);
    }

    /// Persist a new Manual order from the caller-visible repository order.
    /// Hidden rows keep their stored slots, so hiding never scrambles the
    /// visible sequence and the core receives every repository id once.
    fn persist_repository_order(
        &mut self,
        project_id: &str,
        visible_order: &[String],
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if self.state_inflight {
            self.set_notice(
                "A sidebar change is still saving; try again.",
                Tone::Info,
                cx,
            );
            return;
        }
        if !self.query.is_empty() {
            self.set_notice(
                "Clear the search filter before reordering repositories.",
                Tone::Info,
                cx,
            );
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return;
        };
        // Reordering only defines the Manual sequence. A derived mode keeps
        // its stored mode and never rewrites it as a reorder side effect.
        if self.repository_sort_for(project) != Some(RepoSort::Manual) {
            self.set_notice(
                "Switch this project to Manual sort before reordering repositories.",
                Tone::Info,
                cx,
            );
            return;
        }
        let Some(tree) = self.trees.get(project_id) else {
            return;
        };
        let current_visible: Vec<String> = self.visible_repository_ids_for(tree, project_id);
        let visible = visible_order.to_vec();
        if visible == current_visible {
            // No visible move: never flip a derived sort to Manual silently.
            return;
        }
        let mut slots = visible.into_iter();
        let order: Vec<String> = tree
            .repositories
            .iter()
            .map(|repository| {
                if repository.hidden {
                    repository.repository_id.clone()
                } else {
                    slots
                        .next()
                        .unwrap_or_else(|| repository.repository_id.clone())
                }
            })
            .collect();
        if order
            == tree
                .repositories
                .iter()
                .map(|r| r.repository_id.clone())
                .collect::<Vec<_>>()
        {
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        // The mode file already says Manual here; only the order is written.
        // A rejected order therefore leaves the stored mode untouched.
        let id = project_id.to_string();
        self.state_inflight = true;
        self.menu = None;
        self.notice = None;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.state_slot.start(
            &jobs,
            cx,
            move |_| backend.reorder_repositories(&id, &order),
            move |panel, result, cx| {
                panel.state_inflight = false;
                match result {
                    Ok(Ok(snapshot)) => {
                        panel.adopt_snapshot(snapshot, cx);
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Could not save the repository order: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
                cx.notify();
            },
        );
        cx.notify();
    }

    fn set_repository_hidden(
        &mut self,
        project_id: &str,
        repository_id: &str,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        if self.state_inflight {
            self.set_notice(
                "A sidebar change is still saving; try again.",
                Tone::Info,
                cx,
            );
            return;
        }
        if hidden {
            let target_path = self
                .trees
                .get(project_id)
                .and_then(|tree| {
                    tree.repositories
                        .iter()
                        .find(|repository| repository.repository_id == repository_id)
                })
                .and_then(|repository| path_from_repo_key(&repository.repo_key));
            let key = (project_id.to_string(), repository_id.to_string());
            let pending_same = self.pending_open_repository.as_ref() == Some(&key);
            if pending_same {
                // Cancel only the exact pending open; its late result is
                // declined by the callback identity check.
                self.open_slot.invalidate();
                self.pending_open_repository = None;
                self.app
                    .update(cx, |state, cx| state.set_repo_switch_pending(false, cx));
            }
            let current = target_path
                .is_some_and(|path| self.app.read_with(cx, |state, _| state.requested_path() == path));
            if !pending_same && current {
                // The view and registry already show this row as open; hiding
                // it now would leave the graph bound to a hidden repository.
                self.set_notice(
                    "The repository that is currently open cannot be hidden. Open another repository first.",
                    Tone::Info,
                    cx,
                );
                return;
            }
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        self.state_inflight = true;
        self.menu = None;
        self.notice = None;
        if hidden {
            self.selected = Some(RowKey::HiddenGroup(project_id.to_string()));
        }
        let project = project_id.to_string();
        let repository = repository_id.to_string();
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        let write_backend = backend.clone();
        let write_project = project.clone();
        let write_repository = repository.clone();
        let success = if hidden {
            "Repository hidden. Its folder was not changed."
        } else {
            "Repository restored."
        };
        self.state_slot.start(
            &jobs,
            cx,
            move |_| write_backend.set_repository_hidden(&write_project, &write_repository, hidden),
            move |panel, result, cx| {
                let (failure, stale) = match result {
                    Ok(Ok(snapshot)) if snapshot.list.revision >= panel.list_revision => {
                        panel.state_inflight = false;
                        panel.adopt_snapshot(snapshot, cx);
                        panel.set_notice(success, Tone::Success, cx);
                        return;
                    }
                    Ok(Ok(_)) => ("The sidebar has a newer project list.".into(), true),
                    Ok(Err(error)) => (error.message, error.code == ErrorCode::StaleRequest),
                    Err(JobError::Shutdown) => {
                        panel.state_inflight = false;
                        return;
                    }
                    Err(error) => (job_error(error), false),
                };
                // Core may commit before rechecking the active repository stamp.
                // Keep this mutation slot until an authoritative read settles;
                // do not retry the write or interfere with the unrelated open.
                let jobs = panel.app.read_with(cx, |state, _| state.jobs());
                let read_project = project.clone();
                panel.state_slot.start(
                    &jobs,
                    cx,
                    move |_| backend.tree(&read_project),
                    move |panel, result, cx| {
                        panel.state_inflight = false;
                        let refreshed = match result {
                            Ok(Ok(snapshot)) if snapshot.list.revision >= panel.list_revision => {
                                panel.adopt_snapshot(snapshot, cx);
                                true
                            }
                            _ => false,
                        };
                        let confirmed = refreshed
                            && panel.trees.get(&project).is_some_and(|tree| {
                                tree.repositories.iter().any(|row| {
                                    row.repository_id == repository && row.hidden == hidden
                                })
                            });
                        if confirmed && stale {
                            panel.set_notice(success, Tone::Success, cx);
                        } else {
                            let detail = if confirmed {
                                "The tree reflects the requested visibility. "
                            } else if !refreshed {
                                "Refresh to verify the repository visibility. "
                            } else {
                                "The tree does not show the requested visibility. "
                            };
                            panel.set_notice(format!("{detail}{failure}"), Tone::Error, cx);
                        }
                    },
                );
            },
        );
        cx.notify();
    }

    fn request_rename(&mut self, project_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            self.set_notice(in_use_message(), Tone::Info, cx);
            return;
        }
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
            .cloned()
        else {
            return;
        };
        let initial = project
            .alias
            .clone()
            .unwrap_or_else(|| project.display_name.clone());
        let input = cx.new(|cx| {
            TextInput::with_selector(initial, "Display name", "treering-sidebar-alias-input", cx)
        });
        let generation = self.alias_generation.wrapping_add(1);
        self.alias_generation = generation;
        self.alias_editor = Some(AliasEditor {
            project_id: project_id.to_string(),
            input: input.clone(),
            saving: false,
            generation,
        });
        self.menu = None;
        window.focus(&input.read(cx).focus_handle());
        cx.notify();
    }

    fn commit_alias(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.alias_editor.as_mut() else {
            return;
        };
        if editor.saving {
            return;
        }
        // The alias save shares the one `state_slot` with hide, restore,
        // expansion, project reorder and repository reorder. Replacing an
        // in-flight owner would drop its callback and leave `state_inflight`
        // stuck, so every writer takes this same guard before starting.
        if self.state_inflight {
            self.set_notice("A sidebar change is still saving; try again.", Tone::Info, cx);
            return;
        }
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let text = editor.input.read(cx).value();
        let alias = if text.trim().is_empty() {
            None
        } else {
            Some(text)
        };
        editor.saving = true;
        let generation = editor.generation;
        let project = editor.project_id.clone();
        // The editor keeps its text until the save settles, but the body
        // regains focus so navigation is not trapped in a stale field.
        window.focus(&self.body_focus);
        self.state_inflight = true;
        let jobs = self.app.read_with(cx, |state, _| state.jobs());
        self.state_slot.start(
            &jobs,
            cx,
            move |_| backend.update_alias(&project, alias),
            move |panel, result, cx| {
                panel.state_inflight = false;
                // Settle only the editor that issued this save. A later editor
                // opened while this callback was queued keeps its text and
                // saving flag instead of being cleared by a stale save.
                let editor = panel
                    .alias_editor
                    .as_mut()
                    .filter(|editor| editor.generation == generation);
                let editor_project = editor.map(|editor| {
                    editor.saving = false;
                    editor.project_id.clone()
                });
                let Some(editor_project) = editor_project else {
                    // The originating editor is gone; the snapshot still
                    // belongs to this window, so apply it and keep the notice
                    // tied to this save.
                    if let Ok(Ok(snapshot)) = result {
                        panel.adopt_snapshot(snapshot, cx);
                    }
                    cx.notify();
                    return;
                };
                match result {
                    Ok(Ok(snapshot)) => {
                        let cleared = snapshot
                            .list
                            .projects
                            .iter()
                            .find(|project| project.project_id == editor_project)
                            .is_some_and(|project| project.alias.is_none());
                        panel.adopt_snapshot(snapshot, cx);
                        panel.alias_editor = None;
                        panel.set_notice(
                            if cleared {
                                "Alias cleared; the folder name is shown again."
                            } else {
                                "Project renamed. Files on disk were not changed."
                            },
                            Tone::Success,
                            cx,
                        );
                    }
                    Ok(Err(error)) => panel.set_notice(
                        format!("Could not save the project name: {}", error.message),
                        Tone::Error,
                        cx,
                    ),
                    Err(JobError::Shutdown) => {}
                    Err(error) => {
                        let text = job_error(error);
                        panel.set_notice(text, Tone::Error, cx);
                    }
                }
            },
        );
        cx.notify();
    }

    fn cancel_alias(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.alias_editor.take().is_some() {
            window.focus(&self.body_focus);
            cx.notify();
        }
    }

    fn on_alias_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.keystroke.modifiers.modified() {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" => {
                self.commit_alias(window, cx);
                cx.stop_propagation();
            }
            "escape" => {
                self.cancel_alias(window, cx);
                cx.stop_propagation();
            }
            _ => {}
        }
    }

    fn toggle_hidden_group(&mut self, project_id: &str, cx: &mut Context<Self>) {
        let expanded = self
            .hidden_group_expanded
            .get(project_id)
            .copied()
            .unwrap_or(false);
        self.hidden_group_expanded
            .insert(project_id.to_string(), !expanded);
        cx.notify();
    }
}

/// Narrow inspection seam for the dedicated headless T13 target. The panel
/// stays feature-private; these helpers only expose the user-visible filter,
/// order and selection state the integration test asserts on.
#[cfg(test)]
#[allow(dead_code)] // the sidebar_more target uses this seam; project_tree does not
impl ProjectTreePanel {
    pub(super) fn query(&self) -> &str {
        &self.query
    }

    pub(super) fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub(super) fn project_count(&self) -> usize {
        self.projects.len()
    }

    pub(super) fn body_focus_handle(&self) -> FocusHandle {
        self.body_focus.clone()
    }

    pub(super) fn visible_project_ids(&self) -> Vec<String> {
        self.projects
            .iter()
            .filter(|project| self.project_visible(project))
            .map(|project| project.project_id.clone())
            .collect()
    }

    pub(super) fn project_order(&self) -> Vec<String> {
        self.projects
            .iter()
            .map(|project| project.project_id.clone())
            .collect()
    }

    pub(super) fn project_display_order(&self) -> Vec<String> {
        self.projects
            .iter()
            .map(|project| self.project_name(project))
            .collect()
    }

    pub(super) fn project_id_by_name(&self, name: &str) -> Option<String> {
        self.projects
            .iter()
            .find(|project| project.display_name == name)
            .map(|project| project.project_id.clone())
    }

    pub(super) fn repository_sort(&self, project_id: &str) -> RepoSort {
        self.projects
            .iter()
            .find(|project| project.project_id == project_id)
            .and_then(|project| self.repository_sort_for(project))
            .unwrap_or_default()
    }

    /// Mirrors the render-time gate that installs repository drag/drop
    /// handlers. `repository_sort` alone cannot tell a loaded Manual mode from
    /// a sort file that has not been delivered yet; the project must also be
    /// expanded with a visible repository row.
    pub(super) fn repository_drag_ready(&self, project_id: &str) -> bool {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return false;
        };
        self.sorts.is_some()
            && self.repository_sort_for(project) == Some(RepoSort::Manual)
            && self.is_expanded(project)
            && !self.read_only
            && !self.state_inflight
            && self.query.is_empty()
            && self.trees.get(project_id).is_some_and(|tree| {
                tree.repositories
                    .iter()
                    .any(|repository| !repository.hidden)
            })
    }

    pub(super) fn sorts_loaded(&self) -> bool {
        self.sorts.is_some()
    }

    pub(super) fn alias_editor_open(&self) -> bool {
        self.alias_editor.is_some()
    }

    pub(super) fn alias(&self, project_id: &str) -> Option<String> {
        self.projects
            .iter()
            .find(|project| project.project_id == project_id)
            .and_then(|project| project.alias.clone())
    }

    pub(super) fn state_settled(&self) -> bool {
        !self.state_inflight && !self.action_busy
    }

    pub(super) fn selected_row_is_project(&self, project_id: &str) -> bool {
        matches!(&self.selected, Some(RowKey::Project(id)) if id == project_id)
    }

    pub(super) fn selected_row_is_repository(&self, project_id: &str, repository_id: &str) -> bool {
        matches!(
            &self.selected,
            Some(RowKey::Repository { project_id: selected_project, repository_id: selected_repo })
                if selected_project == project_id && selected_repo == repository_id
        )
    }

    pub(super) fn visible_repository_ids(&self, project_id: &str) -> Vec<String> {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return Vec::new();
        };
        let Some(tree) = self.trees.get(project_id) else {
            return Vec::new();
        };
        self.visible_repositories(tree, project)
            .into_iter()
            .map(|repository| repository.repository_id.clone())
            .collect()
    }

    pub(super) fn visible_repository_names(&self, project_id: &str) -> Vec<String> {
        let Some(project) = self
            .projects
            .iter()
            .find(|project| project.project_id == project_id)
        else {
            return Vec::new();
        };
        let Some(tree) = self.trees.get(project_id) else {
            return Vec::new();
        };
        self.visible_repositories(tree, project)
            .into_iter()
            .map(|repository| {
                self.effective_name(&repository.display_name, &repository.repo_key)
                    .0
            })
            .collect()
    }

    pub(super) fn hidden_repository_keys(&self, project_id: &str) -> Vec<String> {
        self.trees
            .get(project_id)
            .map(|tree| {
                tree.repositories
                    .iter()
                    .filter(|repository| repository.hidden)
                    .map(|repository| repository.repo_key.as_str().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn repository_key(&self, project_id: &str, repository_id: &str) -> Option<String> {
        self.trees.get(project_id).and_then(|tree| {
            tree.repositories
                .iter()
                .find(|repository| repository.repository_id == repository_id)
                .map(|repository| repository.repo_key.as_str().to_string())
        })
    }

    pub(super) fn hidden_repository_ids(&self, project_id: &str) -> Vec<String> {
        if !self
            .projects
            .iter()
            .any(|project| project.project_id == project_id)
        {
            return Vec::new();
        }
        let Some(tree) = self.trees.get(project_id) else {
            return Vec::new();
        };
        tree.repositories
            .iter()
            .filter(|repository| repository.hidden)
            .map(|repository| repository.repository_id.clone())
            .collect()
    }

    pub(super) fn names_settled(&self) -> bool {
        !self.name_inflight
            && self
                .names
                .values()
                .all(|entry| entry.status == NameStatus::Confirmed)
    }

    pub(super) fn hidden_group_total(&self, project_id: &str) -> usize {
        self.trees
            .get(project_id)
            .map(|tree| {
                tree.repositories
                    .iter()
                    .filter(|repository| repository.hidden)
                    .count()
            })
            .unwrap_or_default()
    }

    pub(super) fn visible_row_keys(&self) -> Vec<String> {
        self.visible_rows()
            .into_iter()
            .map(|row| match row {
                RowKey::Project(id) => format!("project:{id}"),
                RowKey::Repository {
                    project_id,
                    repository_id,
                } => format!("repo:{project_id}:{repository_id}"),
                RowKey::HiddenGroup(id) => format!("hidden:{id}"),
                RowKey::HiddenRepository {
                    project_id,
                    repository_id,
                } => format!("hidden-repo:{project_id}:{repository_id}"),
            })
            .collect()
    }

    pub(super) fn hidden_group_expanded(&self, project_id: &str) -> bool {
        self.hidden_group_expanded
            .get(project_id)
            .copied()
            .unwrap_or(false)
    }

    pub(super) fn open_repository_for_test(
        &mut self,
        project_id: &str,
        repository_id: &str,
        cx: &mut Context<Self>,
    ) {
        self.open_repository(project_id, repository_id, cx);
    }

    pub(super) fn state_inflight_for_test(&self) -> bool {
        self.state_inflight
    }

    pub(super) fn notice_text_for_test(&self) -> Option<String> {
        self.notice.as_ref().map(|notice| notice.text.clone())
    }

    pub(super) fn pending_open_repository_for_test(&self) -> Option<(String, String)> {
        self.pending_open_repository.clone()
    }

    pub(super) fn alias_editor_generation_for_test(&self) -> Option<u64> {
        self.alias_editor.as_ref().map(|editor| editor.generation)
    }

    pub(super) fn query_for_test(&self) -> &str {
        &self.query
    }

    pub(super) fn inventory_state_for_test(
        &self,
    ) -> (Option<String>, usize, Vec<String>, Vec<String>) {
        (
            self.inventory_inflight.clone(),
            self.inventory_queue.len(),
            self.trees.keys().cloned().collect(),
            self
                .projects
                .iter()
                .map(|project| {
                    format!(
                        "{:?}/expanded={}/cached={}/state={:?}",
                        project.project_id,
                        project.expanded,
                        project.scan.cached_count,
                        project.scan.state
                    )
                })
                .collect(),
        )
    }

    pub(super) fn is_expanded_for_test(&self, project_id: &str) -> bool {
        self.projects
            .iter()
            .find(|project| project.project_id == project_id)
            .is_some_and(|project| self.is_expanded(project))
    }

    pub(super) fn scan_queue_len_for_test(&self) -> usize {
        self.scan_queue.len()
    }

    pub(super) fn active_scan_project_for_test(&self) -> Option<String> {
        self
            .active_scan
            .as_ref()
            .map(|scan| scan.key.project_id.clone())
    }
}

fn observe_activation_event(
    panel: &mut ProjectTreePanel,
    window: &mut Window,
    cx: &mut Context<ProjectTreePanel>,
) {
    if !window.is_window_active() {
        return;
    }
    if !panel.activation_seen {
        panel.activation_seen = true;
        return;
    }
    panel.focus_regained(cx);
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

        let mut header_controls = div().flex().items_center().gap_1();
        if self.backend.is_some() {
            let depth_button = |label: &'static str, id: &'static str, delta: i8| {
                div()
                    .id(id)
                    .debug_selector(move || id.to_string())
                    .px_1()
                    .rounded_sm()
                    .text_color(if self.depth_busy {
                        rgb(FAINT)
                    } else {
                        rgb(ACCENT)
                    })
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.change_depth(delta, cx);
                    }))
            };
            if !self.read_only {
                header_controls =
                    header_controls.child(depth_button("−", "treering-project-tree-depth-dec", -1));
            }
            header_controls = header_controls.child(
                div()
                    .debug_selector(|| "treering-project-tree-depth".to_string())
                    .text_color(rgb(DIM))
                    .child(SharedString::from(format!("Depth {}", self.depth))),
            );
            if !self.read_only {
                header_controls =
                    header_controls.child(depth_button("+", "treering-project-tree-depth-inc", 1));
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
                .child(header_controls),
        );
        if self.read_only {
            root = root.child(
                div()
                    .debug_selector(|| "treering-project-tree-read-only".to_string())
                    .h(px(24.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .text_color(rgb(WARNING))
                    .child(SharedString::from(in_use_message())),
            );
        }

        if self.backend.is_some() && (self.initialized || !self.loading) {
            let mut controls = div().flex().items_center().gap_1().h(px(24.0)).px_2();
            if self.initialized && !self.read_only {
                controls = controls.child(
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
                            "+ Add project folder"
                        })
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_add(cx))),
                );
            }
            controls = controls.child(
                div()
                    .id("pt-refresh")
                    .debug_selector(|| "treering-project-tree-refresh".to_string())
                    .px_1()
                    .rounded_sm()
                    .text_color(rgb(DIM))
                    .child("Refresh")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.start_refresh(cx))),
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
            root = root.child(controls);
        }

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

        // The search field is a persistent entity so typing focus, selection and
        // IME state survive every filtered repaint.
        if self.backend.is_some() {
            let search = self.search_input.clone();
            root = root.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_2()
                    .py_1()
                    .on_key_down(cx.listener(Self::on_search_key_down))
                    .child(div().flex_1().min_w_0().child(search))
                    .child(
                        div()
                            .id("pt-search-clear")
                            .debug_selector(|| "treering-sidebar-search-clear".to_string())
                            .px_1()
                            .rounded_sm()
                            .text_color(if self.query.is_empty() {
                                rgb(FAINT)
                            } else {
                                rgb(DIM)
                            })
                            .child("×")
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.clear_search(window, cx);
                            })),
                    ),
            );
        }

        let body_focus = self.body_focus.clone();
        let mut body = div()
            .id("pt-body")
            .debug_selector(|| "treering-project-tree-body".to_string())
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .py_1()
            .track_focus(&body_focus)
            .key_context("ProjectTree")
            .on_key_down(cx.listener(Self::on_body_key_down))
            .on_mouse_down(MouseButton::Left, {
                let focus = body_focus.clone();
                move |_, window, _| window.focus(&focus)
            });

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
                    .child(if self.loading {
                        "Loading projects…"
                    } else {
                        "The project list is unavailable. Select Refresh to try again."
                    }),
            );
        } else if self.projects.is_empty() {
            if self.read_only {
                body = body.child(
                    div()
                        .debug_selector(|| "treering-project-tree-empty-help".to_string())
                        .px_2()
                        .py_2()
                        .text_color(rgb(DIM))
                        .child("No saved project folders are visible in this window."),
                );
            } else {
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .px_2()
                        .py_2()
                        .child(
                            div()
                                .id("pt-add-empty")
                                .debug_selector(|| "treering-project-tree-add-empty".to_string())
                                .w_full()
                                .px_2()
                                .py_2()
                                .rounded_sm()
                                .bg(rgb(0x2b3644))
                                .text_color(rgb(ACCENT))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("Add project folder")
                                .on_click(
                                    cx.listener(|this, _: &ClickEvent, _, cx| this.start_add(cx)),
                                ),
                        )
                        .child(
                            div()
                                .debug_selector(|| "treering-project-tree-empty-help".to_string())
                                .text_color(rgb(DIM))
                                .child(
                                    "Add a folder; TreeRing finds the Git repositories inside it.",
                                ),
                        ),
                );
            }
        }

        let query = self.query_lower();
        let visible_projects = self
            .projects
            .iter()
            .filter(|project| self.project_visible(project))
            .collect::<Vec<_>>();
        if self.initialized && !self.projects.is_empty() && visible_projects.is_empty() {
            body = body.child(
                div()
                    .debug_selector(|| "treering-project-tree-no-matches".to_string())
                    .px_2()
                    .py_2()
                    .text_color(rgb(DIM))
                    .child(SharedString::from(format!(
                        "No projects or repositories match \u{201c}{}\u{201d}.",
                        self.query
                    ))),
            );
        }
        for project in visible_projects {
            let project_id = project.project_id.clone();
            let expanded = self.display_expanded(project);
            let display_name = self.project_name(project);

            let chip = match &self.active_scan {
                Some(active) if active.key.project_id == project_id => "scanning".to_string(),
                _ => scan_label(project),
            };
            let pending_remove_here =
                self.pending_remove.as_deref() == Some(project.project_id.as_str());
            let selected_here = matches!(
                &self.selected,
                Some(RowKey::Project(id)) if id == &project_id
            );
            let menu_here = matches!(
                &self.menu,
                Some(RowMenu::Project(id)) if id == &project_id
            );
            let sorting = self.repository_sort_for(project);
            let mut row = div()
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
                .bg(if selected_here {
                    rgb(SELECTED_BG)
                } else {
                    rgb(ROW_BG)
                })
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener({
                        let menu_id = project_id.clone();
                        move |this: &mut Self, _: &MouseDownEvent, window, cx| {
                            this.selected = Some(RowKey::Project(menu_id.clone()));
                            this.menu = Some(RowMenu::Project(menu_id.clone()));
                            window.focus(&this.body_focus);
                            cx.notify();
                        }
                    }),
                )
                .on_click(cx.listener({
                    let toggle_id = project_id.clone();
                    move |this, _: &ClickEvent, window, cx| {
                        this.selected = Some(RowKey::Project(toggle_id.clone()));
                        this.menu = None;
                        window.focus(&this.body_focus);
                        this.toggle_project(&toggle_id, cx);
                    }
                }))
                .on_drag(
                    DragProject {
                        project_id: project_id.clone(),
                        label: SharedString::from(display_name.clone()),
                    },
                    |drag, _, _, cx| {
                        cx.new(|_| DragPreview {
                            label: drag.label.clone(),
                        })
                    },
                )
                .on_drop::<DragProject>(cx.listener({
                    let target = project_id.clone();
                    move |this, drag: &DragProject, _, cx| {
                        this.drop_project(&drag.project_id, &target, cx);
                    }
                }))
                .child(if expanded { "\u{25be}" } else { "\u{25b8}" })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(SharedString::from(display_name)),
                )
                .child(div().text_color(rgb(DIM)).child(SharedString::from(chip)));
            if !pending_remove_here {
                let pid_rescan = project_id.clone();
                let pid_remove = project_id.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("pt-rescan-{project_id}")))
                        .debug_selector({
                            let id = project_id.clone();
                            move || format!("treering-project-tree-rescan-{id}")
                        })
                        .px_1()
                        .rounded_sm()
                        .text_color(rgb(DIM))
                        .child("Rescan")
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.rescan_project(&pid_rescan, cx);
                        })),
                );
                if !self.read_only {
                    row = row.child(
                        div()
                            .id(SharedString::from(format!("pt-remove-{project_id}")))
                            .debug_selector({
                                let id = project_id.clone();
                                move || format!("treering-project-tree-remove-{id}")
                            })
                            .px_1()
                            .rounded_sm()
                            .text_color(rgb(WARNING))
                            .child("Remove\u{2026}")
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.request_remove(&pid_remove, cx);
                            })),
                    );
                }
            }
            body = body.child(row);
            if menu_here {
                let mut menu = div()
                    .debug_selector({
                        let id = project_id.clone();
                        move || format!("treering-project-tree-menu-project-{id}")
                    })
                    .pl(px(28.0))
                    .pr_2()
                    .py_1()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(rgb(TEXT));
                if self.read_only {
                    menu = menu.child(
                        div()
                            .text_color(rgb(DIM))
                            .child("Project changes are disabled in this window."),
                    );
                }
                if !self.read_only {
                    let rename_id = project_id.clone();
                    menu = menu.child(
                        div()
                            .id(SharedString::from(format!("pt-rename-{project_id}")))
                            .debug_selector({
                                let id = project_id.clone();
                                move || format!("treering-project-tree-rename-{id}")
                            })
                            .px_1()
                            .rounded_sm()
                            .bg(rgb(0x2b3644))
                            .text_color(rgb(ACCENT))
                            .child("Rename\u{2026}")
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.request_rename(&rename_id, window, cx);
                            })),
                    );
                    for (sort, suffix) in [
                        (RepoSort::Manual, "manual"),
                        (RepoSort::Name, "name"),
                        (RepoSort::FullPath, "full-path"),
                    ] {
                        let sort_id = project_id.clone();
                        menu = menu.child(
                            div()
                                .id(SharedString::from(format!("pt-sort-{suffix}-{project_id}")))
                                .debug_selector({
                                    let id = project_id.clone();
                                    let suffix = suffix.to_string();
                                    move || format!("treering-project-tree-sort-{suffix}-{id}")
                                })
                                .px_1()
                                .rounded_sm()
                                .when(sorting == Some(sort), |item| {
                                    item.bg(rgb(0x2b3644)).text_color(rgb(ACCENT))
                                })
                                .child(SharedString::from(sort.label()))
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.set_repository_sort(&sort_id, sort, cx);
                                })),
                        );
                    }
                }
                body = body.child(menu);
            }
            if let Some(editor) = &self.alias_editor
                && editor.project_id == project_id
            {
                let input = editor.input.clone();
                let save_id = project_id.clone();
                let cancel_id = project_id.clone();
                body = body.child(
                    div()
                        .debug_selector({
                            let id = project_id.clone();
                            move || format!("treering-project-tree-alias-editor-{id}")
                        })
                        .pl(px(28.0))
                        .pr_2()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_1()
                        .on_key_down(cx.listener(Self::on_alias_key_down))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(div().flex_1().min_w_0().child(input))
                        .child(
                            div()
                                .id(SharedString::from(format!("pt-alias-save-{save_id}")))
                                .debug_selector({
                                    let id = save_id.clone();
                                    move || format!("treering-project-tree-alias-save-{id}")
                                })
                                .px_1()
                                .rounded_sm()
                                .bg(rgb(0x2b3644))
                                .text_color(rgb(SUCCESS))
                                .child("Save")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.commit_alias(window, cx);
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("pt-alias-cancel-{cancel_id}")))
                                .debug_selector({
                                    let id = cancel_id.clone();
                                    move || format!("treering-project-tree-alias-cancel-{id}")
                                })
                                .px_1()
                                .rounded_sm()
                                .text_color(rgb(DIM))
                                .child("Cancel")
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.cancel_alias(window, cx);
                                })),
                        ),
                );
            }
            if pending_remove_here {
                let confirm_id = project_id.clone();
                let cancel_id = project_id.clone();
                body = body.child(
                    div()
                        .pl(px(28.0))
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .text_color(rgb(TEXT))
                                .child("Remove this project folder from TreeRing?"),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!(
                                    "pt-confirm-remove-{confirm_id}"
                                )))
                                .debug_selector({
                                    let id = confirm_id.clone();
                                    move || format!("treering-project-tree-confirm-remove-{id}")
                                })
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .bg(rgb(ERROR))
                                .text_color(rgb(0x111827))
                                .child("Remove")
                                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                    this.start_remove(&confirm_id, cx);
                                })),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("pt-cancel-remove-{cancel_id}")))
                                .debug_selector({
                                    let id = cancel_id.clone();
                                    move || format!("treering-project-tree-cancel-remove-{id}")
                                })
                                .px_2()
                                .py_0p5()
                                .rounded_sm()
                                .text_color(rgb(DIM))
                                .child("Cancel")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.cancel_remove(cx);
                                })),
                        ),
                );
            }

            if !expanded {
                continue;
            }
            match self.trees.get(&project.project_id) {
                Some(tree) => {
                    let visible = self.visible_repositories(tree, project);
                    let hidden = self.hidden_repositories(tree, project);
                    let hidden_total = tree
                        .repositories
                        .iter()
                        .filter(|repository| repository.hidden)
                        .count();
                    let hidden_group_visible = self.hidden_group_visible(tree, project);
                    if visible.is_empty() && !hidden_group_visible {
                        body = body.child(div().pl(px(28.0)).py_1().text_color(rgb(FAINT)).child(
                            SharedString::from(if query.is_empty() {
                                "No repositories in this range."
                            } else {
                                "No repositories match this filter."
                            }),
                        ));
                    }
                    for repository in visible {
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

                        let selected_repo = matches!(
                            &self.selected,
                            Some(RowKey::Repository { project_id, repository_id })
                                if project_id == &pid && repository_id == &rid
                        );
                        let menu_repo = matches!(
                            &self.menu,
                            Some(RowMenu::Repository { project_id, repository_id })
                                if project_id == &pid && repository_id == &rid
                        );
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
                            .bg(if selected_repo || current {
                                rgb(SELECTED_BG)
                            } else {
                                rgb(PANEL_BG)
                            })
                            .text_color(if current { rgb(ACCENT) } else { rgb(TEXT) })
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener({
                                    let pid = pid.clone();
                                    let rid = rid.clone();
                                    move |this: &mut Self, _: &MouseDownEvent, window, cx| {
                                        this.selected = Some(RowKey::Repository {
                                            project_id: pid.clone(),
                                            repository_id: rid.clone(),
                                        });
                                        this.menu = Some(RowMenu::Repository {
                                            project_id: pid.clone(),
                                            repository_id: rid.clone(),
                                        });
                                        window.focus(&this.body_focus);
                                        cx.notify();
                                    }
                                }),
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                this.selected = Some(RowKey::Repository {
                                    project_id: pid.clone(),
                                    repository_id: rid.clone(),
                                });
                                this.menu = None;
                                window.focus(&this.body_focus);
                                this.open_repository(&pid, &rid, cx);
                            }))
                            .when(
                                sorting == Some(RepoSort::Manual)
                                    && !self.read_only
                                    && !self.state_inflight
                                    && self.query.is_empty(),
                                |row| {
                                    row.on_drag(
                                        DragRepository {
                                            project_id: project.project_id.clone(),
                                            repository_id: repository_id.clone(),
                                            label: SharedString::from(name.clone()),
                                        },
                                        |drag, _, _, cx| {
                                            cx.new(|_| DragPreview {
                                                label: drag.label.clone(),
                                            })
                                        },
                                    )
                                    .on_drop::<DragRepository>(cx.listener({
                                        let pid = project.project_id.clone();
                                        let rid = repository_id.clone();
                                        move |this, drag: &DragRepository, _, cx| {
                                            this.drop_repository(
                                                &drag.project_id,
                                                &drag.repository_id,
                                                &pid,
                                                &rid,
                                                cx,
                                            );
                                        }
                                    }))
                                },
                            )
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
                                        move || {
                                            format!("treering-project-tree-name-unconfirmed-{rid}")
                                        }
                                    })
                                    .text_color(rgb(WARNING))
                                    .child("name unconfirmed"),
                            );
                        }
                        body = body.child(repo_row);
                        if menu_repo {
                            let hide_id = repository_id.clone();
                            let hide_pid = project.project_id.clone();
                            if self.read_only {
                                body = body.child(
                                    div()
                                        .debug_selector({
                                            let pid = hide_pid.clone();
                                            let rid = hide_id.clone();
                                            move || {
                                                format!(
                                                    "treering-project-tree-menu-repo-{pid}-{rid}"
                                                )
                                            }
                                        })
                                        .pl(px(44.0))
                                        .pr_2()
                                        .py_1()
                                        .text_color(rgb(DIM))
                                        .child("Repository changes are disabled in this window."),
                                );
                            } else {
                                body = body.child(
                                    div()
                                        .debug_selector({
                                            let pid = hide_pid.clone();
                                            let rid = hide_id.clone();
                                            move || {
                                                format!(
                                                    "treering-project-tree-menu-repo-{pid}-{rid}"
                                                )
                                            }
                                        })
                                        .pl(px(44.0))
                                        .pr_2()
                                        .py_1()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id(SharedString::from(format!(
                                                    "pt-hide-{hide_id}"
                                                )))
                                                .debug_selector({
                                                    let rid = hide_id.clone();
                                                    move || {
                                                        format!("treering-project-tree-hide-{rid}")
                                                    }
                                                })
                                                .px_1()
                                                .rounded_sm()
                                                .bg(rgb(0x2b3644))
                                                .text_color(rgb(WARNING))
                                                .child("Hide repository")
                                                .on_click(cx.listener(
                                                    move |this, _: &ClickEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.set_repository_hidden(
                                                            &hide_pid, &hide_id, true, cx,
                                                        );
                                                    },
                                                )),
                                        ),
                                );
                            }
                        }
                    }
                    if hidden_group_visible {
                        let group_expanded = self.visible_hidden_group_expanded(&project_id);
                        let group_selected = matches!(
                            &self.selected,
                            Some(RowKey::HiddenGroup(id)) if id == &project_id
                        );
                        body = body.child(
                            div()
                                .id(SharedString::from(format!("pt-hidden-group-{project_id}")))
                                .debug_selector({
                                    let id = project_id.clone();
                                    move || format!("treering-project-tree-hidden-group-{id}")
                                })
                                .h(px(ROW_HEIGHT))
                                .flex()
                                .items_center()
                                .gap_1()
                                .pl(px(28.0))
                                .pr_2()
                                .bg(if group_selected {
                                    rgb(SELECTED_BG)
                                } else {
                                    rgb(PANEL_BG)
                                })
                                .text_color(rgb(DIM))
                                .on_click(cx.listener({
                                    let id = project_id.clone();
                                    move |this, _: &ClickEvent, window, cx| {
                                        this.selected = Some(RowKey::HiddenGroup(id.clone()));
                                        this.menu = None;
                                        window.focus(&this.body_focus);
                                        this.toggle_hidden_group(&id, cx);
                                    }
                                }))
                                .child(if group_expanded {
                                    "\u{25be}"
                                } else {
                                    "\u{25b8}"
                                })
                                .child(SharedString::from(format!("Hidden ({hidden_total})"))),
                        );
                        if group_expanded {
                            for repository in hidden {
                                let repository_id = repository.repository_id.clone();
                                let repo_key = repository.repo_key.clone();
                                let display = repository.display_name.clone();
                                let (name, _) = self.effective_name(&display, &repo_key);
                                let pid = project.project_id.clone();
                                let rid = repository_id.clone();
                                body = body.child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "pt-hidden-{repository_id}"
                                        )))
                                        .debug_selector({
                                            let pid = pid.clone();
                                            let rid = rid.clone();
                                            move || {
                                                format!(
                                                    "treering-project-tree-hidden-repo-{pid}-{rid}"
                                                )
                                            }
                                        })
                                        .h(px(ROW_HEIGHT))
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .pl(px(44.0))
                                        .pr_2()
                                        .text_color(rgb(FAINT))
                                        .on_mouse_down(MouseButton::Right, cx.listener({
                                            let pid = pid.clone();
                                            let rid = rid.clone();
                                            move |this: &mut Self, _: &MouseDownEvent, window, cx| {
                                                this.selected = Some(RowKey::HiddenRepository {
                                                    project_id: pid.clone(),
                                                    repository_id: rid.clone(),
                                                });
                                                window.focus(&this.body_focus);
                                                cx.notify();
                                            }
                                        }))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .child(SharedString::from(name)),
                                        )
                                        .child(if self.read_only {
                                            div()
                                                .text_color(rgb(DIM))
                                                .child("Restore is disabled")
                                                .into_any_element()
                                        } else {
                                            div()
                                                .id(SharedString::from(format!(
                                                    "pt-restore-{repository_id}"
                                                )))
                                                .debug_selector({
                                                    let pid = pid.clone();
                                                    let rid = rid.clone();
                                                    move || {
                                                        format!(
                                                            "treering-project-tree-restore-{pid}-{rid}"
                                                        )
                                                    }
                                                })
                                                .px_1()
                                                .rounded_sm()
                                                .text_color(rgb(ACCENT))
                                                .child("Restore")
                                                .on_click(cx.listener(
                                                    move |this, _: &ClickEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.set_repository_hidden(
                                                            &pid, &rid, false, cx,
                                                        );
                                                    },
                                                ))
                                                .into_any_element()
                                        }),
                                );
                            }
                        }
                    }
                }
                None => {
                    let text = if project.scan.state == ScanState::Scanning
                        || self
                            .active_scan
                            .as_ref()
                            .is_some_and(|active| active.key.project_id == project.project_id)
                    {
                        "Scanning\u{2026}".to_string()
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

    fn mount_panel_paused<'a>(
        cx: &'a mut TestAppContext,
        state: Entity<AppState>,
        backend: Arc<dyn ProjectTreeBackend>,
    ) -> (Entity<ProjectTreePanel>, &'a mut VisualTestContext) {
        cx.add_window_view(move |_, cx| ProjectTreePanel::new_paused(state, Some(backend), cx))
    }

    fn load_panel(cx: &mut VisualTestContext, panel: &Entity<ProjectTreePanel>) {
        wait_for(cx, panel, |panel| panel.initialized);
    }

    fn state_for(cx: &mut TestAppContext) -> Entity<AppState> {
        cx.new(|cx| AppState::new("initial".into(), Jobs::default(), cx))
    }

    fn fixture_graph(label: &str) -> crate::data::RepoGraph {
        use crate::data::{CommitRow, GraphLayout, RepoGraph};
        let hash = "a".repeat(40);
        let layout = GraphLayout::from_commits([(hash.clone(), Vec::new())], false).unwrap();
        RepoGraph {
            repo_label: label.to_string(),
            path: label.to_string(),
            head: Some(hash.clone()),
            commits: vec![CommitRow {
                hash,
                parents: Vec::new(),
                subject: "fixture".to_string(),
                author: "Fixture".to_string(),
                date: 1_700_000_000,
                refs: Vec::new(),
            }],
            layout,
            more_commits_available: false,
            refs: Vec::new(),
        }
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
        depth_error: bool,
        depth_calls: AtomicUsize,
        scan_inflight: AtomicBool,
        scan_starts: AtomicUsize,
        busy_starts: AtomicUsize,
        expanded_calls: AtomicUsize,
        after_depth: Mutex<Option<ProjectSnapshot>>,
        revoke_scan_on_depth: bool,
        browse_only: bool,
        last_expanded: Mutex<Option<bool>>,
        expanded_gate: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
    }

    struct ScanInflightGuard<'a> {
        flag: &'a AtomicBool,
    }

    impl Drop for ScanInflightGuard<'_> {
        fn drop(&mut self) {
            self.flag.store(false, Ordering::SeqCst);
        }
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
                depth_error: false,
                depth_calls: AtomicUsize::new(0),
                scan_inflight: AtomicBool::new(false),
                scan_starts: AtomicUsize::new(0),
                busy_starts: AtomicUsize::new(0),
                expanded_calls: AtomicUsize::new(0),
                after_depth: Mutex::new(None),
                revoke_scan_on_depth: false,
                browse_only: false,
                last_expanded: Mutex::new(None),
                expanded_gate: Mutex::new(None),
            }
        }

        fn with_names(mut self, warning: bool, retry_confirmed: bool) -> Self {
            self.names_warning = warning;
            self.names_retry_confirmed = retry_confirmed;
            self
        }

        fn with_depth_error(mut self) -> Self {
            self.depth_error = true;
            self
        }

        fn with_depth_rescan(self, after_depth: ProjectSnapshot) -> Self {
            *self.after_depth.lock().unwrap() = Some(after_depth);
            self
        }

        fn with_revoked_scan(mut self) -> Self {
            self.revoke_scan_on_depth = true;
            self
        }
    }

    impl ProjectTreeBackend for FakeBackend {
        fn read_only(&self) -> bool {
            self.browse_only
        }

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

        fn add_path(&self, _path: PathBuf) -> Result<AddProjectResult, AppError> {
            unimplemented!("fake backend test fixtures add explicitly")
        }

        fn update_expanded(
            &self,
            _project_id: &str,
            expanded: bool,
        ) -> Result<ProjectSnapshot, AppError> {
            self.expanded_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_expanded.lock().unwrap() = Some(expanded);
            if let Some((started, release)) = self.expanded_gate.lock().unwrap().take() {
                let _ = started.send(());
                let _ = release.recv_timeout(Duration::from_secs(10));
            }
            Ok(self.initial.lock().unwrap().clone())
        }

        fn remove_project(&self, _project_id: &str) -> Result<ProjectSnapshot, AppError> {
            Ok(self.after_scan.lock().unwrap().clone())
        }

        fn scan_depth(&self) -> Result<u8, AppError> {
            Ok(3)
        }

        fn set_scan_depth(&self, depth: u8) -> Result<u8, AppError> {
            self.depth_calls.fetch_add(1, Ordering::SeqCst);
            if self.depth_error {
                return Err(AppError::new(
                    "",
                    ErrorCode::StorageFailed,
                    "fixture depth write failed",
                    true,
                ));
            }
            *self.initial.lock().unwrap() = self
                .after_depth
                .lock()
                .unwrap()
                .as_ref()
                .cloned()
                .unwrap_or_else(|| self.initial.lock().unwrap().clone());
            if self.revoke_scan_on_depth && self.scan_inflight.load(Ordering::SeqCst) {
                self.cancelled.store(true, Ordering::SeqCst);
            }
            Ok(depth)
        }

        fn scan(
            &self,
            request: ScanRequest,
            control: Arc<ScanControl>,
            cancel: CancelToken,
        ) -> Result<ProjectSnapshot, AppError> {
            // A real core scan claims a single publication slot. A replacement
            // admitted while one is in flight is refused as Busy; the fixture
            // models that contract so the panel cannot hide the race.
            if self.scan_inflight.swap(true, Ordering::SeqCst) {
                self.busy_starts.fetch_add(1, Ordering::SeqCst);
                return Err(AppError::new(
                    "",
                    ErrorCode::Busy,
                    "已有项目扫描正在进行",
                    true,
                ));
            }
            let _guard = ScanInflightGuard {
                flag: &self.scan_inflight,
            };
            self.scan_starts.fetch_add(1, Ordering::SeqCst);
            // Cancellation is per scan in core; a replacement starts clean.
            self.cancelled.store(false, Ordering::SeqCst);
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
            if self.revoke_scan_on_depth && self.cancelled.load(Ordering::SeqCst) {
                return Err(AppError::new(
                    "",
                    ErrorCode::StaleRequest,
                    "项目扫描已过期",
                    true,
                ));
            }
            if self.cancelled.load(Ordering::SeqCst) || (self.browse_only && cancel.is_cancelled())
            {
                Ok(self.after_scan.lock().unwrap().clone())
            } else if self.after_depth.lock().unwrap().is_some() {
                Ok(self.after_depth.lock().unwrap().clone().unwrap())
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
        wait_for_state(cx, &state, |state| state.requested_path() == expected);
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
            data.join("preferences-v1.json"),
            br#"{"version":1,"discovery":{"scanDepth":0}}"#,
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
    fn browse_scan_can_be_cancelled(cx: &mut TestAppContext) {
        let project = |generation, state, reason| {
            project_info(
                "project_1",
                "fixture",
                "/fixture",
                true,
                generation,
                scan_info(generation, state, 0, reason),
            )
        };
        let initial = snapshot(1, vec![project(0, ScanState::Unscanned, None)], None);
        let cancelled = snapshot(
            2,
            vec![project(
                1,
                ScanState::Cancelled,
                Some(ScanReason::Cancelled),
            )],
            None,
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut fake =
            FakeBackend::new(initial, cancelled, Some(started_tx), Some(release_rx), None);
        fake.browse_only = true;
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, Arc::new(fake));
        load_panel(cx, &panel);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("browse scan started");
        cx.run_until_parked();
        click(cx, "treering-project-tree-cancel");
        release_tx.send(()).unwrap();
        wait_for(cx, &panel, |panel| {
            panel.active_scan.is_none() && panel.projects[0].scan.state == ScanState::Cancelled
        });
        assert!(cx.debug_bounds("treering-project-tree-read-only").is_some());
    }

    #[gpui::test]
    fn cancel_before_scan_admission_is_queued_only_until_settlement(cx: &mut TestAppContext) {
        let initial = snapshot(1, Vec::new(), None);
        let fake = Arc::new(FakeBackend::new(initial.clone(), initial, None, None, None));
        let state = state_for(cx);
        let (panel, cx) = mount_panel_paused(cx, state, fake.clone());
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
                search_only: false,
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
        let panel = cx.new(|cx| ProjectTreePanel::new_paused(state, Some(first), cx));
        panel.update(cx, |panel, cx| {
            panel.action_busy = true;
            panel.start_add_worker(lease, project, 0, cx);
        });
        wait_started.recv_timeout(Duration::from_secs(5)).unwrap();
        let weak = panel.downgrade();
        drop(panel);
        cx.update(|_| {});
        assert!(weak.upgrade().is_none(), "worker must outlive the panel");

        let second = CoreBackend::new(data.clone());
        let admission = second.initialize();
        release.send(()).unwrap();
        jobs.join_after_exit();
        assert!(
            admission.is_ok(),
            "a second window browses while the picker worker holds the writer"
        );
        assert!(
            ProjectTreeBackend::read_only(&second),
            "the worker-held writer makes the second window read-only"
        );
        assert_eq!(
            second.remove_project("project_anything").unwrap_err().code,
            ErrorCode::Busy,
            "the browse-only window cannot write"
        );
        // The picker worker held the writer until release; once it has
        // finished, a fresh backend can take the lease and sees the add.
        let third = CoreBackend::new(data);
        assert_eq!(third.initialize().unwrap().list.projects.len(), 1);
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
        let (panel, cx) = mount_panel_paused(cx, state, fake.clone());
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
                search_only: false,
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
    fn fresh_profile_shows_add_folder_call_to_action(cx: &mut TestAppContext) {
        let temp = TempDir::new("lazy");
        let data = temp.path.join("data");
        let backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);

        wait_for(cx, &panel, |panel| panel.initialized);
        assert!(panel.read_with(cx, |panel, _| panel.projects.is_empty()));
        assert!(
            data.join("writer.lock").exists(),
            "mounting must acquire the lifetime writer lock"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-add").is_some(),
            "a fresh profile must show the Add project folder action"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-add-empty").is_some(),
            "a fresh profile must show the prominent empty-state call to action"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-empty-help")
                .is_some(),
            "a fresh profile must explain what adding a folder does"
        );
    }

    #[gpui::test]
    fn launch_without_path_autoloads_saved_projects_and_scans_expanded(cx: &mut TestAppContext) {
        let temp = TempDir::new("autoload");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        let repo = project_root.join("repo");
        init_repo(&repo);
        {
            let seed = Arc::new(CoreBackend::new(data.clone()));
            seed.initialize().unwrap();
            let lease = seed.begin_picker().unwrap();
            assert!(matches!(
                lease.add_selected(project_root.clone()).unwrap(),
                AddProjectResult::Added { .. }
            ));
        }

        let backend = Arc::new(CoreBackend::new(data));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state.clone(), backend);

        wait_for(cx, &panel, |panel| {
            panel.initialized
                && panel.projects.len() == 1
                && panel.projects[0].scan.state == ScanState::Complete
                && panel.active_scan.is_none()
                && !panel.name_inflight
        });
        let (project_id, repository) = panel.read_with(cx, |panel, _| {
            let project = &panel.projects[0];
            let tree = panel
                .trees
                .get(&project.project_id)
                .expect("the expanded tree must be read");
            assert_eq!(tree.repositories.len(), 1);
            (project.project_id.clone(), tree.repositories[0].clone())
        });
        assert_eq!(repository.display_name, "repo");
        assert!(
            cx.debug_bounds("treering-project-tree-add").is_some(),
            "startup must not require the Load projects click"
        );

        click(
            cx,
            leaked(format!(
                "treering-project-tree-repo-{project_id}-{}",
                repository.repository_id
            )),
        );
        let expected = fs::canonicalize(&repo).unwrap();
        wait_for_state(cx, &state, |state| state.requested_path() == expected);
    }

    #[gpui::test]
    fn cli_non_repository_folder_is_registered_scanned_and_not_opened(cx: &mut TestAppContext) {
        let temp = TempDir::new("cli-folder");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        let repo = project_root.join("nested").join("repo");
        init_repo(&repo);

        let backend = Arc::new(CoreBackend::new(data));
        let state =
            cx.new(|cx| AppState::new_launch(Some(project_root.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), backend);

        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.initialized
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.has_repo()),
            false,
            "a non-repository folder must not be opened"
        );
        let (tree_len, relative) = panel.read_with(cx, |panel, _| {
            let project = &panel.projects[0];
            let tree = panel
                .trees
                .get(&project.project_id)
                .expect("the expanded tree must be read");
            (
                tree.repositories.len(),
                tree.repositories[0].relative_path.clone(),
            )
        });
        assert_eq!(tree_len, 1, "the nested repository must be listed");
        assert_eq!(relative, "nested/repo");
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice
                .as_ref()
                .is_some_and(|notice| notice.text.contains("Project added"))),
            "registration must be visible"
        );
    }

    #[gpui::test]
    fn cli_repository_root_is_registered_and_opened(cx: &mut TestAppContext) {
        let temp = TempDir::new("cli-root");
        let data = temp.path.join("data");
        let repo = temp.path.join("repo");
        init_repo(&repo);
        let expected = fs::canonicalize(&repo).unwrap();

        let backend = Arc::new(CoreBackend::new(data));
        let state = cx.new(|cx| AppState::new_launch(Some(repo.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), backend);

        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.initialized
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
        });
        wait_for_state(cx, &state, |state| {
            state.has_repo() && state.requested_path() == expected.as_path()
        });
        assert!(
            panel.read_with(cx, |panel, _| {
                panel.trees.values().all(|tree| {
                    tree.repositories.iter().all(|repository| {
                        repository.is_project_root && repository.relative_path == "."
                    })
                })
            }),
            "the folder itself is the repository root"
        );
    }

    #[gpui::test]
    fn cli_path_already_registered_reuses_project(cx: &mut TestAppContext) {
        let temp = TempDir::new("cli-reuse");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        init_repo(&project_root);
        let expected_root = fs::canonicalize(&project_root).unwrap();

        // One backend instance seeds and then serves the panel: project ids are
        // recomputed by the store loader on every `CoreBackend::new`, so only
        // the same store instance keeps a comparable registered id.
        let backend: Arc<CoreBackend> = Arc::new(CoreBackend::new(data.clone()));
        let seed_backend = backend.clone();
        backend.initialize().expect("seed writer must load");
        let registered_id = {
            let lease = seed_backend.begin_picker().expect("seed picker lease");
            match lease
                .add_selected(project_root.clone())
                .expect("seed registration")
            {
                AddProjectResult::Added {
                    project_id,
                    existing,
                    ..
                } => {
                    assert!(!existing, "the fixture must seed a new registration");
                    project_id
                }
                AddProjectResult::Cancelled {} => {
                    panic!("the fixture picker selection must not be cancelled")
                }
            }
        };
        let state =
            cx.new(|cx| AppState::new_launch(Some(project_root.clone()), Jobs::default(), cx));
        let panel_backend = backend.clone();
        let (panel, cx) = mount_panel(cx, state.clone(), panel_backend);

        // Wait for the whole startup callback chain: the startup add, its scan
        // and the follow-up repository open must all settle before judging.
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.initialized
                && panel.projects.len() == 1
                && panel.pending_open_project.is_none()
                && panel.pending_open_repository.is_none()
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
                && panel
                    .trees
                    .get(&panel.projects[0].project_id)
                    .is_some_and(|tree| {
                        tree.repositories.len() == 1 && tree.repositories[0].relative_path == "."
                    })
        });

        // Settled inventory: exactly one project, reused original id and path.
        let panel_project = panel.read_with(cx, |panel, _| panel.projects[0].clone());
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.projects.len()),
            1,
            "the startup path must reuse one project, not register a duplicate"
        );
        assert_eq!(
            panel_project.project_id, registered_id,
            "the startup path must reuse the original registered project id"
        );
        assert_eq!(
            panel_project.display_path,
            expected_root.to_string_lossy(),
            "the reused project must keep the originally registered path"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            None,
            "the settled startup callback must not report an error"
        );
        assert!(
            state.read_with(cx, |state, _| state.requested_path()
                == expected_root.as_path()),
            "the settled startup callback must open the reused project's root repository"
        );

        // Independent registry inventory through the core's own lease: exactly
        // the seed registration survives, same id and same path.
        let service = backend.service_for_test();
        let lease = service.begin_project_operation().unwrap();
        let snapshot = service.list_projects(&lease, None).unwrap();
        assert_eq!(
            snapshot.list.projects.len(),
            1,
            "the registry must contain exactly the one seeded project"
        );
        assert_eq!(
            snapshot.list.projects[0].project_id, registered_id,
            "the registry must keep the original project id"
        );
        assert_eq!(
            snapshot.list.projects[0].display_path,
            expected_root.to_string_lossy(),
            "the registry must keep the original project path"
        );

        // Browsing a settled existing project may persist the scan's discovered
        // repository order, so the file is not expected to stay byte-identical.
        // It must still hold exactly one registration: a reuse must never append
        // a second project entry for the same path.
        let store_text = String::from_utf8(fs::read(data.join("project-tree.json")).unwrap())
            .expect("project store must be UTF-8 JSON");
        assert_eq!(
            store_text.matches("\"root\":").count(),
            1,
            "the store must keep exactly one persisted project after reuse"
        );
    }

    #[gpui::test]
    fn nested_repositories_within_depth_are_listed_and_linked_worktrees_hidden(
        cx: &mut TestAppContext,
    ) {
        let temp = TempDir::new("nested");
        let data = temp.path.join("data");
        let root = temp.path.join("root");
        fs::create_dir_all(&root).unwrap();
        init_repo(&root.join("a"));
        init_repo(&root.join("b").join("c"));
        // A linked worktree at root/a/.worktree/x must not appear.
        let linked = root.join("a").join(".worktree").join("x");
        fs::create_dir_all(linked.parent().unwrap()).unwrap();
        git(
            &root.join("a"),
            &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
        );
        // A repository below depth 3 must not appear.
        let deep = root
            .join("deep")
            .join("one")
            .join("two")
            .join("three")
            .join("repo");
        init_repo(&deep);

        let backend = Arc::new(CoreBackend::new(data));
        let state = cx.new(|cx| AppState::new_launch(Some(root.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), backend);

        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.initialized
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && !panel.name_inflight
                && panel.projects[0].scan.state == ScanState::Complete
        });
        let (paths, root_count) = panel.read_with(cx, |panel, _| {
            let project = &panel.projects[0];
            let tree = panel.trees.get(&project.project_id).expect("tree");
            (
                tree.repositories
                    .iter()
                    .filter(|repository| !repository.hidden)
                    .map(|repository| repository.relative_path.clone())
                    .collect::<Vec<_>>(),
                tree.repositories
                    .iter()
                    .filter(|repository| !repository.hidden && repository.is_project_root)
                    .count(),
            )
        });
        assert!(
            paths.iter().any(|path| path == "a"),
            "a discovered repository must be listed: {paths:?}"
        );
        assert!(
            paths.iter().any(|path| path == "b/c"),
            "a nested discovered repository must be listed: {paths:?}"
        );
        assert_eq!(root_count, 0, "root is not itself a repository");
        assert!(
            !paths
                .iter()
                .any(|path| path.to_string().contains(".worktree")),
            "linked worktrees must not appear: {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.to_string().contains("deep")),
            "a repository below the scan depth must not appear: {paths:?}"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.has_repo()),
            false,
            "a non-repository folder must not be opened"
        );
    }

    #[gpui::test]
    fn empty_scan_explains_next_step(cx: &mut TestAppContext) {
        let temp = TempDir::new("empty-scan");
        let data = temp.path.join("data");
        let root = temp.path.join("empty-project");
        fs::create_dir_all(&root).unwrap();

        let backend = Arc::new(CoreBackend::new(data));
        let state = cx.new(|cx| AppState::new_launch(Some(root.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state, backend);

        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.initialized
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice.text.contains("No repositories found under")
                    && notice.text.contains("depth 3")
                    && notice.text.contains(
                        "If this folder is inside a repository, add the repository root instead",
                    )
                    && notice.text.contains("increase the scan depth")
            })),
            "an empty scan must explain both next steps"
        );
    }

    #[gpui::test]
    fn linked_worktree_cli_root_reports_the_core_reason(cx: &mut TestAppContext) {
        let temp = TempDir::new("linked-cli");
        let data = temp.path.join("data");
        let repo = temp.path.join("repo");
        init_repo(&repo);
        let linked = temp.path.join("linked");
        git(
            &repo,
            &["worktree", "add", "-q", linked.to_str().unwrap(), "HEAD"],
        );

        let backend = Arc::new(CoreBackend::new(data));
        let state = cx.new(|cx| AppState::new_launch(Some(linked.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), backend);
        wait_for(cx, &panel, |panel| {
            !panel.action_busy && !panel.loading && panel.notice.is_some()
        });
        let notice = panel.read_with(cx, |panel, _| {
            panel
                .notice
                .as_ref()
                .map(|notice| notice.text.clone())
                .unwrap()
        });
        assert!(
            notice.contains("linked worktree") || notice.contains("链接工作区"),
            "the core's linked-worktree reason must be shown verbatim: {notice}"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            Some(notice),
            "the graph area must show the same registration reason"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.projects.is_empty()),
            "a linked worktree must not be registered as a project"
        );
    }

    #[gpui::test]
    fn expanded_state_survives_restart(cx: &mut TestAppContext) {
        let temp = TempDir::new("expanded");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        init_repo(&project_root.join("repo"));

        let first_backend = Arc::new(CoreBackend::new(data.clone()));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, first_backend.clone());
        panel.update(cx, |panel, _| {
            panel.pick_override = Some(project_root.clone())
        });
        load_panel(cx, &panel);
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        let project_id = panel.read_with(cx, |panel, _| panel.projects[0].project_id.clone());
        let row = leaked(format!("treering-project-tree-project-{project_id}"));
        click(cx, row);
        wait_for(cx, &panel, |panel| {
            panel
                .expanded
                .get(&panel.projects[0].project_id)
                .is_some_and(|expanded| !expanded)
        });
        wait_for(cx, &panel, |panel| !panel.state_inflight);
        cx.update(|window, _| window.remove_window());
        cx.run_until_parked();
        drop(panel);
        drop(first_backend);

        let second_backend = Arc::new(CoreBackend::new(data));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, second_backend);
        wait_for(cx, &panel, |panel| {
            panel.initialized && panel.projects.len() == 1
        });
        assert!(
            panel.read_with(cx, |panel, _| {
                !panel
                    .expanded
                    .get(&panel.projects[0].project_id)
                    .copied()
                    .unwrap_or(panel.projects[0].expanded)
            }),
            "the collapsed state must be stored, not only kept in memory"
        );
        assert!(
            panel.read_with(cx, |panel, _| {
                panel.last_scan.contains_key(&panel.projects[0].project_id)
            }),
            "startup seeding must make staleness measurable"
        );
    }

    #[gpui::test]
    fn remove_project_keeps_current_graph_and_files(cx: &mut TestAppContext) {
        let temp = TempDir::new("remove");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        let repo = project_root.join("repo");
        init_repo(&repo);

        let backend = Arc::new(CoreBackend::new(data));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state.clone(), backend);
        panel.update(cx, |panel, _| {
            panel.pick_override = Some(project_root.clone())
        });
        load_panel(cx, &panel);
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        let project_id = panel.read_with(cx, |panel, _| panel.projects[0].project_id.clone());
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        let path = state.read_with(cx, |state, _| state.requested_path().to_path_buf());
        let remove = leaked(format!("treering-project-tree-remove-{project_id}"));
        click(cx, remove);
        assert!(
            panel.read_with(cx, |panel, _| panel.pending_remove.is_some()),
            "removal must ask for confirmation"
        );
        let confirm = leaked(format!("treering-project-tree-confirm-remove-{project_id}"));
        click(cx, confirm);
        wait_for(cx, &panel, |panel| {
            !panel.action_busy && panel.projects.is_empty()
        });
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice.text.contains("Files on disk were not deleted")
            })),
            "removal must not delete files"
        );
        assert!(project_root.join("repo").join(".git").exists());
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision,
            "removal must not close the current graph"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
            path,
            "removal must not switch repositories"
        );
    }

    #[gpui::test]
    fn focus_regain_rescans_only_stale_expanded_projects(cx: &mut TestAppContext) {
        let temp = TempDir::new("focus");
        let data = temp.path.join("data");
        let backend = Arc::new(CoreBackend::new(data));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        load_panel(cx, &panel);
        let project_id = "project_1".to_string();
        panel.update(cx, |panel, cx| {
            panel.projects = vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                0,
                scan_info(0, ScanState::Complete, 1, None),
            )];
            panel.expanded.insert(project_id.clone(), true);
            panel.last_scan.insert(project_id.clone(), Instant::now());
            cx.notify();
        });
        // Fresh (within 60s) expanded project is not rescanned.
        panel.update(cx, |panel, cx| panel.focus_regained(cx));
        assert!(
            panel.read_with(cx, |panel, _| panel.scan_queue.is_empty()
                && panel.active_scan.is_none()),
            "a fresh scan must not be repeated"
        );
        // Stale expanded project is queued.
        panel.update(cx, |panel, _| {
            panel.last_scan.insert(
                project_id.clone(),
                Instant::now() - std::time::Duration::from_secs(61),
            );
        });
        panel.update(cx, |panel, cx| panel.focus_regained(cx));
        assert!(
            panel.read_with(cx, |panel, _| {
                panel.active_scan.is_some() || !panel.scan_queue.is_empty()
            }),
            "a stale expanded project must be queued for a rescan"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.projects[0].status
                == ProjectStatus::Available),
            "an available project stays rescan-eligible"
        );
    }

    #[gpui::test]
    fn depth_change_waits_for_an_inflight_scan_slot_release(cx: &mut TestAppContext) {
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
        let rescanned = snapshot(
            2,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                2,
                scan_info(1, ScanState::Complete, 1, None),
            )],
            None,
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fake = Arc::new(
            FakeBackend::new(
                initial,
                rescanned.clone(),
                Some(started_tx),
                Some(release_rx),
                None,
            )
            .with_depth_rescan(rescanned)
            .with_revoked_scan(),
        );
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake.clone());
        load_panel(cx, &panel);
        wait_for(cx, &panel, |panel| {
            panel.active_scan.is_some() && panel.depth_loaded
        });
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first scan must start");

        click(cx, "treering-project-tree-depth-inc");
        // Observe delivery of the depth save before releasing the scan.
        wait_for(cx, &panel, |panel| panel.depth == 4 && !panel.depth_busy);
        assert_eq!(fake.scan_starts.load(Ordering::SeqCst), 1);
        assert_eq!(
            fake.busy_starts.load(Ordering::SeqCst),
            0,
            "no replacement may be admitted before the slot is released"
        );
        assert_eq!(
            fake.depth_calls.load(Ordering::SeqCst),
            1,
            "the depth save must still commit while the scan is in flight"
        );
        assert_eq!(
            fake.cancels.load(Ordering::SeqCst),
            0,
            "depth already cancelled from the worker"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.active_scan.is_some()),
            "the in-flight scan must stay tracked until it settles"
        );

        release_tx.send(()).unwrap();
        // The in-flight scan was revoked by the depth commit and settled as a
        // stale result. The replacement scan must then run under the new depth
        // and publish its snapshot without a Busy error.
        wait_for(cx, &panel, |panel| {
            panel.active_scan.is_none()
                && panel.scan_queue.is_empty()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        assert_eq!(
            fake.scan_starts.load(Ordering::SeqCst),
            2,
            "one old scan and one replacement scan must run"
        );
        assert_eq!(
            fake.busy_starts.load(Ordering::SeqCst),
            0,
            "the replacement must never be refused as Busy"
        );
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.depth),
            4,
            "the new depth must stay visible"
        );
    }

    #[gpui::test]
    fn rapid_expansion_toggle_waits_for_the_pending_save(cx: &mut TestAppContext) {
        let project_id = "project_1".to_string();
        let initial = snapshot(
            1,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                0,
                scan_info(0, ScanState::Complete, 0, None),
            )],
            None,
        );
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let fake = Arc::new(FakeBackend::new(initial.clone(), initial, None, None, None));
        *fake.expanded_gate.lock().unwrap() = Some((started_tx, release_rx));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake.clone());
        load_panel(cx, &panel);
        let row = leaked(format!("treering-project-tree-project-{project_id}"));
        click(cx, row);
        started_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the first expansion save must start");
        assert_eq!(
            fake.expanded_calls.load(Ordering::SeqCst),
            1,
            "the first toggle persists once"
        );
        assert_eq!(*fake.last_expanded.lock().unwrap(), Some(false));

        // A second click while the save is pending must not start another
        // write and must not change the visible state the save is settling.
        click(cx, row);
        assert_eq!(
            fake.expanded_calls.load(Ordering::SeqCst),
            1,
            "a toggle during a save must not start another write"
        );
        assert!(
            panel.read_with(cx, |panel, _| !panel
                .expanded
                .get(&project_id)
                .copied()
                .unwrap_or(true)),
            "the pending save's accepted value must stay visible"
        );

        release_tx.send(()).unwrap();
        wait_for(cx, &panel, |panel| !panel.state_inflight);
        assert_eq!(
            fake.expanded_calls.load(Ordering::SeqCst),
            1,
            "no write was queued or reordered"
        );

        // After settlement the next toggle persists again with the newest value.
        click(cx, row);
        wait_for(cx, &panel, |panel| {
            !panel.state_inflight && panel.expanded.get(&project_id).copied() == Some(true)
        });
        assert_eq!(
            fake.expanded_calls.load(Ordering::SeqCst),
            2,
            "the settled toggle persists exactly once"
        );
        assert_eq!(*fake.last_expanded.lock().unwrap(), Some(true));
    }

    #[gpui::test]
    fn depth_change_rescans_expanded_projects(cx: &mut TestAppContext) {
        let temp = TempDir::new("depth-change");
        let data = temp.path.join("data");
        let project_root = temp.path.join("project");
        init_repo(&project_root.join("repo"));

        let backend = Arc::new(CoreBackend::new(data));
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, backend);
        panel.update(cx, |panel, _| {
            panel.pick_override = Some(project_root.clone())
        });
        load_panel(cx, &panel);
        click(cx, "treering-project-tree-add");
        wait_for(cx, &panel, |panel| {
            !panel.action_busy
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
                && panel.projects[0].scan.state == ScanState::Complete
        });
        wait_for(cx, &panel, |panel| panel.depth_loaded);
        assert_eq!(panel.read_with(cx, |panel, _| panel.depth), 3);
        click(cx, "treering-project-tree-depth-inc");
        wait_for(cx, &panel, |panel| {
            panel.depth == 4
                && !panel.depth_busy
                && panel.active_scan.is_none()
                && panel.scan_queue.is_empty()
                && panel.projects[0].scan.max_depth == Some(4)
        });
    }

    #[gpui::test]
    fn depth_change_failure_keeps_the_old_value(cx: &mut TestAppContext) {
        let project_id = "project_1".to_string();
        let initial = snapshot(
            1,
            vec![project_info(
                &project_id,
                "fixture",
                "/fixture",
                true,
                0,
                scan_info(0, ScanState::Complete, 1, None),
            )],
            None,
        );
        let fake = Arc::new(
            FakeBackend::new(initial.clone(), initial, None, None, None).with_depth_error(),
        );
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, fake.clone());
        load_panel(cx, &panel);
        wait_for(cx, &panel, |panel| panel.depth_loaded);
        assert_eq!(panel.read_with(cx, |panel, _| panel.depth), 3);
        click(cx, "treering-project-tree-depth-inc");
        wait_for(cx, &panel, |panel| {
            !panel.depth_busy
                && panel
                    .notice
                    .as_ref()
                    .is_some_and(|notice| notice.text.contains("fixture depth write failed"))
        });
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.depth),
            3,
            "a failed save must leave the old value visible"
        );
        assert_eq!(
            fake.depth_calls.load(Ordering::SeqCst),
            1,
            "the attempt must reach the settings service"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice
                .as_ref()
                .is_some_and(|notice| { notice.text.contains("still 3") })),
            "the notice must say which value stayed effective"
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
    fn second_instance_browses_without_writing_the_store(cx: &mut TestAppContext) {
        let temp = TempDir::new("writer");
        let data = temp.path.join("data");
        let initial = temp.path.join("initial");
        init_repo(&initial);
        let project_root = temp.path.join("project");
        let repo = project_root.join("nested").join("repo");
        init_repo(&repo);
        {
            let seed = Arc::new(CoreBackend::new(data.clone()));
            seed.initialize().unwrap();
            let lease = seed.clone().begin_picker().unwrap();
            assert!(matches!(
                lease.add_selected(project_root.clone()).unwrap(),
                AddProjectResult::Added { .. }
            ));
            let project_id = {
                let lease = seed.service.begin_project_operation().unwrap();
                let snapshot = seed.service.list_projects(&lease, None).unwrap();
                snapshot.list.projects[0].project_id.clone()
            };
            // Leave the project expanded so the second window lists its tree.
            let lease = seed.service.begin_project_operation().unwrap();
            seed.service
                .update_project_tree_state(
                    &lease,
                    &UpdateProjectTreeStateRequest {
                        request_id: "seed-expand".into(),
                        project_id,
                        change: TreeStateChange::Expanded { expanded: true },
                    },
                )
                .unwrap();
        }

        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().expect("first writer must load");
        let second = Arc::new(CoreBackend::new(data.clone()));
        assert!(
            second.initialize().is_ok(),
            "a second window must browse instead of failing"
        );
        assert!(
            ProjectTreeBackend::read_only(second.as_ref()),
            "a second window without the writer lease is read-only"
        );

        let stored = fs::read(data.join("project-tree.json")).unwrap();
        let state = state_for(cx);
        state.update(cx, |state, cx| {
            state.publish_graph(1, Arc::new(fixture_graph("writer")), cx);
        });
        let requested = state.read_with(cx, |state, _| state.requested_path().to_path_buf());
        let revision = state.read_with(cx, |state, _| state.graph_revision());
        let (panel, cx) = mount_panel(cx, state.clone(), second);
        wait_for(cx, &panel, |panel| {
            !panel.loading
                && panel.initialized
                && panel.read_only
                && panel.projects.len() == 1
                && panel.active_scan.is_none()
        });
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice.text
                    == "The project list is in use by another TreeRing window. This window can browse but cannot change projects."
            })),
            "the sidebar must state why the project list is read-only"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-read-only").is_some(),
            "the read-only banner must stay visible while browsing"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-add").is_none(),
            "a read-only window must not offer Add project folder"
        );
        let project_id = panel.read_with(cx, |panel, _| panel.projects[0].project_id.clone());
        assert!(
            cx.debug_bounds(leaked(format!(
                "treering-project-tree-project-{project_id}"
            )))
            .is_some(),
            "the saved project must be browsable"
        );
        assert!(
            panel.read_with(cx, |panel, _| {
                panel.trees.values().any(|tree| {
                    tree.repositories
                        .iter()
                        .any(|node| node.relative_path == "nested/repo")
                })
            }),
            "the browse-only window must discover the saved project's repositories"
        );
        assert!(
            cx.debug_bounds(&*leaked(format!(
                "treering-project-tree-remove-{project_id}"
            )))
            .is_none(),
            "a read-only window must not offer Remove"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
            requested,
            "the read-only browse must not change the current repository"
        );
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_revision()),
            revision,
            "the read-only browse must not invalidate the current graph"
        );
        assert!(
            state.read_with(cx, |state, _| state.graph().is_some()),
            "the already-published graph stays usable"
        );
        let repository = panel.read_with(cx, |panel, _| {
            panel
                .trees
                .values()
                .flat_map(|tree| tree.repositories.iter())
                .find(|node| node.relative_path == "nested/repo")
                .cloned()
                .expect("browse-only tree")
        });
        click(
            cx,
            leaked(format!(
                "treering-project-tree-repo-{project_id}-{}",
                repository.repository_id
            )),
        );
        let expected = fs::canonicalize(&repo).unwrap();
        wait_for_state(cx, &state, |state| state.requested_path() == expected);
        assert!(
            state.read_with(cx, |state, _| state.graph_revision()) > revision,
            "opening a repository must request its graph"
        );
        assert!(
            first.initialize().is_ok(),
            "the first writer still owns the store"
        );
        assert_eq!(
            fs::read(data.join("project-tree.json")).unwrap(),
            stored,
            "browse-only initialization, scanning and expansion must not write the store"
        );
    }

    #[gpui::test]
    fn read_only_browse_starts_before_the_writer_has_saved_a_list(cx: &mut TestAppContext) {
        let temp = TempDir::new("read-only-early");
        let data = temp.path.join("data");
        fs::create_dir_all(&data).unwrap();
        // A writer window that holds the lifetime lease but has not read or
        // created the list yet.
        let writer = StoreLock::acquire(&data).expect("fixture writer lease");
        assert!(
            !data.join("project-tree.json").exists(),
            "the writer has not saved a list yet"
        );

        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, Arc::new(CoreBackend::new(data.clone())));
        wait_for(cx, &panel, |panel| {
            panel.initialized && panel.read_only && !panel.loading
        });
        assert!(
            panel.read_with(cx, |panel, _| panel.projects.is_empty()),
            "an unsaved list is empty, not a storage failure"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice
                    .text
                    .contains("can browse but cannot change projects")
            })),
            "the contention explanation must be shown"
        );
        assert!(
            cx.debug_bounds("treering-project-tree-add-empty").is_none(),
            "read-only browse must not offer the add action"
        );
        assert!(
            !data.join("project-tree.json").exists(),
            "browsing must not create the writer's list"
        );
        drop(writer);
        // Thread closure and the panel's background workers interleave under
        // the test harness; allow the released OS lease to be observed.
        let mut admitted = false;
        for _ in 0..200 {
            if StoreLock::acquire(&data).is_ok() {
                admitted = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(admitted, "releasing the fixture writer frees the lease");
    }

    #[gpui::test]
    fn read_only_initialization_reports_a_storage_error_distinct_from_contention(
        cx: &mut TestAppContext,
    ) {
        let temp = TempDir::new("read-only-error");
        let data = temp.path.join("data");
        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().expect("first writer must load");
        let saved = fs::read(data.join("project-tree.json")).unwrap();
        fs::write(data.join("project-tree.json"), b"not a project tree").unwrap();

        let second = Arc::new(CoreBackend::new(data.clone()));
        let error = second.initialize().unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::StorageFailed,
            "a corrupt store in browse mode is a storage failure, not contention"
        );
        assert_ne!(error.code, ErrorCode::Busy);
        let state = state_for(cx);
        let (panel, cx) = mount_panel(cx, state, second);
        for _ in 0..200 {
            if panel.read_with(cx, |panel, _| {
                panel.notice.as_ref().is_some_and(|notice| {
                    notice.text.contains("Project list unavailable")
                        && !notice.text.contains("in use by another")
                })
            }) {
                break;
            }
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            panel.read_with(cx, |panel, _| {
                !panel.initialized
                    && panel.notice.as_ref().is_some_and(|notice| {
                        notice.text.contains("Project list unavailable")
                            && !notice.text.contains("in use by another")
                    })
            }),
            "a non-contention read error must be reported distinctly"
        );
        fs::write(data.join("project-tree.json"), saved).unwrap();
        cx.run_until_parked();
        click(cx, "treering-project-tree-refresh");
        wait_for(cx, &panel, |panel| panel.initialized && panel.read_only);
    }

    #[gpui::test]
    fn read_only_cli_reselects_a_saved_project_without_registering(cx: &mut TestAppContext) {
        let temp = TempDir::new("read-only-cli");
        let data = temp.path.join("data");
        let saved = temp.path.join("saved");
        init_repo(&saved.join("repo"));
        let new_folder = temp.path.join("new-folder");
        init_repo(&new_folder.join("repo"));
        {
            let seed = Arc::new(CoreBackend::new(data.clone()));
            seed.initialize().unwrap();
            let lease = seed.begin_picker().unwrap();
            assert!(matches!(
                lease.add_selected(saved.clone()).unwrap(),
                AddProjectResult::Added { .. }
            ));
        }
        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().expect("first writer must load");

        let state = cx.new(|cx| AppState::new_launch(Some(saved.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), Arc::new(CoreBackend::new(data)));
        wait_for(cx, &panel, |panel| {
            panel.initialized
                && panel.read_only
                && panel.active_scan.is_none()
                && !panel.action_busy
                && panel
                    .trees
                    .values()
                    .any(|tree| !tree.repositories.is_empty())
        });
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            None,
            "a saved CLI folder must be reselected, not reported as unregisterable"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice
                    .text
                    .contains("can browse but cannot change projects")
            })),
            "the contention notice must remain visible after reselection"
        );

        panel.update(cx, |panel, cx| {
            panel.startup_done = false;
            panel.startup_folder = Some(new_folder.clone());
            panel.start_startup_folder(cx);
        });
        cx.run_until_parked();
        wait_for(cx, &panel, |panel| !panel.action_busy);
        wait_for_state(cx, &state, |state| state.startup_error().is_some());
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            Some(
                "The project list is in use by another TreeRing window. This window can browse but cannot change projects."
                    .to_string()
            ),
            "an unregistered CLI folder must be distinctly blocked by contention"
        );
        assert!(
            panel
                .read_with(cx, |panel, _| panel.projects.iter().all(|project| project
                    .display_path
                    != new_folder.display().to_string())),
            "the read-only window must not register a new folder"
        );
        assert!(
            first.initialize().is_ok(),
            "the first writer still owns the store"
        );
    }

    #[gpui::test]
    fn read_only_cli_opens_an_already_registered_repository_root(cx: &mut TestAppContext) {
        let temp = TempDir::new("read-only-cli-root");
        let data = temp.path.join("data");
        let repo = temp.path.join("repo");
        init_repo(&repo);
        {
            let seed = Arc::new(CoreBackend::new(data.clone()));
            seed.initialize().unwrap();
            let lease = seed.clone().begin_picker().unwrap();
            assert!(matches!(
                lease.add_selected(repo.clone()).unwrap(),
                AddProjectResult::Added { .. }
            ));
        }
        let first = Arc::new(CoreBackend::new(data.clone()));
        first.initialize().expect("first writer must load");

        let expected = fs::canonicalize(&repo).unwrap();
        let state = cx.new(|cx| AppState::new_launch(Some(repo.clone()), Jobs::default(), cx));
        let (panel, cx) = mount_panel(cx, state.clone(), Arc::new(CoreBackend::new(data)));
        // Wait for both the state to reflect the reselected repository and the
        // panel to complete its read-only initialization. These are delivered
        // by separate async jobs (startup folder processing vs. backend
        // initialization), so both conditions must be observed together.
        wait_for_state(cx, &state, |state| {
            state.has_repo() && state.requested_path() == expected.as_path()
        });
        wait_for(cx, &panel, |panel| panel.read_only && panel.initialized);
        assert_eq!(
            state.read_with(cx, |state, _| state.startup_error().map(str::to_string)),
            None,
            "registered CLI reselection must not report a registration failure"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.read_only && panel.initialized),
            "the reselection must stay browse-only"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel.notice.as_ref().is_some_and(|notice| {
                notice
                    .text
                    .contains("can browse but cannot change projects")
            })),
            "the contention explanation must stay visible"
        );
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
        let (window_view, cx) = cx.add_window_view(|window, cx| {
            WindowView::new_launch(Some(initial), jobs.clone(), window, cx)
        });
        let state = window_view.read_with(cx, |view, _| view.state());
        wait_for_state(cx, &state, |state| {
            state
                .graph()
                .is_some_and(|graph| graph.head.as_deref() == Some(initial_oid.as_str()))
        });

        for _ in 0..6000 {
            // Drain the scan's delivery, not just the OS worker. GPUI's debug
            // bounds can retain selectors from earlier frames.
            let finished = jobs.is_finished();
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            if finished
                && jobs.is_finished()
                && cx.debug_bounds("treering-project-tree-add").is_some()
            {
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
