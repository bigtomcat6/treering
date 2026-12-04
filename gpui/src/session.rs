//! One application-wide core session for the desktop window.
//!
//! The session owns the single [`Service`] and the application data directory.
//! A window that cannot take the data-directory writer lock still binds core
//! storage through its read-only seam: it may browse saved projects and read
//! repositories, but it never creates, migrates or saves project storage.
//! Lock contention, a permission failure and a corrupt store stay separate
//! errors so the window can explain the next step.
//!
//! Core notifications arrive on worker threads and are queued here. One window
//! drains the queue on the GPUI foreground executor and emits typed events on
//! the UI thread.
//!
//! This module also owns the one confirmed preferences handle. The find toolbar
//! and the project sidebar read and patch the same in-memory values; changes are
//! written through the same core service.

use std::cell::RefCell;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use treering_core::askpass::AskpassBroker;
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::notice::{Notice, Notifier};
use treering_core::service::{Service, SettingsWriteError};
use treering_core::types::{
    AppError, GetSettingsRequest, Preferences, PreferencesPatch, SettingsResult,
    UpdateSettingsRequest,
};

/// The TreeRing application-data directory name. There is no fallback to an
/// earlier product namespace.
pub const APP_DATA_DIR: &str = "io.github.bigtomcat6.treering";
const LOCK_FILE: &str = "writer.lock";
const READ_ONLY: &str = "The application data directory is in use by another TreeRing instance; this window can browse, but changes are not saved.";

/// How this window may use the application data directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageMode {
    /// This window owns the data-directory writer lock.
    Writable,
    /// Another instance owns the lock. Browse and scan reads stay available;
    /// every write, migration and save is refused.
    ReadOnly,
}

/// One user-visible session failure. Contention and storage/permission errors
/// stay separate so the window can explain the next step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionError {
    /// Another TreeRing instance holds the application data directory.
    Contention(String),
    /// The directory exists but a store or file could not be used.
    Storage(String),
    /// The lock file exists but was refused (permissions or a replaced entry),
    /// or could not be opened.
    Lock(String),
    /// No application data directory is configured.
    NotConfigured(String),
}

impl SessionError {
    pub fn message(&self) -> &str {
        match self {
            Self::Contention(message)
            | Self::Storage(message)
            | Self::Lock(message)
            | Self::NotConfigured(message) => message,
        }
    }
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.message())
    }
}

struct DataLock {
    _file: File,
}

fn open_lock_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

/// The one application data directory. A missing HOME is a configuration
/// failure, not a silent temporary directory.
pub fn default_data_dir() -> Result<PathBuf, SessionError> {
    let home = std::env::var_os("HOME").ok_or_else(|| {
        SessionError::NotConfigured(
            "HOME is not set; TreeRing cannot locate its application data.".into(),
        )
    })?;
    #[cfg(target_os = "macos")]
    {
        Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join(APP_DATA_DIR))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&home).join(".local").join("share"));
        Ok(base.join(APP_DATA_DIR))
    }
}

fn acquire_writer_lock(dir: &Path) -> Result<DataLock, SessionError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .map_err(|error| SessionError::Storage(format!("应用数据目录无法创建：{error}")))?;
    let file = open_lock_file(&dir.join(LOCK_FILE)).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            SessionError::Lock(format!("应用数据写锁没有权限打开：{error}"))
        }
        _ => SessionError::Lock(format!("应用数据写锁无法打开：{error}")),
    })?;
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if locked == 0 {
        return Ok(DataLock { _file: file });
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        // EWOULDBLOCK and EAGAIN share a value on every supported platform.
        Some(libc::EWOULDBLOCK) => Err(SessionError::Contention(READ_ONLY.into())),
        Some(libc::EACCES) | Some(libc::EPERM) => {
            Err(SessionError::Lock(format!("应用数据写锁没有权限：{error}")))
        }
        _ => Err(SessionError::Lock(format!("应用数据写锁无法获取：{error}"))),
    }
}

/// The one process-wide core service and its storage binding.
pub struct CoreSession {
    service: Arc<Service>,
    data_dir: PathBuf,
    storage: StorageMode,
    storage_error: Option<String>,
    _writer: Option<DataLock>,
    preferences_writer: Mutex<()>,
    preferences: Mutex<Preferences>,
    notices: Mutex<Option<Receiver<Notice>>>,
    notifier: Mutex<Option<Notifier>>,
}

