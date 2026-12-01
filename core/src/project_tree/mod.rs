// Disk objects are map-only; the raw MapAccess is passed to the private wire
// derive so serde can still see and reject duplicate keys before any JSON Value
// roundtrip would collapse them.
macro_rules! map_only {
    ($name:ident, $wire:ident { $($field:ident),* $(,)? }) => {
        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct MapOnly;
                impl<'de> ::serde::de::Visitor<'de> for MapOnly {
                    type Value = $name;
                    fn expecting(&self, formatter: &mut ::std::fmt::Formatter) -> ::std::fmt::Result {
                        formatter.write_str("a JSON object")
                    }
                    fn visit_map<M: ::serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                        let wire = $wire::deserialize(::serde::de::value::MapAccessDeserializer::new(map))?;
                        Ok($name { $($field: wire.$field),* })
                    }
                }
                deserializer.deserialize_map(MapOnly)
            }
        }
    };
}
pub(crate) use map_only;

pub mod migration;
pub mod scan;
pub mod store;

pub use migration::{
    prepare_migration, read_legacy_v1, LegacySource, MigrationCandidate, MigrationDisposition,
    MigrationRecord,
};
pub use scan::{scan_project, ScanCandidate, ScanPruned, ScannedRepository};
pub use store::{ProjectState, ProjectTreeStore};
#[cfg(debug_assertions)]
pub use store::test_support;

use crate::git::{display_bytes, Repo};
use crate::projects::allocate;
use crate::review::repo_key;
use crate::types::project_tree::{
    ProjectInfo, ProjectStatus, ProjectTree, RepositoryNode, ScanInfo, ScanState,
};
use crate::types::{AppError, ErrorCode, PathEncoding, RepoKey, Warning, MAX_SAFE_INTEGER};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

/// In-memory tree cache limits. The on-disk preference file has its own
/// independent 4 MiB/20000-reference limits in `store`.
pub(crate) const GLOBAL_REPOSITORY_LIMIT: usize = 10_000;
pub(crate) const CACHE_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const CANDIDATE_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const TREE_BYTES: u64 = 16 * 1024 * 1024;
pub(crate) const LIST_BYTES: u64 = 8 * 1024 * 1024;
pub(crate) const SNAPSHOT_BYTES: u64 = 32 * 1024 * 1024;
pub(crate) const DEFAULT_DEPTH: u8 = 3;
static REPOSITORY_IDS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn next_serial(current: u64) -> Result<u64, AppError> {
    current
        .checked_add(1)
        .filter(|value| *value <= MAX_SAFE_INTEGER as u64)
        .ok_or_else(crate::session::capacity)
}

pub(crate) fn allocate_repository_id() -> Result<String, AppError> {
    Ok(format!("repository_{}", allocate(&REPOSITORY_IDS)?))
}

#[cfg(debug_assertions)]
pub(crate) fn set_repository_counter(value: u64) {
    REPOSITORY_IDS.store(value, Ordering::SeqCst);
}

