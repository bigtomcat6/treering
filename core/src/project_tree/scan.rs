use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    os::unix::{
        ffi::OsStrExt,
        fs::MetadataExt,
    },
    path::{Path, PathBuf},
};

use crate::git::{
    classify_project_root, ensure_git_executable_outside, Budget, GitExec, ReadCancellation, Repo,
    RootKind, Runner,
};
use crate::types::project_tree::{ScanReason, ScanState};
use crate::types::{AppError, ErrorCode, Warning};

pub const MAX_DEPTH: u8 = 16;
pub const MAX_DIRECTORIES: u64 = 20_000;
pub const MAX_ENTRIES: u64 = 100_000;
pub const MAX_REPOSITORIES: u64 = 1_000;
pub const MAX_PATH_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_CANDIDATE_BYTES: u64 = 16 * 1024 * 1024;
pub const MAX_WARNINGS: usize = 32;

#[derive(Debug, Clone)]
pub struct ScannedRepository {
    pub repo: Repo,
    pub relative_path: PathBuf,
    pub project_root: bool,
}

#[derive(Debug, Clone)]
pub struct ScanPruned {
    pub path: PathBuf,
    pub reason: ScanReason,
}

#[derive(Debug, Clone)]
pub struct ScanCandidate {
    pub state: ScanState,
    pub reason: Option<ScanReason>,
    pub max_depth: u8,
    pub repositories: Vec<ScannedRepository>,
    pub pruned: Vec<ScanPruned>,
    pub warnings: Vec<Warning>,
    pub directories: u64,
    pub entries: u64,
    pub path_bytes: u64,
    pub candidate_bytes: u64,
}

fn warning(code: &str, message: &str) -> Warning {
    Warning { code: code.into(), message: message.into() }
}

fn reason_for(error: &AppError) -> ScanReason {
    match error.code {
        ErrorCode::PermissionDenied => ScanReason::PermissionDenied,
        ErrorCode::Timeout => ScanReason::TimeLimit,
        ErrorCode::OutputLimit => ScanReason::ByteLimit,
        ErrorCode::Cancelled => ScanReason::Cancelled,
        _ => ScanReason::InvalidMetadata,
    }
}

fn root_reason(error: &AppError) -> ScanReason {
    match error.code {
        ErrorCode::PermissionDenied => ScanReason::PermissionDenied,
        ErrorCode::Timeout => ScanReason::TimeLimit,
        ErrorCode::OutputLimit => ScanReason::ByteLimit,
        ErrorCode::Cancelled => ScanReason::Cancelled,
        ErrorCode::RepoUnavailable | ErrorCode::NotRepository | ErrorCode::RepositoryChanged => ScanReason::RootUnavailable,
        _ => ScanReason::InvalidMetadata,
    }
}

struct Accumulator {
    state: ScanState,
    reason: Option<ScanReason>,
    hard_stop: bool,
    max_depth: u8,
    repositories: Vec<ScannedRepository>,
    pruned: Vec<ScanPruned>,
    warnings: Vec<Warning>,
    directories: u64,
    entries: u64,
    path_bytes: u64,
    pruned_bytes: u64,
    candidate_bytes: u64,
}

impl Accumulator {
    fn new(max_depth: u8) -> Self {
        Self {
            state: ScanState::Complete,
            reason: None,
            hard_stop: false,
            max_depth: max_depth.min(MAX_DEPTH),
            repositories: Vec::new(),
            pruned: Vec::new(),
            warnings: Vec::new(),
            directories: 0,
            entries: 0,
            path_bytes: 0,
            pruned_bytes: 0,
            candidate_bytes: 0,
        }
    }

    fn warn(&mut self, code: &str, message: &str) {
        if self.warnings.len() < MAX_WARNINGS - 1 {
            self.warnings.push(warning(code, message));
        } else if self.warnings.len() == MAX_WARNINGS - 1 {
            self.warnings.push(warning("treeWarningsTruncated", "扫描警告超过上限，已截断。"));
        }
    }

    fn problem(&mut self, reason: ScanReason, code: &str, message: &str) {
        if self.hard_stop || self.state == ScanState::Cancelled || self.state == ScanState::Failed {
            return;
        }
        if self.state == ScanState::Complete {
            self.state = ScanState::Partial;
            self.reason = Some(reason);
        }
        self.warn(code, message);
    }

