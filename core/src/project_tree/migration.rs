use super::map_only;
use crate::projects::{
    ancestors, decode_legacy_v1, file_valid, hex, identity, parent_valid, source_identity, unhex,
    valid_root, Identity, DIRECTORY, NOFOLLOW, NONBLOCK,
};
use crate::types::project_tree::{MigrationOutcome, MigrationReason, MigrationSource};
use crate::types::{AppError, ErrorCode};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::Read,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    sync::Arc,
};

pub(crate) const LEGACY_BYTES: usize = 1024 * 1024;
const ROOT_BYTES: usize = 4096;
const MIGRATIONS: usize = 200;

fn storage() -> AppError { AppError::new("", ErrorCode::StorageFailed, "旧项目列表不可用。", true) }
fn limit() -> AppError { AppError::new("", ErrorCode::OutputLimit, "旧项目列表超过存储上限。", true) }
fn invalid() -> AppError { AppError::new("", ErrorCode::InvalidRequest, "迁移分类无效。", false) }

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where D: Deserializer<'de>, T: Deserialize<'de> {
    Option::<T>::deserialize(deserializer)
}

/// Pure, read-only v1 source. The file, read-before/after and parent evidence is
/// retained so the commit can reject a source that changed before publication.
#[derive(Debug, Clone)]
pub struct LegacySource {
    roots: Vec<PathBuf>,
    evidence: SourceEvidence,
}

