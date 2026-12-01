//! Native SP3.3 remote-config writes.
//!
//! The only supported writes are: add one remote without an immediate fetch,
//! and same-name independent edits of the first fetch/push URL. Both take the
//! repository's real `config.lock` before reading or deciding, stage every
//! change through `git config --file`, then install the staged file once.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::Mutex,
};

use crate::{
    git::{
        config::{parse_config_list, ConfigEntry},
        strict_run, Budget, GitExec, Repo, Runner,
    },
    sys::{self, O_NOFOLLOW},
    types::AppError,
    types::ErrorCode,
};

/// One config read is bounded like the other strict config reads.
const CONFIG_CAP: usize = 1024 * 1024;
/// In-memory revision tokens are process-bound and bounded.
const REVISION_CAP: usize = 4096;

fn error(code: ErrorCode, message: &str) -> AppError {
    AppError::new("", code, message, false)
}
fn git_io_error(code: ErrorCode) -> AppError {
    error(code, "无法读取远程配置")
}
fn safe_git_error(e: AppError) -> AppError {
    match e.code {
        ErrorCode::Timeout => error(ErrorCode::Timeout, "动作已超时"),
        ErrorCode::Cancelled => error(ErrorCode::Cancelled, "动作已取消"),
        ErrorCode::Busy => error(ErrorCode::Busy, "Git 正在忙"),
        ErrorCode::StaleRequest => error(ErrorCode::StaleRequest, "Git 已关闭"),
        ErrorCode::OutputLimit => error(ErrorCode::OutputLimit, "仓库配置过大"),
        _ => git_io_error(ErrorCode::GitFailed),
    }
}

/// Exact bytes and identity of the repository's common Git config file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MainConfig {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub dev: u64,
    pub ino: u64,
    pub mode: u32,
}

/// Compact, non-secret binding of a whole repository config snapshot. The
/// digest is internal only; the opaque revision token is random and never
/// derived from config bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConfigStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mode: u32,
    pub digest: u64,
}