    fn stop(&mut self, reason: ScanReason) {
        if self.state == ScanState::Cancelled {
            return;
        }
        self.state = ScanState::Partial;
        self.reason = Some(reason);
        self.hard_stop = true;
    }

    fn fail(&mut self, reason: ScanReason, code: &str, message: &str) {
        self.state = ScanState::Failed;
        self.reason = Some(reason);
        self.hard_stop = true;
        self.warn(code, message);
    }

    fn cancel(&mut self) {
        self.state = ScanState::Cancelled;
        self.reason = Some(ScanReason::Cancelled);
        self.hard_stop = true;
    }

    fn add_repository(&mut self, repo: Repo, relative_path: PathBuf, project_root: bool) {
        if self.repositories.len() >= MAX_REPOSITORIES as usize {
            self.stop(ScanReason::RepositoryLimit);
            return;
        }
        let bytes = repository_bytes(&repo, &relative_path);
        if self.candidate_bytes.saturating_add(bytes) > MAX_CANDIDATE_BYTES {
            self.stop(ScanReason::ByteLimit);
            return;
        }
        self.candidate_bytes += bytes;
        self.repositories.push(ScannedRepository { repo, relative_path, project_root });
    }

    fn retain_pruned(&mut self, stack_bytes: u64, current_bytes: u64, path: PathBuf, reason: ScanReason) -> bool {
        let held = stack_bytes.saturating_add(self.pruned_bytes).saturating_add(current_bytes);
        self.path_bytes = self.path_bytes.max(held);
        if held > MAX_PATH_BYTES {
            self.stop(ScanReason::ByteLimit);
            return false;
        }
        self.pruned_bytes = self.pruned_bytes.saturating_add(current_bytes);
        self.pruned.push(ScanPruned { path, reason });
        true
    }

    fn finish(mut self) -> ScanCandidate {
        if self.state != ScanState::Complete {
            self.repositories.clear();
        }
        ScanCandidate {
            state: self.state,
            reason: self.reason,
            max_depth: self.max_depth,
            repositories: self.repositories,
            pruned: self.pruned,
            warnings: self.warnings,
            directories: self.directories,
            entries: self.entries,
            path_bytes: self.path_bytes,
            candidate_bytes: self.candidate_bytes,
        }
    }
}

fn repository_bytes(repo: &Repo, relative_path: &Path) -> u64 {
    let paths = [
        repo.root.as_os_str().as_bytes(),
        repo.git_dir.as_os_str().as_bytes(),
        repo.common_dir.as_os_str().as_bytes(),
        relative_path.as_os_str().as_bytes(),
    ];
    paths.into_iter().map(|bytes| bytes.len() as u64).sum::<u64>().saturating_add(64)
}

fn scan_io(error: &std::io::Error, message: &str) -> AppError {
    let code = if error.kind() == std::io::ErrorKind::PermissionDenied {
        ErrorCode::PermissionDenied
    } else {
        ErrorCode::RepoUnavailable
    };
    AppError::new("", code, &format!("{message}: {error}"), true)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    File,
    Other,
}

trait ScanFs {
    fn entries(&self, path: &Path, visit: &mut dyn FnMut(OsString, EntryKind) -> Result<(), AppError>) -> Result<(), AppError>;
    fn identity(&self, path: &Path) -> Result<(u64, u64), AppError>;
}

struct RealFs;

impl ScanFs for RealFs {
    fn entries(&self, path: &Path, visit: &mut dyn FnMut(OsString, EntryKind) -> Result<(), AppError>) -> Result<(), AppError> {
        let directory = fs::read_dir(path).map_err(|error| scan_io(&error, "项目目录不可读"))?;
        for entry in directory {
            let entry = entry.map_err(|error| scan_io(&error, "项目目录条目不可读"))?;
            let file_type = entry.file_type().map_err(|error| scan_io(&error, "项目目录条目不安全"))?;
            let kind = if file_type.is_dir() {
                EntryKind::Directory
            } else if file_type.is_file() {
                EntryKind::File
            } else {
                EntryKind::Other
            };
            visit(entry.file_name(), kind)?;
        }
        Ok(())
    }

