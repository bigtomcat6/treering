//! Repository state storage: every read/modify/write sequence is serialized by
//! the `repo_states` mutex and never runs while the session lock is held.
use crate::git::{Budget, GitExec, Repo};
use crate::review::repo_key;
use crate::session::error;
use crate::store::millis;
use crate::types::*;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{attach, service_checkpoint, Service, ServiceStage};

const MAX_WARNINGS: usize = 32;
const ARCHIVE_SECONDS: u64 = 600;
const ARCHIVE_STDOUT_CAP: usize = 64 * 1024;
const ARCHIVE_STDERR_CAP: usize = 256 * 1024;

/// Owns one exclusively-created temporary archive path. Every failure path,
/// including a panic, removes the partial file; a successful rename disarms it.
struct ArchiveTemp {
    path: PathBuf,
    identity: (u64, u64),
    armed: bool,
}

impl ArchiveTemp {
    fn reserve(target: &Path) -> Result<Self, AppError> {
        for _ in 0..8 {
            let path = crate::integrations::archive::temp_target(target)?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(0o600).custom_flags(crate::sys::O_NOFOLLOW);
            match options.open(&path) {
                Ok(file) => {
                    let metadata = file.metadata()
                        .map_err(|_| error(ErrorCode::StorageFailed, "无法检查归档临时文件"))?;
                    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
                        let _ = fs::remove_file(&path);
                        return Err(error(ErrorCode::StorageFailed, "无法创建归档临时文件"));
                    }
                    return Ok(Self { path, identity: (metadata.dev(), metadata.ino()), armed: true });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(error(ErrorCode::StorageFailed, "无法创建归档临时文件")),
            }
        }
        Err(error(ErrorCode::StorageFailed, "无法创建归档临时文件"))
    }

    /// The reserve handle closes before Git runs, and Git reopens the path via
    /// `--output`. This check can only detect that the entry was replaced; it
    /// cannot prevent a runtime third party from redirecting that reopen. That
    /// path-swap window is outside the approved static attacker model.
    fn verify(&self) -> Result<(), AppError> {
        let metadata = fs::symlink_metadata(&self.path)
            .map_err(|_| error(ErrorCode::StorageFailed, "归档临时文件已丢失"))?;
        if !metadata.file_type().is_file()
            || metadata.file_type().is_symlink()
            || (metadata.dev(), metadata.ino()) != self.identity
        {
            return Err(error(ErrorCode::StorageFailed, "归档临时文件已被替换"));
        }
        Ok(())
    }

    fn disarm(&mut self) { self.armed = false; }
}

impl Drop for ArchiveTemp {
    fn drop(&mut self) {
        if self.armed { let _ = fs::remove_file(&self.path); }
    }
}

fn archive_failure_message(status: i32, stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    if text.is_empty() { return format!("git archive 退出码 {status}"); }
    let mut end = text.len().min(DIAGNOSTIC_BYTES);
    while !text.is_char_boundary(end) { end -= 1; }
    text[..end].to_owned()
}

fn ignored_config_warning(warnings: &mut Vec<Warning>, warning: Option<Warning>) {
    if let Some(warning) = warning {
        if warnings.len() < MAX_WARNINGS { warnings.push(warning); }
    }
}

fn config_warning(read: crate::repo_config_file::FileRead) -> Option<Warning> {
    match read {
        crate::repo_config_file::FileRead::Ignored(warning) => Some(warning),
        _ => None,
    }
}