#[derive(Debug, Clone)]
pub(crate) struct CachedRepository {
    pub(crate) repository_id: String,
    pub(crate) repo: Repo,
    pub(crate) relative_path: PathBuf,
    pub(crate) project_root: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedProject {
    pub(crate) project_id: String,
    pub(crate) root: PathBuf,
    pub(crate) status: ProjectStatus,
    pub(crate) scan: ScanInfo,
    pub(crate) repositories: Vec<CachedRepository>,
    pub(crate) tree_revision: u64,
    pub(crate) warnings: Vec<Warning>,
}

impl CachedProject {
    pub(crate) fn new(project: &ProjectState, status: ProjectStatus, revision: u64) -> Self {
        Self {
            project_id: project.project_id.clone(),
            root: project.root.clone(),
            status,
            scan: ScanInfo {
                generation: 0,
                state: ScanState::Unscanned,
                max_depth: None,
                cached_count: 0,
                reason: None,
            },
            repositories: Vec::new(),
            tree_revision: revision,
            warnings: Vec::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TreeCache {
    pub(crate) revision: u64,
    pub(crate) projects: Vec<CachedProject>,
}

impl TreeCache {
    pub(crate) fn new(projects: Vec<CachedProject>, revision: u64) -> Self {
        Self { revision, projects }
    }

    pub(crate) fn entry(&self, project_id: &str) -> Option<&CachedProject> {
        self.projects.iter().find(|project| project.project_id == project_id)
    }

    pub(crate) fn repository_total(&self) -> usize {
        self.projects.iter().map(|project| project.repositories.len()).sum()
    }

    pub(crate) fn cache_bytes(&self) -> u64 {
        self.projects.iter()
            .flat_map(|project| project.repositories.iter())
            .map(cached_repository_bytes)
            .fold(0u64, u64::saturating_add)
    }

    pub(crate) fn next_revision(&mut self) -> Result<u64, AppError> {
        let revision = next_serial(self.revision)?;
        self.revision = revision;
        Ok(revision)
    }
}

fn text(value: &str, max: usize) -> bool { value.len() <= max }

pub(crate) fn project_root_text(root: &Path) -> (String, String, PathEncoding) {
    let (display_path, path_encoding) = display_bytes(root.as_os_str().as_encoded_bytes());
    let name = root.file_name().unwrap_or(root.as_os_str());
    let (display_name, name_encoding) = display_bytes(name.as_encoded_bytes());
    (display_name, display_path, if path_encoding == PathEncoding::EscapedBytes { path_encoding } else { name_encoding })
}

pub(crate) fn project_info(project: &CachedProject, state: &ProjectState) -> Result<ProjectInfo, AppError> {
    let (display_name, display_path, path_encoding) = project_root_text(&project.root);
    if !text(&display_name, crate::types::project_tree::DISPLAY_NAME_BYTES)
        || !text(&display_path, crate::types::project_tree::DISPLAY_PATH_BYTES)
    {
        return Err(AppError::new("", ErrorCode::OutputLimit, "项目显示路径超过上限。", true));
    }
    Ok(ProjectInfo {
        project_id: project.project_id.clone(),
        display_name,
        display_path,
        path_encoding,
        alias: state.alias.clone(),
        expanded: state.expanded,
        status: project.status,
        tree_revision: project.tree_revision,
        scan: project.scan.clone(),
    })
}

pub(crate) fn repo_key_of(repo: &Repo) -> Result<RepoKey, AppError> {
    RepoKey::new(&repo_key(&repo.root)).map_err(|_| AppError::new("", ErrorCode::ParseError, "仓库键无效。", false))
}

pub(crate) fn repository_node(repo: &CachedRepository, hidden: bool) -> Result<RepositoryNode, AppError> {
    let (display_name, name_encoding) = {
        let name = repo.repo.root.file_name().unwrap_or(repo.repo.root.as_os_str());
        display_bytes(name.as_encoded_bytes())
    };
    let (display_path, path_encoding) = display_bytes(repo.repo.root.as_os_str().as_encoded_bytes());
    let (relative_path, relative_encoding) = display_bytes(repo.relative_path.as_os_str().as_encoded_bytes());
    let encoding = if [name_encoding, path_encoding, relative_encoding].contains(&PathEncoding::EscapedBytes) {
        PathEncoding::EscapedBytes
    } else {
        PathEncoding::Utf8
    };
    if !text(&display_name, crate::types::project_tree::DISPLAY_NAME_BYTES)
        || !text(&display_path, crate::types::project_tree::DISPLAY_PATH_BYTES)
        || !text(&relative_path, crate::types::project_tree::DISPLAY_PATH_BYTES)
    {
        return Err(AppError::new("", ErrorCode::OutputLimit, "仓库显示路径超过上限。", true));
    }
    Ok(RepositoryNode {
        repository_id: repo.repository_id.clone(),
        repo_key: repo_key_of(&repo.repo)?,
        display_name,
        display_path,
        relative_path,
        path_encoding: encoding,
        is_project_root: repo.project_root,
        hidden,
    })
}

pub(crate) fn project_tree(project: &CachedProject, hidden: &[RepoKey]) -> Result<ProjectTree, AppError> {
    let repositories = project.repositories.iter()
        .map(|repository| repository_node(repository, hidden.iter().any(|key| {
            key.as_str() == repo_key(&repository.repo.root)
        })))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ProjectTree {
        project_id: project.project_id.clone(),
        revision: project.tree_revision,
        generation: project.scan.generation,
        repositories,
        warnings: project.warnings.clone(),
    })
}

pub(crate) fn cached_repository_bytes(repository: &CachedRepository) -> u64 {
    let key = repo_key(&repository.repo.root);
    canonical_bytes([
        repository.repository_id.as_bytes(),
        repository.repo.root.as_os_str().as_encoded_bytes(),
        repository.repo.git_dir.as_os_str().as_encoded_bytes(),
        repository.repo.common_dir.as_os_str().as_encoded_bytes(),
        repository.relative_path.as_os_str().as_encoded_bytes(),
        key.as_bytes(),
    ]).saturating_add(1)
}

pub(crate) fn candidate_repository_bytes(repo: &Repo, relative_path: &Path) -> u64 {
    canonical_bytes([
        repo.root.as_os_str().as_encoded_bytes(),
        repo.git_dir.as_os_str().as_encoded_bytes(),
        repo.common_dir.as_os_str().as_encoded_bytes(),
        relative_path.as_os_str().as_encoded_bytes(),
    ]).saturating_add(64)
}

/// Deterministic length-prefixed raw-byte accounting, used only for cache
/// limits; this is not a wire encoding.
fn canonical_bytes<const N: usize>(parts: [&[u8]; N]) -> u64 {
    parts.into_iter().fold(0u64, |total, bytes| {
        total.saturating_add(8).saturating_add(bytes.len() as u64)
    })
}