    fn identity(&self, path: &Path) -> Result<(u64, u64), AppError> {
        let metadata = fs::symlink_metadata(path).map_err(|error| scan_io(&error, "项目目录元数据不可用"))?;
        if !metadata.is_dir() || metadata.file_type().is_symlink() {
            return Err(AppError::new("", ErrorCode::RepoUnavailable, "项目目录不是真实目录", true));
        }
        Ok((metadata.dev(), metadata.ino()))
    }
}

trait Clock {
    fn check(&self) -> Result<(), AppError>;
}

struct BudgetClock<'a>(&'a Budget);
impl Clock for BudgetClock<'_> {
    fn check(&self) -> Result<(), AppError> {
        self.0.remaining().map(|_| ())
    }
}

fn stop_error() -> AppError {
    AppError::new("", ErrorCode::Cancelled, "扫描停止", false)
}

fn skip_directory(bytes: &[u8]) -> bool {
    bytes.first() == Some(&b'.')
        || matches!(bytes, b"node_modules" | b"target" | b"dist" | b"build" | b"venv")
}

fn path_held(stack_bytes: u64, pruned_bytes: u64, current_bytes: u64, held_names: u64) -> u64 {
    stack_bytes
        .saturating_add(pruned_bytes)
        .saturating_add(current_bytes)
        .saturating_add(held_names)
}

fn relative_path(root: &Path, path: &Path, depth: u8) -> PathBuf {
    if depth == 0 {
        PathBuf::from(".")
    } else {
        path.strip_prefix(root).unwrap_or(path).to_path_buf()
    }
}