impl CoreSession {
    /// Bind the application data directory. Construction runs at most once per
    /// process through [`install`]; tests may build an isolated session directly.
    pub fn open() -> Result<Arc<Self>, SessionError> {
        Self::open_in(default_data_dir()?)
    }

    pub fn open_in(data_dir: PathBuf) -> Result<Arc<Self>, SessionError> {
        // Taking the lock also creates/validates the directory, so a fresh
        // HOME path needs no separate pre-step.
        let (storage, storage_error, writer) = match acquire_writer_lock(&data_dir) {
            Ok(writer) => (StorageMode::Writable, None, Some(writer)),
            Err(SessionError::Contention(message)) => (StorageMode::ReadOnly, Some(message), None),
            Err(error) => return Err(error),
        };
        let canonical = data_dir
            .canonicalize()
            .map_err(|error| SessionError::Storage(format!("应用数据目录不可用：{error}")))?;
        let service = Service::new(
            Runner::new(),
            DiscoveryEnv {
                path: std::env::var_os("PATH"),
                excluded: vec![canonical],
            },
        );
        if storage == StorageMode::Writable {
            service
                .bind_data_dir(data_dir.clone())
                .map_err(|error| SessionError::Storage(error.message))?;
            service
                .bind_project_tree_paths(
                    data_dir.join("project-tree.json"),
                    data_dir.join("projects.json"),
                )
                .map_err(|error| SessionError::Storage(error.message))?;
        } else {
            service
                .bind_data_dir_read_only(data_dir.clone())
                .map_err(|error| SessionError::Storage(error.message))?;
            service
                .bind_project_tree_paths_read_only(
                    data_dir.join("project-tree.json"),
                    data_dir.join("projects.json"),
                )
                .map_err(|error| SessionError::Storage(error.message))?;
        }
        // Git discovery is a read-only probe. A missing or unsupported Git is
        // reported by the graph empty state when a repository is opened, not
        // treated as a storage failure of the whole session.
        let _ = service.bootstrap();
        let preferences = service
            .get_settings(GetSettingsRequest {
                request_id: "session-load".into(),
            })
            .map(|result| result.preferences)
            .unwrap_or_default();
        let (sender, receiver) = mpsc::channel();
        let notifier: Notifier = Arc::new(move |notice| {
            let _ = sender.send(notice);
        });
        service.set_notifier(notifier.clone());
        Ok(Arc::new(Self {
            service: Arc::new(service),
            data_dir,
            storage,
            storage_error,
            _writer: writer,
            preferences_writer: Mutex::new(()),
            preferences: Mutex::new(preferences),
            notices: Mutex::new(Some(receiver)),
            notifier: Mutex::new(Some(notifier)),
        }))
    }