impl LegacySource {
    pub fn roots(&self) -> &[PathBuf] { &self.roots }
    pub fn path(&self) -> &Path { &self.evidence.path }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationRecord {
    pub root: PathBuf,
    pub outcome: MigrationOutcome,
    pub reason: Option<MigrationReason>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MigrationDisposition {
    Imported,
    Linked,
    Unavailable(MigrationReason),
}

#[derive(Debug, Clone)]
pub(crate) struct SourceEvidence {
    pub(crate) path: PathBuf,
    pub(crate) read_before: Identity,
    pub(crate) read_after: Identity,
    pub(crate) parent: PathBuf,
    pub(crate) parent_identity: Identity,
    pub(crate) directory: Arc<File>,
}

pub(crate) fn verify_source_evidence(evidence: &SourceEvidence) -> Result<(), AppError> {
    if evidence.read_before != evidence.read_after { return Err(storage()); }
    if source_identity(&evidence.path).map_err(|_| storage())? != Some(evidence.read_before) {
        return Err(storage());
    }
    let parent = fs::symlink_metadata(&evidence.parent).map_err(|_| storage())?;
    if !parent.is_dir() || identity(&parent) != evidence.parent_identity { return Err(storage()); }
    parent_valid(&evidence.directory, &evidence.parent).map_err(|_| storage())?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct MigrationCandidate {
    pub(crate) source: MigrationSource,
    pub(crate) records: Vec<MigrationRecord>,
    pub(crate) project_roots: Vec<PathBuf>,
    pub(crate) retained_roots: Vec<PathBuf>,
    pub(crate) evidence: Option<SourceEvidence>,
}

impl MigrationCandidate {
    pub fn source(&self) -> MigrationSource { self.source }
    pub fn records(&self) -> &[MigrationRecord] { &self.records }
    pub fn project_roots(&self) -> &[PathBuf] { &self.project_roots }
    pub fn retained_roots(&self) -> &[PathBuf] { &self.retained_roots }
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredMigrationEntry {
    pub(crate) root: String,
    pub(crate) outcome: MigrationOutcome,
    #[serde(deserialize_with = "required_nullable")]
    pub(crate) reason: Option<MigrationReason>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredMigrationEntryWire {
    root: String,
    outcome: MigrationOutcome,
    #[serde(deserialize_with = "required_nullable")]
    reason: Option<MigrationReason>,
}

map_only!(StoredMigrationEntry, StoredMigrationEntryWire { root, outcome, reason });

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StoredMigration {
    pub(crate) source: MigrationSource,
    pub(crate) entries: Vec<StoredMigrationEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredMigrationWire {
    source: MigrationSource,
    entries: Vec<StoredMigrationEntry>,
}

map_only!(StoredMigration, StoredMigrationWire { source, entries });

impl StoredMigration {
    pub(crate) fn from_records(source: MigrationSource, records: &[MigrationRecord]) -> Result<Self, AppError> {
        if records.len() > MIGRATIONS { return Err(limit()); }
        let mut seen = HashSet::new();
        let entries = records.iter().map(|record| {
            let bytes = record.root.as_os_str().as_bytes();
            if bytes.len() > ROOT_BYTES || !valid_root(bytes) || !seen.insert(bytes.to_vec()) {
                return Err(invalid());
            }
            let valid = match record.outcome {
                MigrationOutcome::Imported => record.reason.is_none(),
                MigrationOutcome::SkippedLinked => record.reason == Some(MigrationReason::LinkedWorktree),
                MigrationOutcome::RetainedUnavailable => matches!(record.reason,
                    Some(MigrationReason::Missing | MigrationReason::PermissionDenied | MigrationReason::Unverified)),
            };
            if !valid { return Err(invalid()); }
            Ok(StoredMigrationEntry { root: hex(bytes), outcome: record.outcome, reason: record.reason })
        }).collect::<Result<Vec<_>, AppError>>()?;
        if source == MigrationSource::None && !entries.is_empty() { return Err(invalid()); }
        Ok(Self { source, entries })
    }

    pub(crate) fn records(&self) -> Result<Vec<MigrationRecord>, AppError> {
        self.validate()?;
        self.entries.iter().map(|entry| {
            let bytes = unhex(&entry.root).ok_or_else(storage)?;
            Ok(MigrationRecord {
                root: PathBuf::from(std::ffi::OsString::from_vec(bytes)),
                outcome: entry.outcome,
                reason: entry.reason,
            })
        }).collect()
    }

    pub(crate) fn validate(&self) -> Result<(), AppError> {
        if self.entries.len() > MIGRATIONS { return Err(limit()); }
        if self.source == MigrationSource::None && !self.entries.is_empty() { return Err(storage()); }
        let mut seen = HashSet::new();
        for entry in &self.entries {
            let bytes = unhex(&entry.root).ok_or_else(storage)?;
            if bytes.len() > ROOT_BYTES || !valid_root(&bytes) || !seen.insert(bytes) { return Err(storage()); }
            let valid = match entry.outcome {
                MigrationOutcome::Imported => entry.reason.is_none(),
                MigrationOutcome::SkippedLinked => entry.reason == Some(MigrationReason::LinkedWorktree),
                MigrationOutcome::RetainedUnavailable => matches!(entry.reason,
                    Some(MigrationReason::Missing | MigrationReason::PermissionDenied | MigrationReason::Unverified)),
            };
            if !valid { return Err(storage()); }
        }
        Ok(())
    }
}

fn source_parent(path: &Path) -> Result<(PathBuf, Identity, File), AppError> {
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).ok_or_else(storage)?;
    ancestors(parent.parent().ok_or_else(storage)?).map_err(|_| storage())?;
    let metadata = fs::symlink_metadata(parent).map_err(|_| storage())?;
    if !metadata.is_dir() { return Err(storage()); }
    let expected = identity(&metadata);
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | DIRECTORY | NONBLOCK)
        .open(parent)
        .map_err(|_| storage())?;
    let opened = directory.metadata().map_err(|_| storage())?;
    if !opened.is_dir() || identity(&opened) != expected { return Err(storage()); }
    parent_valid(&directory, parent).map_err(|_| storage())?;
    Ok((parent.to_path_buf(), expected, directory))
}

pub fn read_legacy_v1(path: &Path) -> Result<Option<LegacySource>, AppError> {
    let read_before = match source_identity(path) {
        Ok(Some(identity)) => identity,
        Ok(None) => return Ok(None),
        Err(_) => return Err(storage()),
    };
    let (parent, parent_identity, directory) = source_parent(path)?;
    let file = OpenOptions::new().read(true).custom_flags(NOFOLLOW | NONBLOCK).open(path)
        .map_err(|_| storage())?;
    file_valid(&file, path, read_before).map_err(|_| storage())?;
    parent_valid(&directory, &parent).map_err(|_| storage())?;
    let mut bytes = Vec::new();
    (&file).take((LEGACY_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|_| storage())?;
    file_valid(&file, path, read_before).map_err(|_| storage())?;
    parent_valid(&directory, &parent).map_err(|_| storage())?;
    let read_after = identity(&file.metadata().map_err(|_| storage())?);
    if read_after != read_before { return Err(storage()); }
    if bytes.len() > LEGACY_BYTES { return Err(limit()); }
    let roots = decode_legacy_v1(&bytes).ok_or_else(storage)?;
    Ok(Some(LegacySource {
        roots,
        evidence: SourceEvidence {
            path: path.to_path_buf(),
            read_before,
            read_after,
            parent,
            parent_identity,
            directory: Arc::new(directory),
        },
    }))
}

pub fn prepare_migration(
    source: Option<LegacySource>,
    mut classify: impl FnMut(&Path) -> MigrationDisposition,
) -> Result<MigrationCandidate, AppError> {
    let Some(source) = source else {
        return Ok(MigrationCandidate {
            source: MigrationSource::None,
            records: Vec::new(),
            project_roots: Vec::new(),
            retained_roots: Vec::new(),
            evidence: None,
        });
    };
    let LegacySource { roots, evidence } = source;
    if roots.len() > MIGRATIONS { return Err(limit()); }
    let mut seen = HashSet::new();
    let mut records = Vec::new();
    let mut project_roots = Vec::new();
    let mut retained_roots = Vec::new();
    for root in &roots {
        let bytes = root.as_os_str().as_bytes();
        if bytes.len() > ROOT_BYTES || !valid_root(bytes) || !seen.insert(bytes.to_vec()) {
            return Err(invalid());
        }
        match classify(root) {
            MigrationDisposition::Imported => {
                records.push(MigrationRecord { root: root.clone(), outcome: MigrationOutcome::Imported, reason: None });
                project_roots.push(root.clone());
            }
            MigrationDisposition::Linked => {
                records.push(MigrationRecord {
                    root: root.clone(),
                    outcome: MigrationOutcome::SkippedLinked,
                    reason: Some(MigrationReason::LinkedWorktree),
                });
            }
            MigrationDisposition::Unavailable(reason) => {
                if reason == MigrationReason::LinkedWorktree { return Err(invalid()); }
                records.push(MigrationRecord {
                    root: root.clone(),
                    outcome: MigrationOutcome::RetainedUnavailable,
                    reason: Some(reason),
                });
                project_roots.push(root.clone());
                retained_roots.push(root.clone());
            }
        }
    }
    Ok(MigrationCandidate {
        source: MigrationSource::ProjectsV1,
        records,
        project_roots,
        retained_roots,
        evidence: Some(evidence),
    })
}