impl Service {
    fn repo_state_store(&self) -> Result<std::sync::MutexGuard<'_, Option<crate::repo_state::RepoStateStore>>, AppError> {
        self.data_dir()?;
        let guard = self.repo_states.lock().unwrap_or_else(|p| p.into_inner());
        if guard.is_none() {
            return Err(error(ErrorCode::NotConfigured, "数据目录未初始化"));
        }
        Ok(guard)
    }
    fn state_repo(&self, repo_id: &str) -> Result<std::path::PathBuf, AppError> {
        Ok(self.lock()?.repo_binding(repo_id)?.root)
    }
    fn same_state_repo(&self, repo_id: &str, root: &std::path::Path) -> bool {
        self.state_repo(repo_id).is_ok_and(|current| current == root)
    }
    /// Resolve the current repository together with the Git executable and
    /// session epoch needed by the metadata guard. The caller performs every
    /// repository file IO after releasing the session lock, then revalidates.
    fn config_repo(&self, repo_id: &str) -> Result<(GitExec, Repo, u64), AppError> {
        let s = self.lock()?;
        let git = Self::git(&s)?;
        let repo = s.repo_binding(repo_id)?;
        Ok((git, repo, s.epoch))
    }
    /// Capture the root identity first, then run the existing metadata guard.
    /// The guard revokes on a replaced root; a root that became a symlink or a
    /// non-directory is already caught by the identity read and revoked here
    /// with the same diagnostic, so later calls only see `StaleSession`.
    fn config_guard(&self, git: &GitExec, repo: &Repo, epoch: u64) -> Result<(u64, u64), AppError> {
        let identity = crate::repo_config_file::root_identity(&repo.root);
        match (identity, self.revalidate_config(git, repo, epoch)) {
            (Some(identity), Ok(())) => Ok(identity),
            (_, Err(e)) => Err(e),
            (None, Ok(())) => {
                let mut s = self.lock()?;
                s.live()?;
                if s.epoch != epoch {
                    return Err(error(ErrorCode::StaleRequest, "仓库配置操作已过期"));
                }
                self.revoke_locked(&mut s);
                let live = s.live();
                drop(s);
                self.stop_watcher_if_unbound();
                live?;
                Err(error(ErrorCode::RepositoryChanged, "仓库路径已变化，请重新选择"))
            }
        }
    }
    /// Revalidate through the existing metadata guard and keep the operation
    /// diagnostic when the guard itself revokes this call's binding.
    fn revalidate_config(&self, git: &GitExec, repo: &Repo, epoch: u64) -> Result<(), AppError> {
        let budget = Budget::rpc();
        self.revalidate(git, repo, epoch, &budget, &mut false)?;
        self.finish_config_guard(epoch)
    }
    fn finish_config_guard(&self, epoch: u64) -> Result<(), AppError> {
        let s = self.lock()?;
        if s.epoch != epoch {
            s.live()?;
            return Err(error(ErrorCode::StaleRequest, "仓库配置操作已过期"));
        }
        Ok(())
    }

    pub fn get_repo_state(&self, req: GetRepoStateRequest) -> Result<RepoStateResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            self.data_dir()?;
            // Resolve the repository once so the store key and the configuration
            // file can never be redirected to another repository after a page
            // switch.
            let (git, repo, epoch) = self.config_repo(&req.repo_id)?;
            let key = repo_key(&repo.root);
            // Capture identity before the guard: if the root is swapped before
            // the guard runs, the guard fails (and revokes) instead of adopting
            // a new root.
            let identity = self.config_guard(&git, &repo, epoch)?;
            let (state, last_import_at, mut warnings) = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.get(&key)?
            };
            let read = crate::repo_config_file::read_config_file_checked(&repo.root, Some(identity));
            let pending_import = match &read {
                crate::repo_config_file::FileRead::Found(value) => crate::repo_config_file::pending_import(value, last_import_at),
                _ => None,
            };
            ignored_config_warning(&mut warnings, config_warning(read));
            // A root replaced during the read must not produce a stale answer.
            self.revalidate_config(&git, &repo, epoch)?;
            // A read never writes; the check only keeps a stale result from
            // being reported as the currently bound repository's state.
            if !self.same_state_repo(&req.repo_id, &repo.root) {
                return Err(error(ErrorCode::StaleRequest, "仓库状态读取已过期"));
            }
            Ok(RepoStateResult { state, last_import_at, pending_import, warnings })
        })();
        attach(result, &request_id)
    }

    pub fn export_repo_config(&self, req: ExportRepoConfigRequest) -> Result<ExportRepoConfigResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            self.data_dir()?;
            let (git, repo, epoch) = self.config_repo(&req.repo_id)?;
            let key = repo_key(&repo.root);
            // Capture identity before the guard: if the root is swapped before
            // the guard runs, the guard fails (and revokes) instead of adopting
            // a new root.
            let identity = self.config_guard(&git, &repo, epoch)?;
            let exported_at = millis(self.now());
            // The state is read under the store lock and the file is written
            // outside it, so a slow filesystem never blocks other repositories.
            let state = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.get(&key)?.0
            };
            let bytes = crate::repo_config_file::export_bytes(&state, exported_at);
            if bytes.is_empty() {
                return Err(error(ErrorCode::InvalidRequest, "仓库状态字段无法导出"));
            }
            let path = match crate::repo_config_file::write_config_file_checked(&repo.root, &bytes, Some(identity)) {
                Ok(path) => path,
                Err(e) => {
                    // A root or `.vscode` swapped mid-write revokes this binding
                    // like the guard does, so later calls only see StaleSession.
                    if e.code == ErrorCode::RepositoryChanged {
                        let _ = self.revalidate_config(&git, &repo, epoch);
                    }
                    return Err(e);
                }
            };
            {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.set_last_import(&key, exported_at)?;
            }
            // A root replaced after the rename still revokes this stale result.
            self.revalidate_config(&git, &repo, epoch)?;
            if !self.same_state_repo(&req.repo_id, &repo.root) {
                return Err(error(ErrorCode::StaleRequest, "仓库配置导出已过期"));
            }
            let (display, path_encoding) = crate::git::display_bytes(path.as_os_str().as_bytes());
            Ok(ExportRepoConfigResult { path: display, path_encoding, exported_at })
        })();
        attach(result, &request_id)
    }

    pub fn apply_repo_config_import(&self, req: ApplyRepoConfigImportRequest) -> Result<RepoStateResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            self.data_dir()?;
            let (git, repo, epoch) = self.config_repo(&req.repo_id)?;
            let key = repo_key(&repo.root);
            // Capture identity before the guard: if the root is swapped before
            // the guard runs, the guard fails (and revokes) instead of adopting
            // a new root.
            let identity = self.config_guard(&git, &repo, epoch)?;
            let read = crate::repo_config_file::read_config_file_checked(&repo.root, Some(identity));
            let value = match read {
                crate::repo_config_file::FileRead::Found(value) => value,
                _ => return Err(error(ErrorCode::RepositoryChanged, "配置文件已变化")),
            };
            if crate::repo_config_file::file_exported_at(&value) != Some(req.exported_at) {
                return Err(error(ErrorCode::RepositoryChanged, "配置文件已变化"));
            }
            // The file bytes above are this call's single re-read. The state is
            // loaded, validated and written under the store lock, so a rejected
            // import cannot leave a partially applied record.
            let (next, warnings) = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                let (state, _last_import_at, warnings) = store.get(&key)?;
                // Validate every field present before touching the store, so an
                // invalid file leaves the record byte-identical.
                let next = if req.apply {
                    crate::repo_config_file::apply_fields(&state, &value)
                        .map_err(|field| error(ErrorCode::InvalidRequest, &format!("配置文件字段不合法：{field}")))?
                } else {
                    state
                };
                // Serialization re-runs the contract field rules, so a value
                // the file shape accepted can never be stored in a shape the
                // IPC contract would reject.
                serde_json::to_value(&next)
                    .map_err(|_| error(ErrorCode::InvalidRequest, "导入的仓库状态字段不合法"))?;
                if req.apply { store.put(&key, &next)?; }
                store.set_last_import(&key, req.exported_at)?;
                (next, warnings)
            };
            // A root replaced during the import must not report success for the
            // old binding; the store key came from this binding only.
            self.revalidate_config(&git, &repo, epoch)?;
            if !self.same_state_repo(&req.repo_id, &repo.root) {
                return Err(error(ErrorCode::StaleRequest, "仓库配置导入已过期"));
            }
            Ok(RepoStateResult {
                state: next,
                last_import_at: req.exported_at,
                pending_import: None,
                warnings,
            })
        })();
        attach(result, &request_id)
    }

    pub fn open_url(&self, req: OpenUrlRequest) -> Result<OpenedResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            crate::integrations::url::validate_url(&req.url)?;
            let opener = self.opener.lock().unwrap_or_else(|p| p.into_inner()).clone()
                .ok_or_else(|| error(ErrorCode::NotConfigured, "URL 打开器未初始化"))?;
            opener.open_url(&req.url)?;
            Ok(OpenedResult { opened: true })
        })();
        attach(result, &request_id)
    }

    pub fn open_dir_diff(&self, req: OpenDirDiffRequest) -> Result<DirDiffResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            // Both modes need the user's Git configuration; graphical mode also
            // runs the tool under this exact environment.
            let env = self.current_user_env()?;
            let (git, repo, from, to, epoch) = {
                let s = self.lock()?;
                let git = Self::git(&s)?;
                let (repo, from, to) = s.details_endpoints(&req.repo_id, &req.query_id, &req.details_id)?;
                (git, repo, from, to, s.epoch)
            };
            let budget = Budget::with_duration(std::time::Duration::from_secs(10));
            let global = env.global_config_files();
            let mut metadata_revoked = false;
            // Strict read: the repository's configuration is parsed with
            // `git config`, never executed through a helper or tool.
            let config = self.revalidate(&git, &repo, epoch, &budget, &mut metadata_revoked)
                .and_then(|()| crate::git::config::read_repo_config(&self.runner, &git, &repo, &global, &budget));
            {
                let s = self.lock()?;
                if s.epoch != epoch {
                    s.live()?;
                    if super::own_metadata_revocation(&s, epoch, metadata_revoked) {
                        if let Err(e) = config { return Err(e); }
                    }
                    return Err(error(ErrorCode::StaleRequest, "目录 diff 操作已过期"));
                }
                // A newer graph query or details result must never be diffed
                // through an old identifier.
                s.details_endpoints(&req.repo_id, &req.query_id, &req.details_id)?;
            }
            let config = config?;
            let tool = crate::integrations::dir_diff::pick_tool(&config)?;
            let mut invalid_metadata = false;
            let launch: Result<DirDiffResult, AppError> = match tool {
                crate::integrations::dir_diff::DiffTool::Gui => {
                    let args = crate::integrations::dir_diff::gui_args(&from, to.as_deref());
                    let launcher=self.background.lock().unwrap_or_else(|p|p.into_inner()).clone()
                        .ok_or_else(|| error(ErrorCode::NotConfigured, "外部 diff 启动器未初始化"))?;
                    super::graph::metadata_gated(&self.runner, &git, &repo, &budget, &mut invalid_metadata, || {
                        Ok(match launcher.launch(&git.path, &repo.root, &args, &env, std::time::Duration::from_secs(2))? {
                            crate::integrations::launcher::LaunchOutcome::Launched => DirDiffResult {
                                mode: DirDiffMode::Gui, status: LaunchStatus::Launched, message: None,
                            },
                            crate::integrations::launcher::LaunchOutcome::Failed(message) => DirDiffResult {
                                mode: DirDiffMode::Gui, status: LaunchStatus::Failed, message: Some(message),
                            },
                        })
                    })
                }
                crate::integrations::dir_diff::DiffTool::Terminal => {
                    crate::integrations::terminal::ensure_supported()?;
                    let opener = self.opener.lock().unwrap_or_else(|p| p.into_inner()).clone()
                        .ok_or_else(|| error(ErrorCode::NotConfigured, "终端打开器未初始化"))?;
                    let app = self.settings_snapshot().str("integrations.terminalApp").to_owned();
                    let base = self.terminal_base.lock().unwrap_or_else(|p| p.into_inner()).clone();
                    let now = self.now();
                    super::graph::metadata_gated(&self.runner, &git, &repo, &budget, &mut invalid_metadata, || {
                        crate::integrations::terminal::launch(&base, opener.as_ref(), &app, &repo.root, &git.path,
                            &crate::integrations::terminal::ScriptCommand::DirDiff { from: from.clone(), to: to.clone() }, now)?;
                        Ok(DirDiffResult { mode: DirDiffMode::Terminal, status: LaunchStatus::Launched, message: None })
                    })
                }
            };
            let mut s = self.lock()?;
            if s.epoch != epoch {
                // The session now belongs to another repository. A metadata
                // failure observed on the old binding must only invalidate this
                // old request, never revoke the newly published one.
                s.live()?;
                return Err(error(ErrorCode::StaleRequest, "目录 diff 操作已过期"));
            }
            if invalid_metadata {
                if let Err(error) = launch {
                    self.revoke_locked(&mut s);
                    let live = s.live();
                    drop(s);
                    self.stop_watcher_if_unbound();
                    live?;
                    return Err(error);
                }
            }
            let result = launch?;
            // The launch happens outside the session lock; a page or query
            // change while it ran must not report success for the old binding.
            s.details_endpoints(&req.repo_id, &req.query_id, &req.details_id)?;
            Ok(result)
        })();
        attach(result, &request_id)
    }

    pub fn open_terminal(&self, req: OpenTerminalRequest) -> Result<OpenedResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            // Linux has no supported terminal launcher; reject before resolving
            // the target or touching the filesystem, never by claiming success.
            crate::integrations::terminal::ensure_supported()?;
            // The session lock only resolves the target and checks the action
            // slot. Verification, file IO and the opener all run outside it.
            let (git, repo, target, epoch) = {
                let s = self.lock()?;
                let git = Self::git(&s)?;
                let (repo, target) = match &req.command {
                    None => (s.repo_binding(&req.repo_id)?, None),
                    Some(TerminalCommand::RebaseInteractive { query_id, target }) => {
                        if s.action_running() { return Err(error(ErrorCode::Busy, "已有写操作正在进行")); }
                        let (repo, target) = s.resolve_target(&req.repo_id, query_id, target)?;
                        (repo, Some(target))
                    }
                };
                (git, repo, target, s.epoch)
            };
            let settings = self.settings_snapshot();
            let app = settings.str("integrations.terminalApp").to_owned();
            let sign = settings.bool("repository.sign.commits");
            let budget = Budget::with_duration(std::time::Duration::from_secs(15));
            let mut invalid_metadata = false;
            let mut command = crate::integrations::terminal::ScriptCommand::Shell;
            let work: Result<(), AppError> = (|| {
                if let Some(target) = &target {
                    let env = self.current_user_env()?;
                    let cancel = crate::exec::CancelToken::new();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
                    let extras = crate::actions::ActionExtras::default();
                    let ctx = crate::actions::ActionCtx {
                        reads: &self.action_reads, ops: &self.ops, git: &git, repo: &repo, env: &env, network_env: &env,
                        cancel: &cancel, deadline, write: crate::actions::WriteSettings::from_settings(&settings), extras: &extras,
                    };
                    let raw = match target {
                        crate::session::ResolvedTarget::Ref(r) => r.raw.clone(),
                        crate::session::ResolvedTarget::Commit(oid) => oid.as_bytes().to_vec(),
                    };
                    super::graph::metadata_gated(&self.runner, &git, &repo, &budget, &mut invalid_metadata, || match target {
                        crate::session::ResolvedTarget::Ref(r) => crate::actions::verify_ref(&ctx, r),
                        crate::session::ResolvedTarget::Commit(oid) => crate::actions::verify_commit(&ctx, oid),
                    })?;
                    command = crate::integrations::terminal::ScriptCommand::Rebase { sign, target: raw };
                }
                // The repository may have been switched or the target query
                // replaced during verification. Reject before creating any
                // file or opening an application for the old binding.
                {
                    let s = self.lock()?;
                    if s.epoch != epoch {
                        s.live()?;
                        return Err(error(ErrorCode::StaleRequest, "终端操作已过期"));
                    }
                    // A write action can take the public slot while verify_ref
                    // runs. Re-check it here, before any file or application is
                    // opened; a plain shell remains allowed during an action.
                    if target.is_some() && s.action_running() {
                        return Err(error(ErrorCode::Busy, "已有写操作正在进行"));
                    }
                    s.repo_binding(&req.repo_id)?;
                }
                let opener = self.opener.lock().unwrap_or_else(|p| p.into_inner()).clone()
                    .ok_or_else(|| error(ErrorCode::NotConfigured, "终端打开器未初始化"))?;
                let base = self.terminal_base.lock().unwrap_or_else(|p| p.into_inner()).clone();
                let now = self.now();
                super::graph::metadata_gated(&self.runner, &git, &repo, &budget, &mut invalid_metadata, || {
                    crate::integrations::terminal::launch(&base, opener.as_ref(), &app, &repo.root, &git.path, &command, now)
                })
            })();
            let mut s = self.lock()?;
            if s.epoch != epoch {
                s.live()?;
                return Err(error(ErrorCode::StaleRequest, "终端操作已过期"));
            }
            if invalid_metadata && work.is_err() {
                let error = work.err().unwrap();
                self.revoke_locked(&mut s);
                let live = s.live();
                drop(s);
                self.stop_watcher_if_unbound();
                live?;
                return Err(error);
            }
            work?;
            s.repo_binding(&req.repo_id)?;
            Ok(OpenedResult { opened: true })
        })();
        attach(result, &request_id)
    }

    pub fn create_archive(&self, req: CreateArchiveRequest) -> Result<ArchiveResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            let picker = self.save_picker.lock().unwrap_or_else(|p| p.into_inner()).clone()
                .ok_or_else(|| error(ErrorCode::NotConfigured, "归档保存对话框未初始化"))?;
            let env = self.current_user_env()?;
            // The first lock resolves the reference against the published query
            // snapshot and then gets out of the way of the native save dialog.
            let (git, repo, resolved, epoch) = {
                let s = self.lock()?;
                let git = Self::git(&s)?;
                let repo = s.repo_binding(&req.repo_id)?;
                let resolved = s.resolve_archive_ref(&req.repo_id, &req.query_id, &req.ref_id)?;
                if !matches!(resolved.kind, RefType::Head | RefType::Remote | RefType::Tag) {
                    return Err(error(ErrorCode::InvalidRef, "归档只支持本地分支、远程分支与标签"));
                }
                (git, repo, resolved, s.epoch)
            };
            let (short_display, _) = crate::git::display_bytes(resolved.short.as_encoded_bytes());
            let suggested = crate::integrations::archive::suggested_name(&short_display);
            // No session lock and no action slot are held while the picker runs.
            let Some(target) = picker.pick_archive(&suggested)? else {
                return Ok(ArchiveResult {
                    status: ArchiveStatus::Cancelled, path: None, path_encoding: None, message: None,
                });
            };
            let format = crate::integrations::archive::archive_format(&target)?;
            // Re-check the binding and take the shared action slot only after
            // the picker returned. A concurrent page switch or query replacement
            // rejects this old request without touching the new session.
            let lease = {
                let mut s = self.lock()?;
                if s.epoch != epoch {
                    s.live()?;
                    return Err(error(ErrorCode::StaleRequest, "归档操作已过期"));
                }
                let current = s.repo_binding(&req.repo_id)?;
                if current.root != repo.root {
                    return Err(error(ErrorCode::StaleRequest, "归档操作已过期"));
                }
                let again = s.resolve_archive_ref(&req.repo_id, &req.query_id, &req.ref_id)?;
                if again.raw != resolved.raw || again.kind != resolved.kind {
                    return Err(error(ErrorCode::StaleRequest, "归档操作已过期"));
                }
                s.begin_archive(&req.request_id)?
            };
            let cancel = lease.cancel.clone();
            let guard = super::actions::SlotGuard::new(&self.session, &self.watch, lease);
            let mut temp = ArchiveTemp::reserve(&target)?;
            let deadline = Instant::now() + Duration::from_secs(ARCHIVE_SECONDS);
            let completed: Result<ArchiveResult, AppError> = (|| {
                // The action runner performs the same metadata check as write
                // actions; a replacement observed here revokes this binding and
                // preserves the real diagnostic.
                self.revalidate_action(&git, &repo, epoch)?;
                let extras = crate::actions::ActionExtras::default();
                let ctx = crate::actions::ActionCtx {
                    reads: &self.action_reads, ops: &self.ops, git: &git, repo: &repo, env: &env,
                    network_env: &env, cancel: &cancel, deadline,
                    write: crate::actions::WriteSettings::default(), extras: &extras,
                };
                crate::actions::verify_ref(&ctx, &resolved)?;
                // Detection only: Git reopens this path with --output. These
                // identity checks notice a replacement, but cannot stop a
                // runtime third party from redirecting that reopen.
                temp.verify()?;
                let mut output = OsString::from("--output=");
                output.push(&temp.path);
                let args = [
                    OsString::from("archive"), OsString::from(format!("--format={format}")), output,
                    OsString::from("--end-of-options"), OsString::from(resolved.oid.as_str()),
                ];
                let policy = crate::exec::OpPolicy {
                    timeout: Duration::from_secs(ARCHIVE_SECONDS),
                    stdout_cap: ARCHIVE_STDOUT_CAP, stderr_cap: ARCHIVE_STDERR_CAP,
                };
                match self.ops.run(&git.path, &repo.root, &args, &env, b"", policy, &cancel) {
                    Ok(out) if out.status == 0 => {
                        temp.verify()?;
                        fs::rename(&temp.path, &target)
                            .map_err(|_| error(ErrorCode::StorageFailed, "无法写入归档文件"))?;
                        temp.disarm();
                        service_checkpoint(ServiceStage::ArchiveRenamed);
                        let (display, path_encoding) = crate::git::display_bytes(target.as_os_str().as_bytes());
                        Ok(ArchiveResult {
                            status: ArchiveStatus::Created, path: Some(display),
                            path_encoding: Some(path_encoding), message: None,
                        })
                    }
                    Ok(out) => Ok(ArchiveResult {
                        status: ArchiveStatus::Failed, path: None, path_encoding: None,
                        message: Some(archive_failure_message(out.status, &out.stderr)),
                    }),
                    Err(e) if e.code == ErrorCode::Cancelled => Ok(ArchiveResult {
                        status: ArchiveStatus::Cancelled, path: None, path_encoding: None, message: None,
                    }),
                    Err(e) => Err(e),
                }
            })();
            // A successful rename has already replaced the target: that is the
            // archive commit point. A page reload during the run may close the
            // old binding, but it must not rewrite the real outcome as a stale
            // failure. The slot still has to be released in every case.
            drop(temp);
            guard.finish();
            completed
        })();
        attach(result, &request_id)
    }

    pub fn update_repo_state(&self, req: UpdateRepoStateRequest) -> Result<RepoStateResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            self.data_dir()?;
            // The key comes from this binding, so a later repository switch can
            // never redirect the write into another repository's record.
            let root = self.state_repo(&req.repo_id)?;
            let key = repo_key(&root);
            let state = crate::repo_state::normalize(req.state);
            // Re-run every field rule before touching the store so an invalid
            // state cannot change the file. Serialization performs the same
            // checks the command boundary applied.
            serde_json::to_value(&state)
                .map_err(|e| error(ErrorCode::InvalidRequest, &format!("仓库状态字段不合法：{e}")))?;
            service_checkpoint(ServiceStage::RepoStateResolved);
            let (last_import_at, warnings) = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                // Capture load warnings (e.g. `storeQuarantined`) before the
                // write, then let `put` preserve the stored `lastImportAt`.
                let warnings = store.get(&key)?.2;
                (store.put(&key, &state)?, warnings)
            };
            // The write above can only have reached the repository resolved
            // before it; if the page switched, do not report another page's
            // repository as updated.
            if !self.same_state_repo(&req.repo_id, &root) {
                return Err(error(ErrorCode::StaleRequest, "仓库状态写入已过期"));
            }
            Ok(RepoStateResult { state, last_import_at, pending_import: None, warnings })
        })();
        attach(result, &request_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{git::{DiscoveryEnv, Runner}, test_common::{ActionFixture, TestRepo, TestService}};
    use std::sync::{Arc, mpsc};
    use std::time::Duration;

    struct FixedPicker(PathBuf);
    impl crate::integrations::archive::SavePicker for FixedPicker {
        fn pick_archive(&self, _: &str) -> Result<Option<PathBuf>, AppError> { Ok(Some(self.0.clone())) }
    }

    fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

    fn open(service: &TestService, t: &TestRepo) -> RepoInfo {
        service.add_and_open(&t.root).unwrap()
    }

    fn commit_one(t: &TestRepo) {
        t.write(b"a", b"one\n");
        t.commit("one");
    }

    #[test]
    fn switch_during_update_never_writes_the_new_repository_record() {
        let first = TestRepo::new(ObjectFormat::Sha1);
        let second = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&first);
        commit_one(&second);
        let data = TestRepo::empty();
        let s = Arc::new(TestService::new(Runner::new(), env()));
        s.bind_data_dir(data.root.clone()).unwrap();
        assert_eq!(s.bootstrap().unwrap().git, GitState::Ready);
        let first_repo = open(&s, &first);

        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = {
            let s = s.clone();
            let first_repo_id = first_repo.repo_id.clone();
            std::thread::spawn(move || {
                let _hook = super::super::TestServiceHook::install(move |stage| {
                    if stage == super::super::ServiceStage::RepoStateResolved {
                        ready_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                });
                let mut state = RepoState::default();
                state.name = Some("First".into());
                s.update_repo_state(UpdateRepoStateRequest {
                    request_id: "switch".into(), repo_id: first_repo_id, state,
                })
            })
        };
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let second_repo = open(&s, &second);
        release_tx.send(()).unwrap();
        let result = worker.join().unwrap();
        assert_eq!(result.unwrap_err().code, ErrorCode::StaleRequest);
        let file: serde_json::Value =
            serde_json::from_slice(&std::fs::read(data.root.join("repo-states.json")).unwrap()).unwrap();
        let repos = file["repos"].as_object().unwrap();
        assert!(!repos.contains_key(&repo_key(&second.root)), "switch wrote the new repository record");
        assert!(repos.contains_key(&repo_key(&first.root)), "the resolved repository may receive its own write");
        let current = s.get_repo_state(GetRepoStateRequest { request_id: "get".into(), repo_id: second_repo.repo_id }).unwrap();
        assert_eq!(current.state, RepoState::default());
        assert_eq!(current.last_import_at, 0);
    }

    #[test]
    fn archive_result_survives_invalidate_after_rename() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a.txt", b"alpha\n");
        t.commit("one");
        let f = Arc::new(ActionFixture::open(&t));
        let head = f.history.refs.iter().find(|r| r.r#type == RefType::Head)
            .expect("head ref").ref_id.clone();
        let dest = TestRepo::empty();
        let target = dest.root.join("renamed.tar");
        f.service.set_save_picker(Arc::new(FixedPicker(target.clone())));
        let (ready_tx, ready_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let worker = {
            let f = f.clone();
            std::thread::spawn(move || {
                let _hook = super::super::TestServiceHook::install(move |stage| {
                    if stage == super::super::ServiceStage::ArchiveRenamed {
                        ready_tx.send(()).unwrap();
                        release_rx.recv().unwrap();
                    }
                });
                f.service.create_archive(CreateArchiveRequest {
                    request_id: "renamedArchive".into(),
                    repo_id: f.repo.repo_id.clone(),
                    query_id: f.history.query_id.clone(),
                    ref_id: head,
                })
            })
        };
        // The archive is renamed into place but has not returned yet. A page
        // reload here must not rewrite the already committed result.
        ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        f.service.invalidate();
        release_tx.send(()).unwrap();
        let result = worker.join().unwrap().unwrap();
        assert_eq!(result.status, ArchiveStatus::Created);
        assert_eq!(result.path.as_deref(), Some(target.to_str().unwrap()));
        let out = std::process::Command::new("/usr/bin/tar").arg("-tf").arg(&target).output().unwrap();
        assert!(out.status.success(), "tar failed: {}", String::from_utf8_lossy(&out.stderr));
        assert!(String::from_utf8(out.stdout).unwrap().lines().any(|line| line == "a.txt"));
        assert!(!f.service.cancel_action(CancelActionRequest {
            request_id: "cancel".into(), action_request_id: "renamedArchive".into(),
        }).unwrap().cancelled, "the archive action slot must be released");
    }
}