fn run_scan<F: ScanFs, C: Clock, K: FnMut(&Path) -> Result<RootKind, AppError>>(
    fs: &F,
    clock: &C,
    classify: &mut K,
    cancel: &ReadCancellation,
    root: PathBuf,
    max_depth: u8,
) -> ScanCandidate {
    let mut accumulator = Accumulator::new(max_depth);
    if cancel.is_cancelled() {
        accumulator.cancel();
        return accumulator.finish();
    }
    if let Err(error) = clock.check() {
        accumulator.stop(reason_for(&error));
        return accumulator.finish();
    }
    let mut path_used = root.as_os_str().as_bytes().len() as u64;
    if path_used > MAX_PATH_BYTES {
        accumulator.stop(ScanReason::ByteLimit);
        return accumulator.finish();
    }
    accumulator.path_bytes = path_used;
    let mut stack = vec![(root.clone(), 0u8)];
    let mut visited = HashSet::new();
    while let Some((path, depth)) = stack.pop() {
        let current_bytes = path.as_os_str().as_bytes().len() as u64;
        path_used = path_used.saturating_sub(current_bytes);
        if cancel.is_cancelled() {
            accumulator.cancel();
            break;
        }
        if let Err(error) = clock.check() {
            accumulator.stop(reason_for(&error));
            break;
        }
        accumulator.directories += 1;
        if accumulator.directories > MAX_DIRECTORIES {
            accumulator.stop(ScanReason::DirectoryLimit);
            break;
        }
        match fs.identity(&path) {
            Ok(identity) => {
                if !visited.insert(identity) {
                    continue;
                }
            }
            Err(error) => {
                if depth == 0 {
                    accumulator.fail(root_reason(&error), "treeScanRootUnavailable", "项目根不可用。");
                    break;
                }
                accumulator.problem(reason_for(&error), "treeScanPermissionDenied", "扫描跳过不可读取的目录。");
                continue;
            }
        }
        let kind = match classify(&path) {
            Ok(kind) => kind,
            Err(error) => {
                if error.code == ErrorCode::Cancelled || cancel.is_cancelled() {
                    accumulator.cancel();
                    break;
                }
                let reason = if depth == 0 { root_reason(&error) } else { reason_for(&error) };
                if depth == 0 {
                    accumulator.fail(reason, "treeScanRootUnavailable", "项目根无法完成仓库识别。");
                    break;
                }
                let code = if reason == ScanReason::PermissionDenied {
                    "treeScanPermissionDenied"
                } else {
                    "treeScanInvalidMetadata"
                };
                accumulator.problem(reason, code, "扫描跳过无法安全识别的仓库标记。");
                continue;
            }
        };
        if cancel.is_cancelled() {
            accumulator.cancel();
            break;
        }
        match kind {
            RootKind::Folder => {}
            RootKind::Repository(repo) => {
                accumulator.add_repository(repo, relative_path(&root, &path, depth), depth == 0);
                if accumulator.hard_stop {
                    break;
                }
            }
            RootKind::Linked => {
                if !accumulator.retain_pruned(path_used, current_bytes, path, ScanReason::LinkedWorktree) {
                    break;
                }
                if depth == 0 {
                    accumulator.fail(ScanReason::LinkedWorktree, "treeScanInvalidMetadata", "项目根是 linked worktree。");
                    break;
                }
                continue;
            }
            RootKind::Bare => {
                if !accumulator.retain_pruned(path_used, current_bytes, path, ScanReason::InvalidMetadata) {
                    break;
                }
                accumulator.warn("treeScanBareRepository", "扫描跳过不支持的 bare 仓库。");
                if depth == 0 {
                    accumulator.fail(ScanReason::InvalidMetadata, "treeScanBareRepository", "项目根是 bare 仓库。");
                    break;
                }
                continue;
            }
            RootKind::Forbidden => {
                if !accumulator.retain_pruned(path_used, current_bytes, path, ScanReason::ForbiddenRoot) {
                    break;
                }
                if depth == 0 {
                    accumulator.fail(ScanReason::ForbiddenRoot, "treeScanInvalidMetadata", "项目根是禁止的 .git 目录。");
                    break;
                }
                continue;
            }
        }
        if depth >= accumulator.max_depth {
            continue;
        }
        let mut names: Vec<OsString> = Vec::new();
        let mut held_names = 0u64;
        let result = fs.entries(&path, &mut |name, kind| {
            if cancel.is_cancelled() {
                accumulator.cancel();
                return Err(stop_error());
            }
            if let Err(error) = clock.check() {
                accumulator.stop(reason_for(&error));
                return Err(stop_error());
            }
            accumulator.entries += 1;
            if accumulator.entries > MAX_ENTRIES {
                accumulator.stop(ScanReason::EntryLimit);
                return Err(stop_error());
            }
            if kind != EntryKind::Directory {
                return Ok(());
            }
            let bytes = name.as_bytes();
            if bytes == b".git" || skip_directory(bytes) {
                return Ok(());
            }
            let child_bytes = current_bytes.saturating_add(1).saturating_add(bytes.len() as u64);
            let next = path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names)
                .saturating_add(bytes.len() as u64)
                .saturating_add(child_bytes);
            if next > MAX_PATH_BYTES {
                accumulator.path_bytes = accumulator.path_bytes.max(path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names));
                accumulator.stop(ScanReason::ByteLimit);
                return Err(stop_error());
            }
            held_names += bytes.len() as u64;
            accumulator.path_bytes = accumulator.path_bytes.max(path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names));
            names.push(name);
            Ok(())
        });
        accumulator.path_bytes = accumulator.path_bytes.max(path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names));
        if accumulator.hard_stop {
            break;
        }
        if let Err(error) = result {
            let reason = reason_for(&error);
            if depth == 0 {
                accumulator.fail(root_reason(&error), "treeScanRootUnavailable", "项目根不可读取。");
                break;
            }
            let code = if reason == ScanReason::PermissionDenied {
                "treeScanPermissionDenied"
            } else {
                "treeScanInvalidMetadata"
            };
            accumulator.problem(reason, code, "扫描跳过不可读取的目录。");
            continue;
        }
        names.sort_unstable_by(|left, right| left.as_bytes().cmp(right.as_bytes()));
        for name in names.into_iter().rev() {
            held_names = held_names.saturating_sub(name.as_bytes().len() as u64);
            let child_bytes = current_bytes.saturating_add(1).saturating_add(name.as_bytes().len() as u64);
            let next = path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names)
                .saturating_add(child_bytes);
            if next > MAX_PATH_BYTES {
                accumulator.path_bytes = accumulator.path_bytes.max(path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names));
                accumulator.stop(ScanReason::ByteLimit);
                break;
            }
            path_used = path_used.saturating_add(child_bytes);
            accumulator.path_bytes = accumulator.path_bytes.max(path_held(path_used, accumulator.pruned_bytes, current_bytes, held_names));
            stack.push((path.join(&name), depth + 1));
        }
        if accumulator.hard_stop {
            break;
        }
    }
    accumulator.finish()
}

fn fail_before_scan(max_depth: u8, reason: ScanReason, code: &str, message: &str) -> ScanCandidate {
    let mut accumulator = Accumulator::new(max_depth);
    accumulator.fail(reason, code, message);
    accumulator.finish()
}

