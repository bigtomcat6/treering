use std::{
    ffi::OsString,
    fs::{self, Metadata, OpenOptions},
    io::Read,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
    },
    path::{Path, PathBuf},
};

use crate::projects::{NOFOLLOW, NONBLOCK};
use crate::types::{AppError, ErrorCode};

use super::repository::{bare_git_dir, discover_repo_cancellable, selection_environment, DiscoveryEnv};
use super::{Budget, GitExec, ReadCancellation, Repo, Runner};

const MARKER_BYTES: usize = 4096;

/// Result of classifying one explicit project/scan directory by its markers.
#[derive(Debug, Clone)]
pub enum RootKind {
    Folder,
    Repository(Repo),
    Linked,
    Bare,
    Forbidden,
}

pub(crate) fn invalid_metadata(message: &str) -> AppError {
    AppError::new("", ErrorCode::ParseError, message, false)
}

fn cancelled() -> AppError {
    AppError::new("", ErrorCode::Cancelled, "读取已取消", true)
}

fn io_error(error: &std::io::Error, message: &str) -> AppError {
    let code = if error.kind() == std::io::ErrorKind::PermissionDenied {
        ErrorCode::PermissionDenied
    } else {
        ErrorCode::RepoUnavailable
    };
    AppError::new("", code, &format!("{message}: {error}"), true)
}

fn optional_metadata(path: &Path) -> Result<Option<Metadata>, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_error(&error, "仓库标记不可用")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Marker {
    None,
    GitDir,
    GitFile,
    Bare,
}

fn bare_marker(root: &Path) -> Result<Marker, AppError> {
    let head = optional_metadata(&root.join("HEAD"))?;
    let objects = optional_metadata(&root.join("objects"))?;
    let refs = optional_metadata(&root.join("refs"))?;
    if head.is_none() || (objects.is_none() && refs.is_none()) {
        return Ok(Marker::None);
    }
    if head.as_ref().is_some_and(|metadata| !metadata.is_file()) {
        return Err(invalid_metadata("HEAD 标记不是普通文件"));
    }
    for marker in [&objects, &refs] {
        if marker.as_ref().is_some_and(|metadata| !metadata.is_dir()) {
            return Err(invalid_metadata("bare 仓库目录标记不是目录"));
        }
    }
    Ok(Marker::Bare)
}

fn marker(root: &Path) -> Result<Marker, AppError> {
    let Some(git) = optional_metadata(&root.join(".git"))? else {
        return bare_marker(root);
    };
    if git.is_dir() {
        Ok(Marker::GitDir)
    } else if git.is_file() {
        Ok(Marker::GitFile)
    } else {
        Err(invalid_metadata(".git 标记不是普通文件或目录"))
    }
}