    pub fn service(&self) -> &Arc<Service> {
        &self.service
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    pub fn storage_mode(&self) -> StorageMode {
        self.storage
    }

    pub fn storage_error(&self) -> Option<&str> {
        self.storage_error.as_deref()
    }

    /// Install the process environment user actions and signature checks use.
    pub fn install_user_env(&self) {
        self.service.set_user_env(UserEnv::from_process(&[]));
    }

    /// Locate the askpass helper beside this executable and install the broker.
    /// A helper that is absent leaves credential prompts unavailable; it does
    /// not fail the session.
    pub fn install_askpass(&self) {
        let helper = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("treering-askpass")))
            .filter(|path| path.is_file());
        let Some(helper) = helper else {
            return;
        };
        match AskpassBroker::start(helper, self.notifier()) {
            Ok(broker) => self.service.set_askpass(broker),
            Err(error) => eprintln!("凭据提示不可用：{}", error.message),
        }
    }

    /// One receiver for core notices. A second call returns `None`: there is a
    /// single window owner per process.
    pub fn take_notice_receiver(&self) -> Option<Receiver<Notice>> {
        self.notices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
    }

    fn notifier(&self) -> Option<Notifier> {
        self.notifier
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Test seam: deliver through the installed notifier exactly like a worker
    /// thread would. Production notices originate in core.
    #[cfg(debug_assertions)]
    pub fn dispatch_notice(&self, notice: Notice) {
        if let Some(notifier) = self.notifier() {
            notifier(notice);
        }
    }

    /// The sole confirmed preferences handle. A missing file yields defaults
    /// without writing anything, including in read-only mode.
    pub fn preferences(&self) -> Preferences {
        self.preferences
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Apply one sparse patch through the one core settings store. The typed
    /// candidate is validated before the file is touched. In read-only mode the
    /// in-memory handle still changes for this window and the caller is told
    /// the change will not be saved.
    pub fn update_preferences(
        &self,
        patch: PreferencesPatch,
    ) -> Result<(Preferences, Option<String>), SessionError> {
        self.update_preferences_with_outcome(patch)
            .map_err(|failure| SessionError::Storage(failure.error.message))
    }

    /// Save as above, retaining the store's per-attempt replacement verdict.
    pub fn update_preferences_with_outcome(
        &self,
        patch: PreferencesPatch,
    ) -> Result<(Preferences, Option<String>), SettingsWriteError> {
        self.update_preferences_with(patch, || {})
    }

    fn update_preferences_with(
        &self,
        patch: PreferencesPatch,
        before_store: impl FnOnce(),
    ) -> Result<(Preferences, Option<String>), SettingsWriteError> {
        // Serialize writes and cache publication, but never hold the cache
        // lock across store I/O: foreground adoption reads only this cache.
        let _writer = self.preferences_writer.lock().unwrap_or_else(|p| p.into_inner());
        if self.storage == StorageMode::Writable {
            before_store();
            let saved = self
                .service
                .update_settings_with_outcome(UpdateSettingsRequest {
                    request_id: "session-save".into(),
                    changes: patch,
                });
            match saved {
                Ok(saved) => {
                    self.cache_preferences(saved.preferences.clone());
                    Ok((saved.preferences, None))
                }
                Err(failure) => {
                    // Publish only this attempt's actual replacement, still
                    // under the same writer lock. A rejection has no update.
                    if let Some(replacement) = &failure.replacement {
                        self.cache_preferences(replacement.as_ref().clone());
                    }
                    Err(failure)
                }
            }
        } else {
            let mut preferences = self.preferences.lock().unwrap_or_else(|p| p.into_inner());
            preferences.apply_patch(&patch);
            Ok((
                preferences.clone(),
                Some(
                    "The application data directory is in use by another instance; this change is not saved."
                        .into(),
                ),
            ))
        }
    }

    /// Publish only while holding the preferences writer lock.
    fn cache_preferences(&self, preferences: Preferences) {
        *self
            .preferences
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = preferences;
    }

    /// Read the confirmed result once. This only refreshes the in-memory
    /// handle; the store is not recreated.
    pub fn reload_preferences(&self) -> Result<SettingsResult, SessionError> {
        let _writer = self.preferences_writer.lock().unwrap_or_else(|p| p.into_inner());
        self.reload_preferences_locked()
    }

    fn reload_preferences_locked(&self) -> Result<SettingsResult, SessionError> {
        let result = self
            .service
            .get_settings(GetSettingsRequest {
                request_id: "session-load".into(),
            })
            .map_err(|error| SessionError::Storage(error.message))?;
        self.cache_preferences(result.preferences.clone());
        Ok(result)
    }

    /// Read one graph page through the session's existing query authority.
    /// Returns the core result (the full accumulated page) for the caller.
    pub fn load_graph(
        &self,
        request: treering_core::types::LoadGraphRequest,
        cancel: treering_core::exec::CancelToken,
    ) -> Result<treering_core::types::GraphResult, AppError> {
        self.service.load_graph_cancellable(request, cancel)
    }

    /// Read one details page through the retained query. The caller's request
    /// carries repo/query/details identities captured by the graph.
    pub fn change_details(
        &self,
        request: treering_core::types::ChangeDetailsRequest,
        cancel: treering_core::exec::CancelToken,
    ) -> Result<treering_core::types::ChangeDetailsResult, AppError> {
        self.service.get_change_details_cancellable(request, cancel)
    }

    pub fn change_diff(
        &self,
        request: treering_core::types::ChangeDiffRequest,
        cancel: treering_core::exec::CancelToken,
    ) -> Result<treering_core::types::ChangeDiffResult, AppError> {
        self.service.get_change_diff_cancellable(request, cancel)
    }

    /// Exact immutable native ref identities captured by one retained graph.
    /// Display strings never authorize an action; this scoped accessor is the
    /// only bridge from a displayed ref id to its raw ref bytes.
    pub fn retained_native_refs(
        &self,
        repo_id: &str,
        query_id: &str,
    ) -> Result<Vec<treering_core::git::NativeRef>, AppError> {
        self.service
            .retained_native_refs(repo_id, query_id)
    }

    pub fn shutdown(&self) {
        self.service.shutdown();
    }
}

thread_local! {
    static SESSION: RefCell<Option<Arc<CoreSession>>> = const { RefCell::new(None) };
}

/// Install (or return) the one session for this process. Construction runs at
/// most once; the first window wins.
pub fn install(
    make: impl FnOnce() -> Result<Arc<CoreSession>, SessionError>,
) -> Result<Arc<CoreSession>, SessionError> {
    SESSION.with(|slot| {
        if let Some(session) = slot.borrow().clone() {
            return Ok(session);
        }
        let session = make()?;
        *slot.borrow_mut() = Some(session.clone());
        Ok(session)
    })
}

/// The installed session, if a window already created it.
pub fn installed() -> Option<Arc<CoreSession>> {
    SESSION.with(|slot| slot.borrow().clone())
}

/// Test-only reset of the process-wide slot.
#[cfg(debug_assertions)]
pub fn reset_for_test() {
    SESSION.with(|slot| {
        if let Some(session) = slot.borrow_mut().take() {
            session.shutdown();
        }
    });
}

/// Repository identity retained from one accepted open. The graph, details and
/// action surfaces all use these opaque identifiers; display strings never
/// authorize a read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoSession {
    pub repo_id: String,
    pub query_id: Option<String>,
    pub generation: u64,
}