pub fn scan_project(
    runner: &Runner,
    git: &GitExec,
    root: &Path,
    max_depth: u8,
    budget: &Budget,
    cancel: &ReadCancellation,
) -> ScanCandidate {
    if max_depth > MAX_DEPTH {
        return fail_before_scan(MAX_DEPTH, ScanReason::InvalidMetadata, "treeScanInvalidMetadata", "扫描深度超过上限。");
    }
    if root.as_os_str().as_bytes().len() > 4096 {
        return fail_before_scan(max_depth, ScanReason::ByteLimit, "treeScanByteLimit", "项目根路径超过上限。");
    }
    if cancel.is_cancelled() {
        let mut accumulator = Accumulator::new(max_depth);
        accumulator.cancel();
        return accumulator.finish();
    }
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            let reason = if error.kind() == std::io::ErrorKind::PermissionDenied {
                ScanReason::PermissionDenied
            } else {
                ScanReason::RootUnavailable
            };
            return fail_before_scan(max_depth, reason, "treeScanRootUnavailable", "项目根元数据不可用。");
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return fail_before_scan(max_depth, ScanReason::RootUnavailable, "treeScanRootUnavailable", "项目根不是真实目录。");
    }
    let root = match fs::canonicalize(root) {
        Ok(canonical) if canonical == root => canonical,
        Ok(_) => {
            return fail_before_scan(max_depth, ScanReason::RootUnavailable, "treeScanRootUnavailable", "项目根 canonical 路径被重定向。");
        }
        Err(error) => {
            let reason = if error.kind() == std::io::ErrorKind::PermissionDenied {
                ScanReason::PermissionDenied
            } else {
                ScanReason::RootUnavailable
            };
            return fail_before_scan(max_depth, reason, "treeScanRootUnavailable", "项目根不可用。");
        }
    };
    if root.as_os_str().as_bytes().len() > 4096 {
        return fail_before_scan(max_depth, ScanReason::ByteLimit, "treeScanByteLimit", "项目根路径超过上限。");
    }
    if let Err(error) = ensure_git_executable_outside(git, &root, &root) {
        let reason = match error.code {
            ErrorCode::PermissionDenied => ScanReason::PermissionDenied,
            ErrorCode::Timeout => ScanReason::TimeLimit,
            ErrorCode::Cancelled => ScanReason::Cancelled,
            _ => ScanReason::InvalidMetadata,
        };
        return fail_before_scan(max_depth, reason, "treeScanInvalidMetadata", "Git 执行路径不满足项目域排除规则。");
    }
    let clock = BudgetClock(budget);
    let fs = RealFs;
    let mut classify = |path: &Path| {
        ensure_git_executable_outside(git, &root, path)?;
        classify_project_root(runner, git, path, budget, cancel)
    };
    run_scan(&fs, &clock, &mut classify, cancel, root.clone(), max_depth)
}

#[cfg(debug_assertions)]
pub mod test_support {
    use super::*;
    use std::os::unix::ffi::OsStringExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[derive(Clone)]
    pub struct SyntheticScan {
        pub dirs: usize,
        pub files: usize,
        pub repos: usize,
        pub linked: usize,
        pub name_bytes: usize,
        pub repo_identity_bytes: usize,
        pub raw_names: bool,
        pub expired_at_start: bool,
        pub expire_after: Option<usize>,
        pub max_depth: u8,
    }
    impl Default for SyntheticScan {
        fn default() -> Self {
            Self {
                dirs: 0,
                files: 0,
                repos: 0,
                linked: 0,
                name_bytes: 0,
                repo_identity_bytes: 0,
                raw_names: false,
                expired_at_start: false,
                expire_after: None,
                max_depth: 3,
            }
        }
    }

    fn synthetic_root() -> PathBuf {
        PathBuf::from("/synthetic-project-root")
    }

    fn padded_name(prefix: &str, index: usize, bytes: usize) -> OsString {
        let mut name = format!("{prefix}{index}").into_bytes();
        while name.len() < bytes {
            name.push(b'x');
        }
        OsString::from_vec(name)
    }

    fn repo_name(index: usize, raw: bool) -> OsString {
        if raw && index == 0 {
            OsString::from_vec(b"repo-\xff".to_vec())
        } else {
            OsString::from(format!("repo-{index}"))
        }
    }