fn read_bounded(path: &Path) -> Result<Vec<u8>, AppError> {
    let before = optional_metadata(path)?.ok_or_else(|| invalid_metadata("仓库关系文件缺失"))?;
    if !before.is_file() {
        return Err(invalid_metadata("仓库关系文件不是普通文件"));
    }
    if before.len() > MARKER_BYTES as u64 {
        return Err(invalid_metadata("仓库关系文件超过 4096 字节"));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(path)
        .map_err(|error| io_error(&error, "仓库关系文件不可读"))?;
    let opened = file.metadata().map_err(|error| io_error(&error, "仓库关系文件不可用"))?;
    if !opened.is_file() || opened.dev() != before.dev() || opened.ino() != before.ino() {
        return Err(invalid_metadata("仓库关系文件身份变化"));
    }
    let mut bytes = Vec::new();
    (&file)
        .take((MARKER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(&error, "仓库关系文件读取失败"))?;
    if bytes.len() > MARKER_BYTES {
        return Err(invalid_metadata("仓库关系文件超过 4096 字节"));
    }
    let after = file.metadata().map_err(|error| io_error(&error, "仓库关系文件不可用"))?;
    let current = optional_metadata(path)?.ok_or_else(|| invalid_metadata("仓库关系文件缺失"))?;
    if after.dev() != before.dev() || after.ino() != before.ino()
        || current.dev() != before.dev() || current.ino() != before.ino() {
        return Err(invalid_metadata("仓库关系文件读取期间身份变化"));
    }
    Ok(bytes)
}

fn marker_target(base: &Path, bytes: &[u8], message: &str) -> Result<PathBuf, AppError> {
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    if bytes.is_empty() || bytes.contains(&0) {
        return Err(invalid_metadata(message));
    }
    Ok(base.join(PathBuf::from(OsString::from_vec(bytes.to_vec()))))
}

fn canonical_target(path: &Path, message: &str) -> Result<PathBuf, AppError> {
    fs::canonicalize(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::PermissionDenied => io_error(&error, message),
        _ => invalid_metadata(message),
    })
}

fn linked_evidence(repo: &Repo, root: &Path, git_file: bool) -> Result<(), AppError> {
    if !git_file {
        return Err(invalid_metadata(".git 不是文件却出现独立 worktree 关系"));
    }
    let worktrees = repo.common_dir.join("worktrees");
    if repo.git_dir.parent() != Some(worktrees.as_path()) {
        return Err(invalid_metadata("worktree git_dir 不在 common_dir/worktrees 下"));
    }
    let name = repo.git_dir.file_name().ok_or_else(|| invalid_metadata("worktree 管理项名称缺失"))?;
    if name.as_bytes().is_empty() || name.as_bytes() == b"." || name.as_bytes() == b".." {
        return Err(invalid_metadata("worktree 管理项名称非法"));
    }
    let worktrees_metadata = optional_metadata(&worktrees)?.ok_or_else(|| invalid_metadata("worktrees 目录缺失"))?;
    if !worktrees_metadata.is_dir() || worktrees_metadata.file_type().is_symlink() {
        return Err(invalid_metadata("worktrees 目录不可信"));
    }
    let git_dir_metadata = optional_metadata(&repo.git_dir)?.ok_or_else(|| invalid_metadata("worktree git_dir 缺失"))?;
    if !git_dir_metadata.is_dir() || git_dir_metadata.file_type().is_symlink() {
        return Err(invalid_metadata("worktree git_dir 不可信"));
    }
    let common = read_bounded(&repo.git_dir.join("commondir"))?;
    let common_target = canonical_target(&marker_target(&repo.git_dir, &common, "commondir 内容非法")?, "commondir 目标不可用")?;
    if common_target != repo.common_dir {
        return Err(invalid_metadata("commondir 未指向 common_dir"));
    }
    let git_dir = read_bounded(&repo.git_dir.join("gitdir"))?;
    let reverse_target = canonical_target(&marker_target(&repo.git_dir, &git_dir, "gitdir 内容非法")?, "gitdir 目标不可用")?;
    let expected = canonical_target(&root.join(".git"), "候选 .git 不可用")?;
    if reverse_target != expected {
        return Err(invalid_metadata("gitdir 未反向指向候选 .git"));
    }
    Ok(())
}

fn finish(repo: Repo, root: &Path, git_file: bool) -> Result<RootKind, AppError> {
    if repo.root != root {
        return Err(invalid_metadata("Git 发现的仓库根与候选不一致"));
    }
    if repo.git_dir != repo.common_dir {
        linked_evidence(&repo, root, git_file)?;
        Ok(RootKind::Linked)
    } else {
        Ok(RootKind::Repository(repo))
    }
}

pub(crate) fn executable_domains(path: &Path) -> Result<Vec<PathBuf>, AppError> {
    let (root, environment) = selection_environment(&DiscoveryEnv { path: None, excluded: vec![] }, path)?;
    let mut domains = environment.excluded;
    // A nested marker must not hide older ancestor exclusion hints, including symlinks.
    for ancestor in root.ancestors().skip(1) {
        if optional_metadata(&ancestor.join(".git"))?.is_some()
            || (optional_metadata(&ancestor.join("HEAD"))?.is_some()
                && (optional_metadata(&ancestor.join("objects"))?.is_some()
                    || optional_metadata(&ancestor.join("refs"))?.is_some()))
        {
            domains.push(ancestor.to_path_buf());
        }
    }
    Ok(domains)
}

pub(crate) fn ensure_git_executable_outside(git: &GitExec, project: &Path, candidate: &Path) -> Result<(), AppError> {
    let executable = fs::canonicalize(&git.path)
        .map_err(|error| AppError::new("", ErrorCode::GitUnavailable, &format!("Git 可执行文件不可用: {error}"), true))?;
    let mut domains = executable_domains(project)?;
    if candidate != project {
        domains.extend(executable_domains(candidate)?);
    }
    if let Some(source) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        if let Ok(source) = fs::canonicalize(source) {
            domains.push(source);
        }
    }
    if domains.iter().any(|domain| executable.starts_with(domain)) {
        return Err(AppError::new(
            "",
            ErrorCode::GitUnavailable,
            "Git 可执行文件位于当前项目或候选域内",
            true,
        ));
    }
    Ok(())
}

