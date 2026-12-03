//! Service-level preferences: data directory binding, typed preference commands,
//! clock and the user-environment source.
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::{Arc, atomic::Ordering};

use crate::exec::UserEnv;
use crate::git::display_bytes;
use crate::session::error;
use crate::settings::{validate_patch, SettingsState};
use crate::store::Clock;
use crate::types::*;

use super::{service_checkpoint, Service};

fn requested_scan_depth(changes: &PreferencesPatch) -> Option<u8> {
    changes.discovery.as_ref().and_then(|discovery| discovery.scan_depth)
}

/// The documented public platform label for the compiled target. Release builds
/// are macOS arm64; hosted Linux CI reports the Linux target it built.
fn platform_label() -> String {
    let os = match std::env::consts::OS {
        "macos" => "macOS",
        "linux" => "Linux",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os} {arch}")
}

fn read_only() -> AppError {
    AppError::new("", ErrorCode::PermissionDenied, "Preferences are read-only in this window.", false)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum UserEnvSource { Process, Fixed }

/// In-process failure verdict for one settings save, not part of the wire API.
#[derive(Debug)]
pub struct SettingsWriteError {
    pub error: AppError,
    /// Present only if this attempt replaced the file but could not confirm
    /// durability. Captured from the same locked store as the write verdict.
    pub replacement: Option<Box<Preferences>>,
}

impl From<AppError> for SettingsWriteError {
    fn from(error: AppError) -> Self {
        Self { error, replacement: None }
    }
}

impl Service {
    /// Binds the data directory, creating it (0700) when missing, and opens the
    /// native preference store. A second bind is rejected.
    pub fn bind_data_dir(&self, dir: PathBuf) -> Result<(), AppError> {
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        {
            let mut bound = self.data_dir.lock().unwrap_or_else(|p| p.into_inner());
            if bound.is_some() { return Err(error(ErrorCode::InvalidRequest, "数据目录已绑定")); }
            if self.is_project_tree_read_only() { return Err(read_only()); }
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir).map_err(|_| error(ErrorCode::StorageFailed, "数据目录无法创建"))?;
            let state = SettingsState::open(&dir).map_err(|_| error(ErrorCode::StorageFailed, "偏好无法读取"))?;
            *self.settings.lock().unwrap_or_else(|p| p.into_inner()) = Some(state);
            *self.reviews.lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::review::ReviewStore::open(&dir));
            *self.repo_states.lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::repo_state::RepoStateStore::open(&dir));
            *bound = Some(dir);
        }
        Ok(())
    }

    /// Bind only the preferences store for a browse-only window. The directory
    /// must already exist: this path never creates it and never opens a store
    /// that could rewrite or quarantine another instance's files.
    pub fn bind_data_dir_read_only(&self, dir: PathBuf) -> Result<(), AppError> {
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let mut bound = self.data_dir.lock().unwrap_or_else(|p| p.into_inner());
        if bound.is_some() { return Err(error(ErrorCode::InvalidRequest, "数据目录已绑定")); }
        let paths = self.tree.paths.lock().unwrap_or_else(|p| p.into_inner());
        if paths.is_some() && !self.is_project_tree_read_only() {
            return Err(error(ErrorCode::InvalidRequest, "Project storage is already bound for writing."));
        }
        match fs::symlink_metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => return Err(AppError::new(
                "",
                ErrorCode::StorageFailed,
                "The saved project storage directory is unavailable.",
                true,
            )),
        }
        let state = SettingsState::open(&dir)
            .map_err(|_| error(ErrorCode::StorageFailed, "偏好无法读取"))?;
        self.tree.read_only.store(true, Ordering::SeqCst);
        *self.settings.lock().unwrap_or_else(|p| p.into_inner()) = Some(state);
        *bound = Some(dir);
        Ok(())
    }

    pub fn data_dir(&self) -> Result<PathBuf, AppError> {
        self.data_dir.lock().unwrap_or_else(|p| p.into_inner()).clone()
            .ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))
    }

    pub fn get_about(&self, req: AboutRequest) -> Result<AboutResult, AppError> {
        let _ = req;
        let git = { let s = self.lock()?; s.live()?; s.git.clone() };
        Ok(AboutResult {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            git_version: git.as_ref().map(|git| git.version.clone()),
            display_git_path: git.as_ref().map(|git| display_bytes(git.path.as_os_str().as_encoded_bytes()).0),
            platform: platform_label(),
        })
    }

    pub fn get_settings(&self, req: GetSettingsRequest) -> Result<SettingsResult, AppError> {
        let _ = req;
        let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        let state = binding.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
        Ok(state.result())
    }

    pub fn update_settings(&self, req: UpdateSettingsRequest) -> Result<SettingsResult, AppError> {
        self.update_settings_with_outcome(req).map_err(|failure| failure.error)
    }

    pub fn update_settings_with_outcome(&self, req: UpdateSettingsRequest) -> Result<SettingsResult, SettingsWriteError> {
        // Reject every typed value before preparing a scan-generation change or
        // touching the file. The commit coordinator serializes tree state
        // changes, scan admission and depth-changing preference saves. Lock
        // order is coordinator → settings or coordinator → tree, never both
        // settings and tree.
        validate_patch(&req.changes)?;
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_project_tree_read_only() { return Err(read_only().into()); }
        let requested_depth = requested_scan_depth(&req.changes);
        let old_depth = {
            let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
            binding.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?
                .effective().discovery.scan_depth
        };
        // Prepare every checked generation before any preferences write. A
        // capacity failure therefore leaves the file and the effective depth
        // untouched.
        let depth_plan = match requested_depth {
            Some(depth) if depth != old_depth => self.tree.prepare_depth_change()?,
            _ => None,
        };
        let mut binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        let state = binding.as_mut().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
        let outcome = state.apply(&req.changes);
        let committed = state.last_write_committed();
        let new_depth = state.effective().discovery.scan_depth;
        let result = state.result();
        // The settings lock is released before adopting the depth, and the
        // coordinator still excludes remove/alias/reorder from this window.
        drop(binding);
        if committed && depth_plan.is_some() && new_depth != old_depth {
            self.tree.apply_depth_change(depth_plan.expect("checked depth plan"));
        }
        match outcome {
            Ok(()) => Ok(result),
            Err(error) => Err(SettingsWriteError {
                error,
                replacement: committed.then(|| Box::new(result.preferences)),
            }),
        }
    }

    /// Current preferences snapshot; defaults when the data directory is not bound.
    pub(crate) fn preferences_snapshot(&self) -> Preferences {
        let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        binding.as_ref().map(|s| s.effective()).unwrap_or_default()
    }

    pub(crate) fn scan_depth(&self) -> u8 {
        self.preferences_snapshot().discovery.scan_depth
    }

    pub fn set_clock(&self, clock: Clock) {
        *self.clock.write().unwrap_or_else(|p| p.into_inner()) = clock;
    }

    /// A handle that reads the current clock on every call, so `set_clock`
    /// can be called at any time.
    pub fn clock_handle(&self) -> Clock {
        let shared = self.clock.clone();
        Arc::new(move || shared.read().unwrap_or_else(|p| p.into_inner())())
    }

    #[allow(dead_code)] // consumed by Task 8 (avatars) / SP5 / SP6
    pub(crate) fn now(&self) -> std::time::SystemTime {
        self.clock.read().unwrap_or_else(|p| p.into_inner())()
    }

    /// Rebuilds the user environment from the current process. Preferences no
    /// longer carry a PATH override, so no store is read here.
    pub fn use_process_env(&self) {
        service_checkpoint(super::ServiceStage::ProcessEnvironment);
        let env = UserEnv::from_process(&[]);
        // Lock order: env_source → user_env.
        let mut source = self.env_source.lock().unwrap_or_else(|p| p.into_inner());
        *self.user_env.lock().unwrap_or_else(|p| p.into_inner()) = Some(env);
        *source = UserEnvSource::Process;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{DiscoveryEnv, Runner};
    use crate::service::project_tree_test_support as ts;
    use crate::test_common::TestRepo;
    use crate::types::project_tree::{CancelProjectScanRequest, RefreshProjectTreeRequest, ScanState};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

    fn depth_fixture() -> (Arc<Service>, TestRepo, String) {
        let data = TestRepo::empty();
        let project = TestRepo::empty();
        let service = Arc::new(Service::new(Runner::new(), env()));
        service.bind_data_dir(data.root.clone()).unwrap();
        service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
        service.attach_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
        service.bootstrap().unwrap();
        let project_id = ts::add_project(&service, project.root.clone()).unwrap();
        let view = ts::cache_view(&service, &project_id).unwrap();
        let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: "seed".into(),
            project_id: project_id.clone(),
            expected_generation: view.generation,
        }).unwrap();
        ts::refresh_with_candidate(
            &service,
            lease,
            ts::candidate(vec![ts::repository(project.root.clone(), ".", true)]),
        ).unwrap();
        (service, data, project_id)
    }

    fn update_depth(service: &Service, depth: u8) -> Result<SettingsResult, AppError> {
        let changes = PreferencesPatch {
            discovery: Some(DiscoveryPatch { scan_depth: Some(depth) }),
            ..PreferencesPatch::default()
        };
        service.update_settings(UpdateSettingsRequest { request_id: "depth".into(), changes })
    }

    fn begin_scan(service: &Service, project_id: &str, request_id: &str) -> crate::service::TreeScanLease {
        let view = ts::cache_view(service, project_id).unwrap();
        service.begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: request_id.into(),
            project_id: project_id.into(),
            expected_generation: view.generation,
        }).unwrap()
    }

    fn read_depth(service: &Service) -> u8 {
        service.get_settings(GetSettingsRequest { request_id: "get".into() }).unwrap()
            .preferences.discovery.scan_depth
    }

    #[test]
    fn settings_write_outcome_tracks_this_attempt_not_an_equal_or_later_value() {
        let data = TestRepo::empty();
        let service = Service::new(Runner::new(), env());
        service.bind_data_dir(data.root.clone()).unwrap();
        let save = |scan_depth| service.update_settings_with_outcome(UpdateSettingsRequest {
            request_id: "depth".into(),
            changes: PreferencesPatch {
                discovery: Some(DiscoveryPatch { scan_depth: Some(scan_depth) }),
                ..PreferencesPatch::default()
            },
        });

        save(5).unwrap();
        crate::store::fail_next_save_before_rename();
        let rejected = save(5).unwrap_err();
        assert_eq!(read_depth(&service), 5);
        assert_eq!(rejected.error.code, ErrorCode::StorageFailed);
        assert!(rejected.replacement.is_none());

        crate::store::fail_next_directory_sync();
        let sync_failed = save(7).unwrap_err();
        assert_eq!(sync_failed.error.code, ErrorCode::StorageFailed);
        assert_eq!(read_depth(&service), 7);
        save(9).unwrap();
        assert_eq!(sync_failed.replacement.unwrap().discovery.scan_depth, 7);
        assert_eq!(read_depth(&service), 9);
    }

    #[test]
    fn invalid_depth_is_rejected_before_the_scan_generation_changes() {
        let (service, data, project_id) = depth_fixture();
        let view = ts::cache_view(&service, &project_id).unwrap();
        let settings_generation = ts::settings_generation(&service);
        let changes = PreferencesPatch {
            discovery: Some(DiscoveryPatch { scan_depth: Some(17) }),
            ..PreferencesPatch::default()
        };
        let error = service.update_settings(UpdateSettingsRequest { request_id: "bad".into(), changes }).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("discovery.scanDepth"), "{error:?}");
        assert_eq!(read_depth(&service), 3);
        assert_eq!(ts::settings_generation(&service), settings_generation);
        assert_eq!(ts::cache_view(&service, &project_id).unwrap().generation, view.generation);
        assert!(!data.root.join("preferences-v1.json").exists());
    }

    #[test]
    fn depth_commit_revokes_old_scan() {
        let (service, _data, project_id) = depth_fixture();
        assert_eq!(read_depth(&service), 3);

        // Default depth is actually used by an admitted scan.
        let lease = begin_scan(&service, &project_id, "default");
        assert_eq!(ts::scan_depth(&lease), 3);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // A committed preference before admission is visible to the next scan.
        update_depth(&service, 5).unwrap();
        let lease = begin_scan(&service, &project_id, "settings-first");
        assert_eq!(ts::scan_depth(&lease), 5);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // A scan admitted first is revoked by the preference commit: its result
        // can never publish the old depth after the new value is effective.
        let lease = begin_scan(&service, &project_id, "old-owner");
        let old_generation = lease.generation;
        let settings_before = ts::settings_generation(&service);
        update_depth(&service, 7).unwrap();
        assert!(lease.cancel.is_cancelled(), "a committed depth change must signal the running scan");
        assert_eq!(read_depth(&service), 7);
        assert_eq!(ts::settings_generation(&service), settings_before + 1);
        let view = ts::cache_view(&service, &project_id).unwrap();
        assert_eq!(view.state, ScanState::Unscanned);
        assert!(view.generation > old_generation);
        assert_eq!(view.cached_count, 1, "the confirmed cache stays visible while unscanned");
        assert_eq!(service.refresh_project_tree(lease).unwrap_err().code, ErrorCode::StaleRequest);
        let settings_generation = ts::settings_generation(&service);
        let generation = ts::cache_view(&service, &project_id).unwrap().generation;
        update_depth(&service, 7).unwrap();
        assert_eq!(ts::settings_generation(&service), settings_generation, "an unchanged depth does not cancel scans");
        assert_eq!(ts::cache_view(&service, &project_id).unwrap().generation, generation);
        let lease = begin_scan(&service, &project_id, "new-depth");
        assert_eq!(ts::scan_depth(&lease), 7);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // Cancellation is a local token write and never waits for the commit
        // coordinator or a preference fsync.
        let lease = begin_scan(&service, &project_id, "cancel-local");
        let held = service.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let (tx, rx) = mpsc::channel();
        let worker = {
            let service = service.clone();
            let request = CancelProjectScanRequest {
                request_id: "cancel".into(),
                project_id: project_id.clone(),
                scan_request_id: "cancel-local".into(),
                generation: lease.generation,
            };
            std::thread::spawn(move || { let _ = tx.send(service.cancel_project_scan(request)); })
        };
        let cancelled = rx.recv_timeout(Duration::from_secs(2))
            .expect("cancel must not wait for the commit coordinator");
        assert!(cancelled.unwrap().cancelled);
        worker.join().unwrap();
        let (tx, rx) = mpsc::channel();
        let update = {
            let service = service.clone();
            std::thread::spawn(move || {
                let _ = tx.send(update_depth(&service, 13));
            })
        };
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err(), "a depth save waits for the existing scan's commit");
        drop(held);
        rx.recv_timeout(Duration::from_secs(2)).expect("depth save after release").unwrap();
        update.join().unwrap();
        assert_eq!(read_depth(&service), 13);
        ts::old_finally(&service, ts::scan_owner(&lease));
    }

    #[test]
    fn depth_commit_failures_and_capacity() {
        use std::os::unix::fs::PermissionsExt;
        let (service, data, project_id) = depth_fixture();
        assert_eq!(read_depth(&service), 3);

        let view = ts::cache_view(&service, &project_id).unwrap();
        let settings_generation = ts::settings_generation(&service);
        std::fs::set_permissions(&data.root, std::fs::Permissions::from_mode(0o500)).unwrap();
        let error = update_depth(&service, 9).unwrap_err();
        std::fs::set_permissions(&data.root, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(read_depth(&service), 3, "a pre-rename failure keeps the effective depth");
        assert_eq!(ts::settings_generation(&service), settings_generation, "a pre-rename failure keeps the scan generation");
        assert_eq!(ts::cache_view(&service, &project_id).unwrap().generation, view.generation);
        let lease = begin_scan(&service, &project_id, "old-depth");
        assert_eq!(ts::scan_depth(&lease), 3);
        ts::old_finally(&service, ts::scan_owner(&lease));

        let lease = begin_scan(&service, &project_id, "post-rename");
        let old_generation = lease.generation;
        let settings_generation = ts::settings_generation(&service);
        crate::store::fail_next_directory_sync();
        let error = update_depth(&service, 11).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(read_depth(&service), 11, "a post-rename failure still adopts the committed depth");
        assert_eq!(ts::settings_generation(&service), settings_generation + 1);
        let view = ts::cache_view(&service, &project_id).unwrap();
        assert_eq!(view.state, ScanState::Unscanned);
        assert!(view.generation > old_generation);
        assert_eq!(service.refresh_project_tree(lease).unwrap_err().code, ErrorCode::StaleRequest);
        let lease = begin_scan(&service, &project_id, "new-depth");
        assert_eq!(ts::scan_depth(&lease), 11);
        ts::old_finally(&service, ts::scan_owner(&lease));

        let file = data.root.join("preferences-v1.json");
        let before = std::fs::read(&file).unwrap();
        let settings_generation = ts::settings_generation(&service);
        ts::set_settings_generation(&service, crate::types::MAX_SAFE_INTEGER as u64);
        let error = update_depth(&service, 12).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleSession);
        assert_eq!(read_depth(&service), 11);
        assert_eq!(std::fs::read(&file).unwrap(), before, "checked settings exhaustion must not write");
        ts::set_settings_generation(&service, settings_generation);

        assert!(ts::set_project_generation(&service, &project_id, crate::types::MAX_SAFE_INTEGER as u64));
        let error = update_depth(&service, 12).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleSession);
        assert_eq!(read_depth(&service), 11);
        assert_eq!(std::fs::read(&file).unwrap(), before, "checked project generation exhaustion must not write");
    }
}