    fn name_index(name: &std::ffi::OsStr, prefix: &[u8]) -> Option<usize> {
        let rest = name.as_bytes().strip_prefix(prefix)?;
        let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).copied().collect::<Vec<_>>();
        std::str::from_utf8(&digits).ok()?.parse().ok()
    }

    struct FakeFs {
        config: SyntheticScan,
        generated: AtomicU64,
    }

    impl ScanFs for FakeFs {
        fn entries(&self, path: &Path, visit: &mut dyn FnMut(OsString, EntryKind) -> Result<(), AppError>) -> Result<(), AppError> {
            if path == Path::new("/synthetic-project-root") {
                for index in 0..self.config.files {
                    self.generated.fetch_add(1, Ordering::SeqCst);
                    visit(OsString::from(format!("file-{index}")), EntryKind::File)?;
                }
                for index in 0..self.config.dirs {
                    self.generated.fetch_add(1, Ordering::SeqCst);
                    visit(padded_name("dir-", index, self.config.name_bytes), EntryKind::Directory)?;
                }
                for index in 0..self.config.repos {
                    self.generated.fetch_add(1, Ordering::SeqCst);
                    visit(repo_name(index, self.config.raw_names), EntryKind::Directory)?;
                }
                let groups = self.config.linked.min(100);
                for index in 0..groups {
                    self.generated.fetch_add(1, Ordering::SeqCst);
                    visit(padded_name("group-", index, self.config.name_bytes), EntryKind::Directory)?;
                }
                return Ok(());
            }
            if path.parent() == Some(Path::new("/synthetic-project-root")) {
                let Some(group) = path.file_name().and_then(|name| name_index(name, b"group-")) else {
                    return Ok(());
                };
                let groups = self.config.linked.min(100);
                if groups == 0 {
                    return Ok(());
                }
                let count = self.config.linked / groups + usize::from(group < self.config.linked % groups);
                for index in 0..count {
                    self.generated.fetch_add(1, Ordering::SeqCst);
                    visit(padded_name("link-", index, self.config.name_bytes), EntryKind::Directory)?;
                }
            }
            Ok(())
        }

        fn identity(&self, path: &Path) -> Result<(u64, u64), AppError> {
            let bytes = path.as_os_str().as_bytes();
            let mut hash = 1469598103934665603u64;
            for byte in bytes {
                hash ^= *byte as u64;
                hash = hash.wrapping_mul(1099511628211);
            }
            Ok((1, hash))
        }
    }

    struct FakeClock {
        checks: AtomicU64,
        expired_at_start: bool,
        expire_after: Option<usize>,
    }

    impl Clock for FakeClock {
        fn check(&self) -> Result<(), AppError> {
            let check = self.checks.fetch_add(1, Ordering::SeqCst) + 1;
            if self.expired_at_start || self.expire_after.is_some_and(|limit| check >= limit as u64) {
                Err(AppError::new("", ErrorCode::Timeout, "synthetic budget exhausted", true))
            } else {
                Ok(())
            }
        }
    }

    pub fn scan_synthetic(config: SyntheticScan) -> (ScanCandidate, u64) {
        let root = synthetic_root();
        let fs = FakeFs { config: config.clone(), generated: AtomicU64::new(0) };
        let clock = FakeClock {
            checks: AtomicU64::new(0),
            expired_at_start: config.expired_at_start,
            expire_after: config.expire_after,
        };
        let cancel = ReadCancellation::new();
        let identity_bytes = config.repo_identity_bytes;
        let mut classify = |path: &Path| {
            let Some(name) = path.file_name() else { return Ok(RootKind::Folder) };
            if name.as_bytes().starts_with(b"link-") {
                return Ok(RootKind::Linked);
            }
            if !name.as_bytes().starts_with(b"repo-") {
                return Ok(RootKind::Folder);
            }
            let git_dir = path.join(OsString::from_vec(vec![b'g'; identity_bytes]));
            let common_dir = path.join(OsString::from_vec(vec![b'c'; identity_bytes]));
            Ok(RootKind::Repository(crate::git::test_metadata(
                path.to_path_buf(),
                git_dir,
                common_dir,
                crate::types::ObjectFormat::Sha1,
            )))
        };
        let candidate = run_scan(&fs, &clock, &mut classify, &cancel, root, config.max_depth);
        (candidate, fs.generated.load(Ordering::SeqCst))
    }
}
