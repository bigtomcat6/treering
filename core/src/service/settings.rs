//! Service-level settings: data directory binding, settings commands, clock
//! and the user-environment source.
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::exec::UserEnv;
use crate::git::display_bytes;
use crate::session::error;
use crate::settings::{Settings, SettingsState, MAX_DEPTH_DEFAULT, MAX_DEPTH_KEY};
use crate::store::Clock;
use crate::types::*;

use super::{service_checkpoint, Service};

fn requested_max_depth(changes: &serde_json::Map<String, serde_json::Value>) -> Option<u8> {
    let value = changes.get(MAX_DEPTH_KEY)?;
    if value.is_null() {
        return Some(MAX_DEPTH_DEFAULT);
    }
    value.as_u64()
        .and_then(|value| u8::try_from(value).ok())
        .filter(|value| *value <= 16)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum UserEnvSource { Process, Fixed }

impl Service {
    /// Binds the data directory, creating it (0700) when missing, and opens the
    /// settings store. A second bind is rejected.
    pub fn bind_data_dir(&self, dir: PathBuf) -> Result<(), AppError> {
        {
            let mut bound = self.data_dir.lock().unwrap_or_else(|p| p.into_inner());
            if bound.is_some() { return Err(error(ErrorCode::InvalidRequest, "数据目录已绑定")); }
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(&dir).map_err(|_| error(ErrorCode::StorageFailed, "数据目录无法创建"))?;
            let state = SettingsState::open(&dir).map_err(|_| error(ErrorCode::StorageFailed, "设置无法读取"))?;
            *self.settings.lock().unwrap_or_else(|p| p.into_inner()) = Some(state);
            *self.reviews.lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::review::ReviewStore::open(&dir));
            *self.repo_states.lock().unwrap_or_else(|p| p.into_inner()) = Some(crate::repo_state::RepoStateStore::open(&dir));
            *bound = Some(dir);
        }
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
            platform: "macOS arm64".to_string(),
        })
    }

    pub fn get_settings(&self, req: GetSettingsRequest) -> Result<SettingsResult, AppError> {
        let _ = req;
        let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        let state = binding.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
        Ok(state.result())
    }

    pub fn update_settings(&self, req: UpdateSettingsRequest) -> Result<SettingsResult, AppError> {
        // The commit coordinator serializes tree state changes, scan admission
        // and depth-changing settings saves. Lock order is coordinator →
        // settings or coordinator → tree, never both settings and tree.
        let _commit = self.tree.commit.lock().unwrap_or_else(|p| p.into_inner());
        let requested_depth = requested_max_depth(&req.changes);
        let old_depth = {
            let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
            binding.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?
                .effective().max_depth()
        };
        // Prepare every checked generation before any settings write. A
        // capacity failure therefore leaves the file and the effective depth
        // untouched.
        let depth_plan = match requested_depth {
            Some(depth) if depth != old_depth => self.tree.prepare_depth_change()?,
            _ => None,
        };
        let mut binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        let state = binding.as_mut().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
        let extra_path_changed = req.changes.contains_key("git.extraPath");
        let old_extra = state.effective().paths("git.extraPath");
        let outcome = state.apply(&req.changes, req.ui_state.as_ref());
        let committed = state.last_write_committed();
        let new_depth = state.effective().max_depth();
        // Lock order: settings → env_source → user_env, held until the
        // environment is published so a concurrent Fixed source cannot be
        // overwritten by a stale Process rebuild.
        let source = self.env_source.lock().unwrap_or_else(|p| p.into_inner());
        service_checkpoint(super::ServiceStage::SettingsEnvironment);
        if (outcome.is_ok() || committed) && extra_path_changed && *source == UserEnvSource::Process {
            let new_extra = state.effective().paths("git.extraPath");
            if new_extra != old_extra {
                let env = UserEnv::from_process(&new_extra);
                *self.user_env.lock().unwrap_or_else(|p| p.into_inner()) = Some(env);
            }
        }
        let result = state.result();
        drop(source);
        // The settings lock is released before adopting the depth, and the
        // coordinator still excludes remove/alias/reorder from this window.
        drop(binding);
        if committed && depth_plan.is_some() && new_depth != old_depth {
            self.tree.apply_depth_change(depth_plan.expect("checked depth plan"));
        }
        outcome?;
        Ok(result)
    }

    /// Current settings snapshot; defaults when the data directory is not bound.
    pub(crate) fn settings_snapshot(&self) -> Settings {
        let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        binding.as_ref().map(|s| s.effective()).unwrap_or_else(Settings::defaults)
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

    /// Rebuilds the user environment from the current process with the
    /// `git.extraPath` setting and records the source as `Process`.
    pub fn use_process_env(&self) {
        // Hold the settings lock through publication: a concurrent
        // update_settings must either be fully before or fully after this
        // environment, never leave a stale extraPath published.
        let binding = self.settings.lock().unwrap_or_else(|p| p.into_inner());
        let extra = binding.as_ref().map(|s| s.effective()).unwrap_or_else(Settings::defaults).paths("git.extraPath");
        service_checkpoint(super::ServiceStage::ProcessEnvironment);
        let env = UserEnv::from_process(&extra);
        // Lock order: settings → env_source → user_env.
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
    use crate::test_common::{git_binary, TestRepo, TestService};
    use crate::types::project_tree::{CancelProjectScanRequest, RefreshProjectTreeRequest, ScanState};
    use serde_json::{json, Value};
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

    fn bind(dir: &std::path::Path) -> TestService {
        let s = TestService::new(Runner::new(), env());
        s.bind_data_dir(dir.to_owned()).unwrap();
        s
    }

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

    fn update_depth(service: &Service, depth: Value) -> Result<SettingsResult, AppError> {
        let mut changes = serde_json::Map::new();
        changes.insert("maxDepthOfRepoSearch".into(), depth);
        service.update_settings(UpdateSettingsRequest { request_id: "depth".into(), changes, ui_state: None })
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
            .values["maxDepthOfRepoSearch"].as_u64().unwrap() as u8
    }

    fn extra(path: &str) -> UpdateSettingsRequest {
        let mut changes = serde_json::Map::new();
        changes.insert("git.extraPath".into(), json!([path]));
        UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }
    }

    fn path_contains(env: &UserEnv, needle: &str) -> bool {
        env.var("PATH").unwrap().to_str().unwrap().contains(needle)
    }

    #[test]
    fn update_settings_holds_locks_through_environment_publication() {
        let dir = TestRepo::empty().root.clone();
        let s = Arc::new(bind(&dir));
        s.use_process_env();
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = {
            let s = s.clone();
            std::thread::spawn(move || {
                let _hook = super::super::TestServiceHook::install(move |stage| {
                    if stage == super::super::ServiceStage::SettingsEnvironment {
                        ready_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                });
                s.update_settings(extra("/opt/atomic/bin"))
            })
        };
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(s.settings.try_lock().is_err(), "settings lock must be held until the environment is published");
        assert!(s.env_source.try_lock().is_err(), "source lock must be held until the environment is published");
        assert!(s.tree.commit.try_lock().is_err(), "the commit coordinator is held across the settings save");
        assert!(s.tree.inner.try_lock().is_ok(), "settings and tree store locks are never held together");
        assert!(s.session.try_lock().is_ok(), "settings saves never hold the Session lock");
        assert!(s.repo_states.try_lock().is_ok(), "settings saves never hold repo_states");
        release_tx.send(()).unwrap();
        worker.join().unwrap().unwrap();
        assert!(path_contains(&s.current_user_env().unwrap(), "/opt/atomic/bin"));
    }

    #[test]
    fn use_process_env_holds_settings_lock_through_publication() {
        let dir = TestRepo::empty().root.clone();
        let s = Arc::new(bind(&dir));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = {
            let s = s.clone();
            std::thread::spawn(move || {
                let _hook = super::super::TestServiceHook::install(move |stage| {
                    if stage == super::super::ServiceStage::ProcessEnvironment {
                        ready_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                });
                s.use_process_env();
            })
        };
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(s.settings.try_lock().is_err(), "use_process_env must hold the settings lock until publication");
        let update = {
            let s = s.clone();
            std::thread::spawn(move || s.update_settings(extra("/opt/latest/bin")))
        };
        release_tx.send(()).unwrap();
        worker.join().unwrap();
        update.join().unwrap().unwrap();
        assert!(path_contains(&s.current_user_env().unwrap(), "/opt/latest/bin"));
    }

    #[test]
    fn committed_directory_sync_error_still_updates_process_env() {
        let dir = TestRepo::empty().root.clone();
        let s = bind(&dir);
        s.use_process_env();
        crate::store::fail_next_directory_sync();
        let error = s.update_settings(extra("/opt/committed/bin")).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert!(error.message.contains("设置已替换，但目录同步失败，断电持久性无法确认"), "{error:?}");
        let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
        assert_eq!(result.values["git.extraPath"], json!(["/opt/committed/bin"]));
        assert!(path_contains(&s.current_user_env().unwrap(), "/opt/committed/bin"));
    }

    #[test]
    fn committed_directory_sync_error_leaves_fixed_environment_unchanged() {
        let dir = TestRepo::empty().root.clone();
        let s = bind(&dir);
        let home = TestRepo::empty();
        let global = home.root.join("gitconfig");
        std::fs::write(&global, b"[user]\n\tname = F\n\temail = f@example.invalid\n").unwrap();
        s.set_user_env(UserEnv::for_test(&home.root, &global, &git_binary()));
        let before = s.current_user_env().unwrap();
        crate::store::fail_next_directory_sync();
        let error = s.update_settings(extra("/opt/fixed/bin")).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(s.current_user_env().unwrap(), before);
        let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
        assert_eq!(result.values["git.extraPath"], json!(["/opt/fixed/bin"]));
    }

    #[test]
    fn depth_commit_revokes_old_scan() {
        let (service, _data, project_id) = depth_fixture();
        assert_eq!(read_depth(&service), 3);

        // Default depth is actually used by an admitted scan.
        let lease = begin_scan(&service, &project_id, "default");
        assert_eq!(ts::scan_depth(&lease), 3);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // A committed setting before admission is visible to the next scan.
        update_depth(&service, json!(5)).unwrap();
        let lease = begin_scan(&service, &project_id, "settings-first");
        assert_eq!(ts::scan_depth(&lease), 5);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // A scan admitted first is revoked by the settings commit: its result
        // can never publish the old depth after the new value is effective.
        let lease = begin_scan(&service, &project_id, "old-owner");
        let old_generation = lease.generation;
        let settings_before = ts::settings_generation(&service);
        update_depth(&service, json!(7)).unwrap();
        assert_eq!(read_depth(&service), 7);
        assert_eq!(ts::settings_generation(&service), settings_before + 1);
        let view = ts::cache_view(&service, &project_id).unwrap();
        assert_eq!(view.state, ScanState::Unscanned);
        assert!(view.generation > old_generation);
        assert_eq!(view.cached_count, 1, "the confirmed cache stays visible while unscanned");
        assert_eq!(service.refresh_project_tree(lease).unwrap_err().code, ErrorCode::StaleRequest);
        let settings_generation = ts::settings_generation(&service);
        let generation = ts::cache_view(&service, &project_id).unwrap().generation;
        update_depth(&service, json!(7)).unwrap();
        assert_eq!(ts::settings_generation(&service), settings_generation, "an unchanged depth does not cancel scans");
        assert_eq!(ts::cache_view(&service, &project_id).unwrap().generation, generation);
        let lease = begin_scan(&service, &project_id, "new-depth");
        assert_eq!(ts::scan_depth(&lease), 7);
        ts::old_finally(&service, ts::scan_owner(&lease));

        // Cancellation is a local token write and never waits for the commit
        // coordinator or a settings fsync.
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
                let _ = tx.send(update_depth(&service, json!(13)));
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
        let error = update_depth(&service, json!(9)).unwrap_err();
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
        let error = update_depth(&service, json!(11)).unwrap_err();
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

        let file = data.root.join("settings.json");
        let before = std::fs::read(&file).unwrap();
        let settings_generation = ts::settings_generation(&service);
        ts::set_settings_generation(&service, crate::types::MAX_SAFE_INTEGER as u64);
        let error = update_depth(&service, json!(12)).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleSession);
        assert_eq!(read_depth(&service), 11);
        assert_eq!(std::fs::read(&file).unwrap(), before, "checked settings exhaustion must not write");
        ts::set_settings_generation(&service, settings_generation);

        assert!(ts::set_project_generation(&service, &project_id, crate::types::MAX_SAFE_INTEGER as u64));
        let error = update_depth(&service, json!(12)).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleSession);
        assert_eq!(read_depth(&service), 11);
        assert_eq!(std::fs::read(&file).unwrap(), before, "checked project generation exhaustion must not write");
    }
}