fn config_digest(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

impl MainConfig {
    pub(crate) fn stamp(&self) -> ConfigStamp {
        ConfigStamp {
            dev: self.dev,
            ino: self.ino,
            len: self.bytes.len() as u64,
            mode: self.mode,
            digest: config_digest(&self.bytes),
        }
    }
}

fn common_dir_is_current(repo: &Repo) -> bool {
    fs::symlink_metadata(&repo.common_dir)
        .ok()
        .filter(|meta| meta.is_dir() && !meta.file_type().is_symlink())
        .is_some_and(|meta| (meta.dev(), meta.ino()) == repo.identity()[2])
}

/// Read the actual common config (not worktree config, not includes) without
/// following symlinks. The file is bounded to the same size as config replies.
pub(crate) fn read_main_config(repo: &Repo) -> Result<MainConfig, AppError> {
    let path = repo.common_dir.join("config");
    if !common_dir_is_current(repo) {
        return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
    }
    let before = fs::symlink_metadata(&path).map_err(|_| error(ErrorCode::RepoUnavailable, "仓库配置不可用"))?;
    if before.file_type().is_symlink() || !before.is_file() || before.len() > CONFIG_CAP as u64 {
        return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(&path)
        .map_err(|_| error(ErrorCode::RepoUnavailable, "仓库配置不可用"))?;
    let meta = file.metadata().map_err(|_| error(ErrorCode::RepoUnavailable, "仓库配置不可用"))?;
    if !meta.file_type().is_file() || meta.len() > CONFIG_CAP as u64
        || (meta.dev(), meta.ino()) != (before.dev(), before.ino())
        || !common_dir_is_current(repo) {
        return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize + 1);
    file.take(CONFIG_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| error(ErrorCode::RepoUnavailable, "仓库配置不可用"))?;
    if bytes.len() > CONFIG_CAP {
        return Err(error(ErrorCode::OutputLimit, "仓库配置过大"));
    }
    Ok(MainConfig {
        path,
        bytes,
        dev: meta.dev(),
        ino: meta.ino(),
        mode: meta.mode() & 0o7777,
    })
}

/// Re-read and require byte-for-byte identity with a previously read snapshot.
pub(crate) fn same_config(repo: &Repo, expected: &MainConfig) -> Result<(), AppError> {
    let now = read_main_config(repo)?;
    if now.dev != expected.dev || now.ino != expected.ino || now.mode != expected.mode || now.bytes != expected.bytes {
        return Err(error(ErrorCode::StaleRequest, "仓库配置已变化，请重新读取"));
    }
    Ok(())
}

fn config_args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

fn remaining(ctx_deadline: std::time::Instant) -> Result<Budget, AppError> {
    let d = ctx_deadline.saturating_duration_since(std::time::Instant::now());
    if d.is_zero() {
        return Err(error(ErrorCode::Timeout, "动作已超时"));
    }
    Ok(Budget::with_duration(d.min(std::time::Duration::from_secs(10))))
}

/// Parse `git config --file <path> --no-includes --list -z` from a real file.
pub(crate) fn file_entries(
    reads: &Runner,
    git: &GitExec,
    repo: &Repo,
    path: &Path,
    deadline: std::time::Instant,
) -> Result<Vec<ConfigEntry>, AppError> {
    let budget = remaining(deadline)?;
    let path = OsString::from(path);
    let args = config_args(&["config", "--file"]);
    let mut full = args;
    full.push(path);
    full.extend(config_args(&["--no-includes", "--list", "-z"]));
    let out = strict_run(reads, git, repo, &full, &[], CONFIG_CAP, 10, &budget).map_err(safe_git_error)?;
    if out.status != 0 || !out.stderr.is_empty() {
        return Err(git_io_error(ErrorCode::GitFailed));
    }
    parse_config_list(&out.stdout).map_err(|_| error(ErrorCode::ParseError, "无法解析仓库配置"))
}

fn has_include(entries: &[ConfigEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.section == b"include" || entry.section == b"includeif"
    })
}

/// Worktree config is a second config scope that this write path never edits.
fn git_bool(value: Option<&[u8]>) -> bool {
    match value {
        None => true,
        Some(v) => {
            let v = v.trim_ascii();
            let v = String::from_utf8_lossy(v).to_ascii_lowercase();
            match v.as_str() {
                "false" | "no" | "off" | "0" | "" => false,
                "true" | "yes" | "on" | "1" => true,
                _ => true,
            }
        }
    }
}
fn has_worktree_extension(entries: &[ConfigEntry]) -> bool {
    entries.iter().any(|entry| {
        entry.section == b"extensions"
            && entry.subsection.is_none()
            && entry.name == b"worktreeconfig"
            && git_bool(entry.value.as_deref())
    })
}

fn url_lists_from(entries: &[ConfigEntry], name: &[u8]) -> (Vec<Vec<u8>>, Vec<Vec<u8>>, Vec<Vec<u8>>) {
    let mut url = Vec::new();
    let mut pushurl = Vec::new();
    let mut fetch = Vec::new();
    for entry in entries {
        if entry.section != b"remote" || entry.subsection.as_deref() != Some(name) {
            continue;
        }
        let value = entry.value.clone().unwrap_or_default();
        match entry.name.as_slice() {
            b"url" => url.push(value),
            b"pushurl" => pushurl.push(value),
            b"fetch" => fetch.push(value),
            _ => {}
        }
    }
    (url, pushurl, fetch)
}

/// The snapshot a revision token is bound to. Tokens are random; this state
/// stays in memory and is never serialized or included in a diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RemoteState {
    pub stamp: ConfigStamp,
    pub url: Vec<Vec<u8>>,
    pub pushurl: Vec<Vec<u8>>,
    pub fetch: Vec<Vec<u8>>,
}
impl RemoteState {
    fn from_entries(main: &MainConfig, entries: &[ConfigEntry], name: &[u8]) -> Self {
        let (url, pushurl, fetch) = url_lists_from(entries, name);
        Self { stamp: main.stamp(), url, pushurl, fetch }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RevisionEntry {
    token: String,
    state: RemoteState,
}

#[derive(Default)]
struct RevisionInner {
    entries: HashMap<(Vec<u8>, Vec<u8>), RevisionEntry>,
    order: VecDeque<(Vec<u8>, Vec<u8>)>,
}

pub(crate) struct RemoteRevisions {
    inner: Mutex<RevisionInner>,
}
impl Default for RemoteRevisions {
    fn default() -> Self { Self { inner: Mutex::new(RevisionInner::default()) } }
}

/// Process-wide revision registry. It is created on first use, never persisted,
/// and every token is bound to one repository and one remote name.
static REVISIONS: std::sync::LazyLock<RemoteRevisions> = std::sync::LazyLock::new(RemoteRevisions::default);

pub(crate) fn revisions() -> &'static RemoteRevisions { &REVISIONS }

fn revision_key(repo: &Repo, name: &[u8]) -> (Vec<u8>, Vec<u8>) {
    (repo.common_dir.as_os_str().as_bytes().to_vec(), name.to_vec())
}

impl RemoteRevisions {
    /// Return the existing token only when every byte of the bound snapshot is
    /// still identical; otherwise issue a fresh opaque token.
    pub(crate) fn issue(
        &self,
        repo: &Repo,
        name: &[u8],
        state: &RemoteState,
    ) -> Result<Option<String>, AppError> {
        let key = revision_key(repo, name);
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(existing) = guard.entries.get(&key) {
            if existing.state == *state {
                return Ok(Some(existing.token.clone()));
            }
        }
        let token = format!("rr{}", sys::random_hex(16).map_err(|_| error(ErrorCode::StorageFailed, "无法生成远程配置修订号"))?);
        let existed = guard.entries.insert(key.clone(), RevisionEntry { token: token.clone(), state: state.clone() }).is_some();
        if !existed {
            guard.order.push_back(key);
        }
        while guard.entries.len() > REVISION_CAP {
            if let Some(old) = guard.order.pop_front() {
                guard.entries.remove(&old);
            } else {
                break;
            }
        }
        Ok(Some(token))
    }

    /// Fail closed for unknown, foreign, or stale revisions.
    pub(crate) fn verify(
        &self,
        repo: &Repo,
        name: &[u8],
        expected: &str,
        state: &RemoteState,
    ) -> bool {
        let key = revision_key(repo, name);
        let guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        match guard.entries.get(&key) {
            Some(entry) => constant_eq(&entry.token, expected) && entry.state == *state,
            None => false,
        }
    }
}

fn constant_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (left, right) in a.iter().zip(b) {
        diff |= left ^ right;
    }
    diff == 0
}

/// Parse `git config --local --includes --show-origin --name-only -z ...`.
fn effective_remote_keys(
    reads: &Runner,
    git: &GitExec,
    repo: &Repo,
    deadline: std::time::Instant,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>, AppError> {
    let budget = remaining(deadline)?;
    let args = config_args(&[
        "config", "--local", "--includes", "--show-origin", "--name-only", "-z",
        "--get-regexp", r"^remote\.",
    ]);
    let out = strict_run(reads, git, repo, &args, &[], CONFIG_CAP, 10, &budget).map_err(safe_git_error)?;
    if out.status != 0 && out.status != 1 {
        return Err(git_io_error(ErrorCode::GitFailed));
    }
    if !out.stderr.is_empty() {
        return Err(git_io_error(ErrorCode::GitFailed));
    }
    if out.stdout.is_empty() {
        return Ok(Vec::new());
    }
    let body = out.stdout.strip_suffix(&[0]).ok_or_else(|| error(ErrorCode::ParseError, "无法解析仓库配置"))?;
    let fields = body.split(|b| *b == 0).collect::<Vec<_>>();
    if fields.len() % 2 != 0 {
        return Err(error(ErrorCode::ParseError, "无法解析仓库配置"));
    }
    Ok(fields.chunks_exact(2).map(|pair| (pair[0].to_vec(), pair[1].to_vec())).collect())
}

fn origin_is_main(origin: &[u8], repo: &Repo, main: &MainConfig) -> bool {
    let Ok(raw) = std::str::from_utf8(origin) else { return false; };
    let Some(path) = raw.strip_prefix("file:") else { return false; };
    let path = PathBuf::from(OsString::from_vec(path.as_bytes().to_vec()));
    let path = if path.is_absolute() { path } else { repo.root.join(path) };
    fs::canonicalize(path).ok().as_deref() == Some(main.path.as_path())
}

fn remote_name_of_key(key: &[u8]) -> Option<Vec<u8>> {
    let rest = key.strip_prefix(b"remote.")?;
    let dot = rest.iter().rposition(|b| *b == b'.')?;
    if dot == 0 {
        return None;
    }
    Some(rest[..dot].to_vec())
}

fn check_no_inherited(keys: &[(Vec<u8>, Vec<u8>)], repo: &Repo, main: &MainConfig, target: &[u8]) -> Result<(), AppError> {
    for (origin, key) in keys {
        if let Some(name) = remote_name_of_key(key) {
            if name == target && !origin_is_main(origin, repo, main) {
                return Err(error(ErrorCode::NotConfigured, "该远程配置来自其他配置源，无法安全修改"));
            }
        }
    }
    Ok(())
}

fn all_remote_names(keys: &[(Vec<u8>, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut names = Vec::new();
    for (_, key) in keys {
        if let Some(name) = remote_name_of_key(key) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// True only while the conventional sentinel and common dir are absent/current.
pub(crate) fn config_lock_absent(repo: &Repo) -> bool {
    if !common_dir_is_current(repo) { return false; }
    match repo.common_dir.join("config.lock").symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        _ => false,
    }
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_WRITABLE_SNAPSHOT_COMPARE: std::cell::Cell<Option<Box<dyn FnOnce()>>> = const { std::cell::Cell::new(None) };
}

/// Sample the sentinel after checking the snapshot, at revision publication.
pub(crate) fn writable_snapshot_is_current(repo: &Repo, main: &MainConfig) -> bool {
    #[cfg(test)]
    BEFORE_WRITABLE_SNAPSHOT_COMPARE.with(|hook| {
        if let Some(hook) = hook.take() { hook(); }
    });
    same_config(repo, main).is_ok()
        && config_lock_absent(repo)
        // Git may have renamed the config and released the lock while we read
        // the old inode. Confirm it is still the inode named by the path.
        && main.path.symlink_metadata().is_ok_and(|meta| (meta.dev(), meta.ino()) == (main.dev, main.ino))
}

/// Build candidate revision states for the config read.
/// `main` is the caller-captured config snapshot, so the displayed repository
/// read and each revision token refer to one snapshot. The caller must check
/// `writable_snapshot_is_current` before issuing revisions.
pub(crate) fn writable_states_with_main(
    reads: &Runner,
    git: &GitExec,
    repo: &Repo,
    main: &MainConfig,
    deadline: std::time::Instant,
) -> HashMap<Vec<u8>, RemoteState> {
    // A live or stale lock means another writer may be staging; never mint a
    // writable revision from a snapshot that is not authoritative.
    if !config_lock_absent(repo) { return HashMap::new(); }
    let result = (|| -> Result<HashMap<Vec<u8>, RemoteState>, AppError> {
        let entries = file_entries(reads, git, repo, &main.path, deadline)?;
        if has_include(&entries) || has_worktree_extension(&entries) {
            return Ok(HashMap::new());
        }
        let keys = effective_remote_keys(reads, git, repo, deadline)?;
        let mut inherited: Vec<Vec<u8>> = Vec::new();
        for (origin, key) in &keys {
            let Some(name) = remote_name_of_key(key) else { continue; };
            if !origin_is_main(origin, repo, main) && !inherited.contains(&name) {
                inherited.push(name);
            }
        }
        let mut states = HashMap::new();
        for (_, key) in &keys {
            let Some(name) = remote_name_of_key(key) else { continue; };
            if states.contains_key(&name) || inherited.contains(&name) {
                continue;
            }
            let (url, pushurl, fetch) = url_lists_from(&entries, &name);
            if url.is_empty() && fetch.is_empty() && pushurl.is_empty() {
                continue;
            }
            states.insert(name.clone(), RemoteState::from_entries(main, &entries, &name));
        }
        // Verify the candidate's effective local state before publication.
        if !config_lock_absent(repo) || same_config(repo, main).is_err() {
            return Ok(HashMap::new());
        }
        let rechecked = effective_remote_keys(reads, git, repo, deadline)?;
        if rechecked != keys {
            return Ok(HashMap::new());
        }
        Ok(states)
    })();
    result.unwrap_or_default()
}

use std::sync::atomic::{AtomicU64, Ordering};

/// Exclusive sentinel at the repository's real `config.lock`. Only the sentinel
/// is public to Git; staged bytes live in a private file and are never read
/// back from a path another process could have replaced.
pub(crate) struct ConfigLock {
    path: PathBuf,
    identity: (u64, u64),
    /// Keep the sentinel inode allocated for the lock lifetime. Otherwise a
    /// replacement created after unlink can reuse the same (dev, ino) on Linux
    /// and pass the identity check.
    file: File,
    armed: bool,
}

impl ConfigLock {
    pub(crate) fn acquire(repo: &Repo) -> Result<Self, AppError> {
        if !common_dir_is_current(repo) {
            return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
        }
        let path = repo.common_dir.join("config.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&path)
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::AlreadyExists {
                    error(ErrorCode::Busy, "仓库配置正在被其他进程修改")
                } else {
                    error(ErrorCode::GitFailed, "无法锁定仓库配置")
                }
            })?;
        let meta = file.metadata().map_err(|_| error(ErrorCode::GitFailed, "无法锁定仓库配置"))?;
        Ok(Self { path, identity: (meta.dev(), meta.ino()), file, armed: true })
    }

    fn check_identity(&self) -> Result<(), AppError> {
        let held = self.file.metadata().map_err(|_| error(ErrorCode::GitFailed, "仓库配置锁定文件已被替换"))?;
        let meta = fs::symlink_metadata(&self.path).map_err(|_| error(ErrorCode::GitFailed, "仓库配置锁定文件已被替换"))?;
        if !held.file_type().is_file() || (held.dev(), held.ino()) != self.identity
            || !meta.file_type().is_file() || (meta.dev(), meta.ino()) != self.identity {
            return Err(error(ErrorCode::GitFailed, "仓库配置锁定文件已被替换"));
        }
        Ok(())
    }
}

impl Drop for ConfigLock {
    fn drop(&mut self) {
        if !self.armed { return; }
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_file() && (meta.dev(), meta.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Private staging file, never named `config.lock`.
pub(crate) struct ConfigStage {
    path: PathBuf,
    identity: (u64, u64),
    /// Keep the current stage inode allocated so a replaced path cannot reuse
    /// its (dev, ino) on Linux. `staged` rotates it after Git rewrites the file.
    file: File,
    armed: bool,
}
static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

impl ConfigStage {
    pub(crate) fn create(repo: &Repo) -> Result<Self, AppError> {
        for _ in 0..8 {
            let sequence = STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let path = repo.common_dir.join(format!(".treering-config-stage-{}-{sequence}", std::process::id()));
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(O_NOFOLLOW)
                .open(&path)
            {
                Ok(file) => {
                    let meta = file.metadata().map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
                    return Ok(Self { path, identity: (meta.dev(), meta.ino()), file, armed: true });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(error(ErrorCode::GitFailed, "无法写入仓库配置")),
            }
        }
        Err(error(ErrorCode::GitFailed, "无法写入仓库配置"))
    }

    pub(crate) fn path(&self) -> &Path { &self.path }

    /// Seed the private stage with the exact bytes read under the sentinel.
    pub(crate) fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), AppError> {
        let meta = self.file.metadata().map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        if !meta.file_type().is_file() || (meta.dev(), meta.ino()) != self.identity {
            return Err(error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"));
        }
        self.file.set_len(0).map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        self.file.seek(SeekFrom::Start(0)).map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        (&self.file).write_all(bytes).map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        self.file.sync_all().map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        // The seed went to the pinned inode. If the pathname disappeared or
        // was replaced meanwhile, Git must not be handed a fresh empty stage.
        self.check_identity()
    }

    /// Verify that both the retained descriptor and the stage pathname still
    /// name the same regular inode.
    fn check_identity(&self) -> Result<(), AppError> {
        let held = self.file.metadata().map_err(|_| error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"))?;
        let meta = fs::symlink_metadata(&self.path).map_err(|_| error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"))?;
        if !held.file_type().is_file() || (held.dev(), held.ino()) != self.identity
            || !meta.file_type().is_file() || (meta.dev(), meta.ino()) != self.identity {
            return Err(error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"));
        }
        Ok(())
    }

    /// `git config --file` rewrites the private stage; adopt and retain that new
    /// inode so a later replacement cannot reuse it. Open read-only so an
    /// owner-read-only successor can still be pinned, chmodded by descriptor,
    /// and removed on failure.
    pub(crate) fn staged(&mut self) -> Result<(), AppError> {
        let file = OpenOptions::new()
            .read(true)
            // Reach the descriptor type check without waiting on a FIFO.
            .custom_flags(O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.path)
            .map_err(|_| error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"))?;
        let meta = file.metadata().map_err(|_| error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"))?;
        if !meta.file_type().is_file() {
            return Err(error(ErrorCode::GitFailed, "仓库配置暂存文件已被替换"));
        }
        self.identity = (meta.dev(), meta.ino());
        self.file = file;
        Ok(())
    }

    /// Apply mode/fsync through the verified descriptor and atomically install
    /// the private stage. The conventional sentinel and the config snapshot are
    /// revalidated immediately before the rename.
    pub(crate) fn install(mut self, repo: &Repo, expected: &MainConfig, lock: &ConfigLock) -> Result<(), AppError> {
        lock.check_identity()?;
        if !common_dir_is_current(repo) {
            return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
        }
        same_config(repo, expected)?;
        self.check_identity()?;
        self.file.set_permissions(fs::Permissions::from_mode(expected.mode))
            .map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        self.file.sync_all().map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        lock.check_identity()?;
        same_config(repo, expected)?;
        if !common_dir_is_current(repo) {
            return Err(error(ErrorCode::RepoUnavailable, "仓库配置不可用"));
        }
        self.check_identity()?;
        fs::rename(&self.path, &expected.path).map_err(|_| error(ErrorCode::GitFailed, "无法写入仓库配置"))?;
        if let Ok(dir) = File::open(&repo.common_dir) { let _ = dir.sync_all(); }
        self.armed = false;
        Ok(())
    }
}

impl Drop for ConfigStage {
    fn drop(&mut self) {
        if !self.armed { return; }
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if meta.file_type().is_file() && (meta.dev(), meta.ino()) == self.identity {
                let _ = fs::remove_file(&self.path);
            }
        }
    }
}

/// Verify that a target remote is safe to modify under the current lock.
pub(crate) fn ensure_writable(
    reads: &Runner,
    git: &GitExec,
    repo: &Repo,
    main: &MainConfig,
    entries: &[ConfigEntry],
    target: &[u8],
    deadline: std::time::Instant,
) -> Result<(), AppError> {
    if has_include(entries) || has_worktree_extension(entries) {
        return Err(error(ErrorCode::NotConfigured, "该仓库配置含继承或工作树配置，无法安全修改远程"));
    }
    let keys = effective_remote_keys(reads, git, repo, deadline)?;
    check_no_inherited(&keys, repo, main, target)?;
    if !keys.iter().any(|(_, key)| remote_name_of_key(key).as_deref() == Some(target)) {
        return Err(error(ErrorCode::InvalidRequest, "未知的远程"));
    }
    let (url, _, fetch) = url_lists_from(entries, target);
    if url.is_empty() && fetch.is_empty() {
        return Err(error(ErrorCode::InvalidRequest, "未知的远程"));
    }
    Ok(())
}

/// Check that a new remote name is unused in every local config scope.
pub(crate) fn ensure_unused(
    reads: &Runner,
    git: &GitExec,
    repo: &Repo,
    main: &MainConfig,
    entries: &[ConfigEntry],
    name: &[u8],
    deadline: std::time::Instant,
) -> Result<(), AppError> {
    if has_include(entries) || has_worktree_extension(entries) {
        return Err(error(ErrorCode::NotConfigured, "该仓库配置含继承或工作树配置，无法安全修改远程"));
    }
    let keys = effective_remote_keys(reads, git, repo, deadline)?;
    if all_remote_names(&keys).iter().any(|seen| seen.as_slice() == name) {
        return Err(error(ErrorCode::InvalidRequest, "远程已存在"));
    }
    if entries.iter().any(|entry| {
        entry.section == b"remote" && entry.subsection.as_deref() == Some(name)
    }) {
        return Err(error(ErrorCode::InvalidRequest, "远程已存在"));
    }
    let _ = main;
    Ok(())
}

/// State used by the action after locking: exact current config plus lists.
pub(crate) fn locked_state(main: &MainConfig, entries: &[ConfigEntry], name: &[u8]) -> RemoteState {
    RemoteState::from_entries(main, entries, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;
    use crate::types::ObjectFormat;
    use std::os::unix::fs::MetadataExt;

    fn fixture() -> (TestRepo, Repo) {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let reads = Runner::new();
        let git = crate::git::discover_git(
            &reads,
            &crate::git::DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] },
            &Budget::rpc(),
        ).unwrap();
        let repo = t.repo(&reads, &git);
        (t, repo)
    }

    #[test]
    fn replaced_lock_sentinel_is_never_chmoded_installed_or_deleted() {
        let (_t, repo) = fixture();
        let config = repo.common_dir.join("config");
        let before = fs::read(&config).unwrap();
        let before_mode = fs::metadata(&config).unwrap().mode() & 0o777;
        let lock = ConfigLock::acquire(&repo).unwrap();
        let mut stage = ConfigStage::create(&repo).unwrap();
        let main = read_main_config(&repo).unwrap();
        stage.write_bytes(&main.bytes).unwrap();

        // Fixture-only replacement of the conventional sentinel inode.
        fs::remove_file(&lock.path).unwrap();
        fs::write(&lock.path, b"foreign\n").unwrap();
        fs::set_permissions(&lock.path, fs::Permissions::from_mode(0o600)).unwrap();

        let error = stage.install(&repo, &main, &lock).unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
        assert_eq!(fs::read(&config).unwrap(), before, "a replaced sentinel must not install staged bytes");
        assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, before_mode, "config mode must stay untouched");
        assert_eq!(fs::read(&lock.path).unwrap(), b"foreign\n");
        let sentinel = lock.path.clone();
        drop(lock);
        assert_eq!(fs::read(&sentinel).unwrap(), b"foreign\n", "a foreign sentinel must never be deleted");
    }

    #[test]
    fn replaced_private_stage_is_never_installed() {
        let (_t, repo) = fixture();
        let config = repo.common_dir.join("config");
        let before = fs::read(&config).unwrap();
        let lock = ConfigLock::acquire(&repo).unwrap();
        let mut stage = ConfigStage::create(&repo).unwrap();
        let main = read_main_config(&repo).unwrap();
        stage.write_bytes(&main.bytes).unwrap();
        let stage_path = stage.path().to_path_buf();
        fs::remove_file(&stage_path).unwrap();
        fs::write(&stage_path, b"foreign\n").unwrap();

        let error = stage.install(&repo, &main, &lock).unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
        assert_eq!(fs::read(&config).unwrap(), before, "a replaced private stage must not install");
        assert_eq!(fs::read(&stage_path).unwrap(), b"foreign\n", "a foreign stage must never be deleted");
    }

    #[test]
    fn seeded_stage_fails_closed_when_its_pathname_disappears() {
        let (_t, repo) = fixture();
        let mut stage = ConfigStage::create(&repo).unwrap();
        let stage_path = stage.path().to_path_buf();
        fs::remove_file(&stage_path).unwrap();

        let error = stage.write_bytes(b"# comments only\n").unwrap_err();
        assert_eq!(error.code, ErrorCode::GitFailed);
        assert!(!stage_path.exists(), "Git must not receive a freshly created empty stage");
    }

    #[test]
    fn read_only_successor_stage_is_pinned_and_installed() {
        let (_t, repo) = fixture();
        let config = repo.common_dir.join("config");
        let before = fs::read(&config).unwrap();
        let before_mode = fs::metadata(&config).unwrap().mode() & 0o777;
        let lock = ConfigLock::acquire(&repo).unwrap();
        let mut stage = ConfigStage::create(&repo).unwrap();
        let main = read_main_config(&repo).unwrap();
        stage.write_bytes(&main.bytes).unwrap();
        let stage_path = stage.path().to_path_buf();
        let successor = repo.common_dir.join(".treering-read-only-successor");
        fs::write(&successor, &main.bytes).unwrap();
        fs::set_permissions(&successor, fs::Permissions::from_mode(0o400)).unwrap();
        fs::rename(&successor, &stage_path).unwrap();

        stage.staged().unwrap();
        stage.install(&repo, &main, &lock).unwrap();
        assert_eq!(fs::read(&config).unwrap(), before);
        assert_eq!(fs::metadata(&config).unwrap().mode() & 0o777, before_mode);
        assert!(!stage_path.exists());
    }

    #[test]
    fn read_only_successor_stage_is_removed_on_drop() {
        let (_t, repo) = fixture();
        let mut stage = ConfigStage::create(&repo).unwrap();
        let stage_path = stage.path().to_path_buf();
        let successor = repo.common_dir.join(".treering-read-only-cleanup");
        fs::write(&successor, b"# copied config\n").unwrap();
        fs::set_permissions(&successor, fs::Permissions::from_mode(0o400)).unwrap();
        fs::rename(&successor, &stage_path).unwrap();

        stage.staged().unwrap();
        drop(stage);
        assert!(!stage_path.exists(), "an adopted read-only successor must be removed");
    }
}
