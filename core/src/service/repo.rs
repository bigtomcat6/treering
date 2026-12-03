//! Repository state storage: every read/modify/write sequence is serialized by
//! the `repo_states` mutex and never runs while the session lock is held.
use crate::git::{Budget, GitExec, Repo};
use crate::review::repo_key;
use crate::session::error;
use crate::types::*;
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::{attach, service_checkpoint, Service, ServiceStage};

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
    /// session epoch needed by the existing metadata guard. Storage IO happens
    /// after the session lock is released and is revalidated below.
    fn state_repo_with_git(&self, repo_id: &str) -> Result<(GitExec, Repo, u64), AppError> {
        let s = self.lock()?;
        let git = Self::git(&s)?;
        let repo = s.repo_binding(repo_id)?;
        Ok((git, repo, s.epoch))
    }
    /// The same metadata authority used by graph/details reads. A replaced
    /// root (including a symlink) revokes the session instead of serving cached
    /// repository state from the old binding.
    fn revalidate_state(&self, git: &GitExec, repo: &Repo, epoch: u64) -> Result<(), AppError> {
        let budget = Budget::rpc();
        self.revalidate(git, repo, epoch, &budget, &mut false)?;
        let s = self.lock()?;
        if s.epoch != epoch {
            s.live()?;
            return Err(error(ErrorCode::StaleRequest, "仓库状态操作已过期"));
        }
        Ok(())
    }
    pub fn get_repo_state(&self, req: GetRepoStateRequest) -> Result<RepoStateResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            self.data_dir()?;
            // Resolve the repository once so the store key can never be
            // redirected to another repository after a page switch. The native
            // store has no repository-file side channel, but the metadata
            // authority still rejects a replaced root.
            let (git, repo, epoch) = self.state_repo_with_git(&req.repo_id)?;
            let key = repo_key(&repo.root);
            self.revalidate_state(&git, &repo, epoch)?;
            let (state, warnings) = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.get(&key)?
            };
            // A root replaced during the read must not produce a stale answer.
            self.revalidate_state(&git, &repo, epoch)?;
            // A read never writes; the check only keeps a stale result from
            // being reported as the currently bound repository's state.
            if !self.same_state_repo(&req.repo_id, &repo.root) {
                return Err(error(ErrorCode::StaleRequest, "仓库状态读取已过期"));
            }
            Ok(RepoStateResult { state, warnings })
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
                    let app = "Terminal".to_owned();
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
            let app = "Terminal".to_owned();
            let sign = false;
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
                        cancel: &cancel, deadline, write: crate::actions::WriteSettings::default(), extras: &extras,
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

    /// One restore of the T16 view for `repo_id`. It reads through the existing
    /// typed store parse without creating, quarantining, repairing or migrating
    /// anything. A missing record is silent defaults; an invalid or unreadable
    /// record is defaults plus a warning naming the reason.
    ///
    /// In a writable window this also captures the opaque T16-only save handle
    /// from the same live binding. The handle is the only accepted save input:
    /// it carries the originating service/store and the exact raw-root identity
    /// captured here, so a pending view save can finish after the page switches
    /// to another repository without weakening `update_repo_state`'s stale-ID
    /// validation.
    pub fn restore_repo_view(&self, req: GetRepoStateRequest) -> Result<RepoViewResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            let store_dir = self.data_dir()?;
            // Resolve the key from the live binding exactly once, so a later
            // page switch can never redirect this read to another repository.
            let (git, repo, epoch) = self.state_repo_with_git(&req.repo_id)?;
            let key = repo_key(&repo.root);
            self.revalidate_state(&git, &repo, epoch)?;
            let read_only = self.is_project_tree_read_only();
            // The restore path never quarantines or rewrites: use the existing
            // preserving read-only parser for both writable and browse-only
            // windows. A writable window still gets the save handle below.
            let (view, warnings) = {
                // A browse-only binding keeps no writable store. Lock the same
                // slot without requiring an initialized store, and parse the
                // existing file through `JsonStore::load_read_only`.
                let guard = self
                    .repo_states
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match guard.as_ref() {
                    Some(store) => store.restore_view_read_only(&key)?,
                    None => {
                        let store = crate::repo_state::RepoStateStore::open(&store_dir);
                        store.restore_view_read_only(&key)?
                    }
                }
            };
            self.revalidate_state(&git, &repo, epoch)?;
            if !self.same_state_repo(&req.repo_id, &repo.root) {
                return Err(error(ErrorCode::StaleRequest, "仓库视图读取已过期"));
            }
            let identity = match std::fs::metadata(&repo.root) {
                Ok(metadata) => (metadata.dev(), metadata.ino()),
                Err(_) => return Err(error(ErrorCode::RepositoryChanged, "仓库根目录不可用")),
            };
            let handle = (!read_only).then(|| RepoViewSaveHandle {
                service: self.instance,
                store: store_dir,
                root: repo.root.clone(),
                key,
                identity,
            });
            Ok(RepoViewResult { view, warnings, handle })
        })();
        attach(result, &request_id)
    }

    /// Save only the T16-owned fields through an opaque handle captured by a
    /// live restore. The key and root identity cannot be supplied by the caller;
    /// the handle carries both. The handle may finish a pending save after the
    /// page moved to another repository, but only while this service still owns
    /// the same data-directory writer lease and the captured root is unchanged.
    pub fn save_repo_view(&self, req: UpdateRepoViewRequest) -> Result<RepoViewResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            let handle = &req.handle;
            if handle.service != self.instance {
                return Err(error(ErrorCode::StaleRequest, "仓库视图保存句柄已过期"));
            }
            let data_dir = self.data_dir()?;
            if handle.store != data_dir || self.is_project_tree_read_only() {
                return Err(AppError::new("", ErrorCode::ReadOnly, "仓库视图为只读", false));
            }
            if crate::review::repo_key(&handle.root) != handle.key {
                return Err(error(ErrorCode::StaleRequest, "仓库视图保存句柄已过期"));
            }
            match std::fs::metadata(&handle.root) {
                Ok(metadata) if (metadata.dev(), metadata.ino()) == handle.identity => {}
                _ => return Err(error(ErrorCode::RepositoryChanged, "仓库根目录已替换")),
            }
            let (view, warnings) = {
                let guard = self.repo_state_store()?;
                let store = guard
                    .as_ref()
                    .ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                // The save's tests must see a stable root identity; revalidate
                // happened before the handle was issued, and the lease check
                // above binds this writer to the same store.
                store.save_view(&handle.key, &req.patch)?
            };
            service_checkpoint(ServiceStage::RepoStateResolved);
            Ok(RepoViewResult { view, warnings, handle: Some(handle.clone()) })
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
            let warnings = {
                let guard = self.repo_state_store()?;
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                // Capture load warnings (e.g. `storeQuarantined`) before the
                // write. `put` preserves an obsolete `lastImportAt` on native
                // records without exposing or interpreting it.
                let warnings = store.get(&key)?.1;
                store.put(&key, &state)?;
                warnings
            };
            // The write above can only have reached the repository resolved
            // before it; if the page switched, do not report another page's
            // repository as updated.
            if !self.same_state_repo(&req.repo_id, &root) {
                return Err(error(ErrorCode::StaleRequest, "仓库状态写入已过期"));
            }
            Ok(RepoStateResult { state, warnings })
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