/// One prefilled core action request from another feature. Only the actions
/// panel may execute it; `needs_dialog` records whether a confirmation surface
/// is still required.
#[derive(Clone, PartialEq, Eq)]
pub struct ActionIntent {
    pub repo_epoch: u64,
    pub graph_revision: u64,
    pub action: treering_core::types::Action,
    pub target: crate::app_state::RowTarget,
    pub description: String,
    pub needs_dialog: bool,
}

impl fmt::Debug for ActionIntent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        use treering_core::types::Action;
        // Keep the payload intact for the owner, but never format remote URL input.
        let (action, description): (&dyn fmt::Debug, &dyn fmt::Debug) = match &self.action {
            Action::AddRemote { .. } => (&"AddRemote(<redacted>)", &"<redacted>"),
            Action::EditRemote { .. } => (&"EditRemote(<redacted>)", &"<redacted>"),
            action => (action, &self.description),
        };
        formatter
            .debug_struct("ActionIntent")
            .field("repo_epoch", &self.repo_epoch)
            .field("graph_revision", &self.graph_revision)
            .field("action", action)
            .field("target", &self.target)
            .field("description", description)
            .field("needs_dialog", &self.needs_dialog)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "treering-session-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn second_instance_is_read_only_and_does_not_create_or_migrate() {
        let temp = TempDir::new();
        let data = temp.0.join("data");
        fs::create_dir_all(&data).unwrap();
        let first = CoreSession::open_in(data.clone()).unwrap();
        assert_eq!(first.storage_mode(), StorageMode::Writable);
        let before = fs::read_dir(&data)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        let second = CoreSession::open_in(data.clone()).unwrap();
        assert_eq!(second.storage_mode(), StorageMode::ReadOnly);
        assert!(second.storage_error().is_some());
        let after = fs::read_dir(&data)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(before, after, "browse-only open must not create files");
        assert!(
            !data.join("preferences-v1.json").exists(),
            "defaults are in-memory until the owner saves"
        );
        first.shutdown();
        second.shutdown();
    }

    #[test]
    fn fresh_data_directory_yields_defaults_without_writing() {
        let temp = TempDir::new();
        let data = temp.0.join("fresh");
        let session = CoreSession::open_in(data.clone()).unwrap();
        assert_eq!(session.storage_mode(), StorageMode::Writable);
        assert_eq!(session.preferences(), Preferences::default());
        assert!(!data.join("preferences-v1.json").exists());
        session.shutdown();
    }

    #[test]
    fn one_preferences_handle_feeds_every_reader() {
        let temp = TempDir::new();
        let data = temp.0.join("data");
        let session = CoreSession::open_in(data.clone()).unwrap();
        let patch = PreferencesPatch {
            rows: Some(treering_core::types::RowsPatch {
                show_author: Some(false),
                ..Default::default()
            }),
            discovery: Some(treering_core::types::DiscoveryPatch {
                scan_depth: Some(9),
                ..Default::default()
            }),
            ..Default::default()
        };
        session.update_preferences(patch).unwrap();
        assert!(!session.preferences().rows.show_author);
        assert_eq!(session.preferences().discovery.scan_depth, 9);
        let reopened = CoreSession::open_in(data).unwrap();
        assert_eq!(reopened.storage_mode(), StorageMode::ReadOnly);
        assert_eq!(reopened.preferences().discovery.scan_depth, 9);
        session.shutdown();
        reopened.shutdown();
    }

    #[test]
    fn foreground_adopts_confirmed_preferences_while_next_save_waits_on_io() {
        use crate::{app_state::AppState, jobs::Jobs};
        use gpui::{AppContext as _, TestAppContext};
        use std::time::Duration;
        use treering_core::types::{DetailsPatch, FileView};

        let temp = TempDir::new();
        let session = CoreSession::open_in(temp.0.join("data")).unwrap();
        let mut cx = TestAppContext::single();
        let state = cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), Jobs::default(), cx));
        session.update_preferences(PreferencesPatch {
            details: Some(DetailsPatch { file_view: Some(FileView::List), ..Default::default() }),
            ..Default::default()
        }).unwrap();

        let (entered, io_entered) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        let writing = session.clone();
        let worker = std::thread::spawn(move || {
            let mut foreground_progressed = false;
            writing.update_preferences_with(PreferencesPatch {
                details: Some(DetailsPatch { compact_folders: Some(false), ..Default::default() }),
                ..Default::default()
            }, || {
                entered.send(()).unwrap();
                foreground_progressed = resumed.recv_timeout(Duration::from_secs(3)).is_ok();
            }).unwrap();
            foreground_progressed
        });
        io_entered.recv_timeout(Duration::from_secs(3)).unwrap();
        state.update(&mut cx, |state, cx| state.adopt_session_preferences(cx));
        let while_writing = state.read_with(&cx, |state, _| state.preferences().details);
        let _ = resume.send(());
        assert!(worker.join().unwrap(), "foreground waited for preferences writer I/O");
        assert_eq!(while_writing.file_view, FileView::List);
        assert!(while_writing.compact_folders, "unconfirmed save was published");
        state.update(&mut cx, |state, cx| state.adopt_session_preferences(cx));
        let after = state.read_with(&cx, |state, _| state.preferences().details);
        assert_eq!(after.file_view, FileView::List);
        assert!(!after.compact_folders, "latest confirmed patch was not adopted");
        session.shutdown();
    }

    #[test]
    fn read_only_preferences_change_only_in_memory() {
        let temp = TempDir::new();
        let data = temp.0.join("data");
        let owner = CoreSession::open_in(data.clone()).unwrap();
        let reader = CoreSession::open_in(data).unwrap();
        let patch = PreferencesPatch {
            discovery: Some(treering_core::types::DiscoveryPatch {
                scan_depth: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        };
        let (preferences, warning) = reader.update_preferences(patch).unwrap();
        assert_eq!(preferences.discovery.scan_depth, 7);
        assert!(warning.is_some());
        assert_eq!(owner.preferences().discovery.scan_depth, 3);
        owner.shutdown();
        reader.shutdown();
    }

    #[test]
    fn thread_install_is_idempotent() {
        let temp = TempDir::new();
        let data = temp.0.join("one");
        reset_for_test();
        let first = install(|| CoreSession::open_in(data.clone())).unwrap();
        let calls = AtomicUsize::new(0);
        let second = install(|| {
            calls.fetch_add(1, Ordering::SeqCst);
            CoreSession::open_in(data.clone())
        })
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert!(Arc::ptr_eq(&first, &second));
        reset_for_test();
    }
}