pub fn classify_project_root(
    runner: &Runner,
    git: &GitExec,
    path: &Path,
    budget: &Budget,
    cancel: &ReadCancellation,
) -> Result<RootKind, AppError> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    if path.file_name().is_some_and(|name| name.as_bytes() == b".git") {
        return Ok(RootKind::Forbidden);
    }
    let metadata = fs::symlink_metadata(path).map_err(|error| io_error(&error, "项目根不可用"))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(AppError::new("", ErrorCode::RepoUnavailable, "项目根不是真实目录", true));
    }
    let root = match fs::canonicalize(path) {
        Ok(root) => root,
        Err(error) => return Err(io_error(&error, "项目根不可用")),
    };
    if root != path {
        return Err(AppError::new("", ErrorCode::RepoUnavailable, "项目根 canonical 路径被重定向", true));
    }
    if root.file_name().is_some_and(|name| name.as_bytes() == b".git") {
        return Ok(RootKind::Forbidden);
    }
    ensure_git_executable_outside(git, &root, &root)?;
    let marker = marker(&root)?;
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    match marker {
        Marker::None => Ok(RootKind::Folder),
        Marker::Bare => match discover_repo_cancellable(runner, git, &root, budget, cancel) {
            Ok(repo) => finish(repo, &root, false),
            Err(error) if error.code == ErrorCode::UnsupportedRepo => match bare_git_dir(runner, git, &root, budget, cancel)? {
                Some(git_dir) if git_dir == root => Ok(RootKind::Bare),
                _ => Err(invalid_metadata("bare 标记与候选身份不一致")),
            },
            Err(error) if error.code == ErrorCode::NotRepository => {
                Err(invalid_metadata("bare 标记未被 Git 识别"))
            }
            Err(error) => Err(error),
        },
        Marker::GitDir | Marker::GitFile => {
            let git_file = marker == Marker::GitFile;
            if git_file {
                let bytes = read_bounded(&root.join(".git"))?;
                let target = bytes.strip_suffix(b"\n").unwrap_or(&bytes);
                if target.strip_prefix(b"gitdir: ").is_none_or(|target| target.is_empty() || target.contains(&0)) {
                    return Err(invalid_metadata(".git 文件内容非法"));
                }
            }
            match discover_repo_cancellable(runner, git, &root, budget, cancel) {
                Ok(repo) => finish(repo, &root, git_file),
                Err(error) if matches!(error.code, ErrorCode::NotRepository | ErrorCode::GitFailed | ErrorCode::ParseError) => {
                    Err(invalid_metadata("Git 未确认候选仓库标记"))
                }
                Err(error) => Err(error),
            }
        }
    }
}
