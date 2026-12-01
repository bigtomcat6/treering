// Independent project-tree wire. Until Task 5 switches the product export
// shapes, callers reach these types only through `types::project_tree`.
use super::{
    DIAGNOSTIC_BYTES, MAX_SAFE_INTEGER, PathEncoding, RepoInfo, RepoKey, Warning, project_id,
    request_id, required_nullable, safe_number, validate_id, warnings,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

const MIB: usize = 1024 * 1024;
pub const REQUEST_BYTES: usize = 256 * 1024;
pub(crate) const LIST_BYTES: usize = 8 * MIB;
pub(crate) const TREE_BYTES: usize = 16 * MIB;
pub(crate) const SNAPSHOT_BYTES: usize = 32 * MIB;
pub(crate) const PROJECTS: usize = 200;
pub(crate) const REPOSITORIES: usize = 1000;
pub(crate) const MIGRATIONS: usize = 200;
pub(crate) const DROP_EXPANSIONS: usize = 20;
pub(crate) const WARNINGS: usize = 32;
pub(crate) const DISPLAY_NAME_BYTES: usize = 4096;
pub(crate) const DISPLAY_PATH_BYTES: usize = 16384;
pub(crate) const ALIAS_BYTES: usize = 255;

strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ScanState "ScanState" {
    Unscanned, Scanning, Complete, Partial, Failed, Cancelled,
}
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ScanReason "ScanReason" {
    TimeLimit, DirectoryLimit, EntryLimit, RepositoryLimit, CacheLimit, ByteLimit,
    PermissionDenied, InvalidMetadata, RootUnavailable, LinkedWorktree, ForbiddenRoot,
    StorageFailed, Cancelled,
}
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum ProjectStatus "ProjectStatus" { Available, Missing, Blocked }
}
strict_scalar! {
enum MigrationSource "MigrationSource" {
    #[serde(rename = "none")] None,
    #[serde(rename = "projects-v1")] ProjectsV1,
}
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum MigrationOutcome "MigrationOutcome" { Imported, SkippedLinked, RetainedUnavailable }
}
strict_scalar! {
#[serde(rename_all = "camelCase")]
enum MigrationReason "MigrationReason" {
    LinkedWorktree, Missing, PermissionDenied, Unverified,
}
}

fn text_len(value: &str, max: usize) -> bool { value.len() <= max }

fn alias_text(value: &str) -> bool {
    (1..=ALIAS_BYTES).contains(&value.len()) && !value.chars().any(char::is_control)
}

fn warnings_valid(values: &[Warning]) -> bool {
    values.len() <= WARNINGS
        && values.iter().all(|warning| warning.message.len() <= DIAGNOSTIC_BYTES)
}

fn unique_ids(values: &[String]) -> bool {
    values.iter().enumerate().all(|(index, value)| {
        validate_id(value, 128).is_ok() && !values[..index].iter().any(|other| other == value)
    })
}

fn unique_keys(values: &[&str]) -> bool {
    values.iter().enumerate().all(|(index, value)| !values[..index].contains(value))
}

mod alias_or_null {
    use super::*;
    pub fn serialize<S: Serializer>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error> {
        if value.as_ref().is_some_and(|alias| !alias_text(alias)) {
            return Err(serde::ser::Error::custom("invalid alias"));
        }
        value.serialize(serializer)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
        let value = Option::<String>::deserialize(deserializer)?;
        if value.as_ref().is_some_and(|alias| !alias_text(alias)) {
            return Err(serde::de::Error::custom("invalid alias"));
        }
        Ok(value)
    }
}

macro_rules! validated_tree_object {
    ($name:ident,$wire:ident,$remote:literal,{$($(#[$attr:meta])* pub $field:ident:$ty:ty),* $(,)?}) => {
        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct $name { $(pub $field:$ty),* }
        #[derive(Serialize, Deserialize)]
        #[serde(remote=$remote, rename_all = "camelCase", deny_unknown_fields)]
        struct $wire { $($(#[$attr])* pub $field:$ty),* }
        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                self.validate().map_err(serde::ser::Error::custom)?;
                $wire::serialize(self, serializer)
            }
        }
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct MapOnly;
                impl<'de> serde::de::Visitor<'de> for MapOnly {
                    type Value = $name;
                    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                        f.write_str("an object")
                    }
                    fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                        let value = $wire::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                        value.validate().map_err(serde::de::Error::custom)?;
                        Ok(value)
                    }
                }
                deserializer.deserialize_map(MapOnly)
            }
        }
    };
}

macro_rules! sized_tree_object {
    ($name:ident,$wire:ident,$remote:literal,{$($(#[$attr:meta])* pub $field:ident:$ty:ty),* $(,)?}) => {
        validated_tree_object!($name, $wire, $remote, { $($(#[$attr])* pub $field:$ty),* });
        impl $name {
            fn wire_bytes(&self) -> usize {
                struct WireOnly<'a>(&'a $name);
                impl Serialize for WireOnly<'_> {
                    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                        $wire::serialize(self.0, serializer)
                    }
                }
                serde_json::to_vec(&WireOnly(self)).map(|bytes| bytes.len()).unwrap_or(usize::MAX)
            }
        }
    };
}

validated_tree_object!(ScanInfo, ScanInfoWire, "ScanInfo", {
    #[serde(with = "safe_number")] pub generation: u64,
    pub state: ScanState,
    #[serde(deserialize_with = "required_nullable")] pub max_depth: Option<u8>,
    #[serde(with = "safe_number")] pub cached_count: u64,
    #[serde(deserialize_with = "required_nullable")] pub reason: Option<ScanReason>,
});
impl ScanInfo {
    fn validate(&self) -> Result<(), &'static str> {
        if self.cached_count > REPOSITORIES as u64 { return Err("too many cached repositories"); }
        let depth_ok = self.max_depth.is_none_or(|depth| depth <= 16);
        match self.state {
            ScanState::Unscanned => {
                if self.max_depth.is_some() || self.reason.is_some() { return Err("invalid unscanned state"); }
            }
            ScanState::Scanning | ScanState::Complete => {
                if !depth_ok || self.max_depth.is_none() || self.reason.is_some() { return Err("invalid scan state"); }
            }
            ScanState::Partial | ScanState::Failed => {
                if !depth_ok || self.max_depth.is_none() || self.reason.is_none()
                    || self.reason == Some(ScanReason::Cancelled) { return Err("invalid partial state"); }
            }
            ScanState::Cancelled => {
                if !depth_ok || self.max_depth.is_none() || self.reason != Some(ScanReason::Cancelled) {
                    return Err("invalid cancelled state");
                }
            }
        }
        Ok(())
    }
}

validated_tree_object!(ProjectInfo, ProjectInfoWire, "ProjectInfo", {
    #[serde(with = "project_id")] pub project_id: String,
    pub display_name: String,
    pub display_path: String,
    pub path_encoding: PathEncoding,
    #[serde(deserialize_with = "required_nullable")] pub alias: Option<String>,
    pub expanded: bool,
    pub status: ProjectStatus,
    #[serde(with = "safe_number")] pub tree_revision: u64,
    pub scan: ScanInfo,
});
impl ProjectInfo {
    fn validate(&self) -> Result<(), &'static str> {
        validate_id(&self.project_id, 128).map_err(|_| "invalid project ID")?;
        if !text_len(&self.display_name, DISPLAY_NAME_BYTES)
            || !text_len(&self.display_path, DISPLAY_PATH_BYTES) {
            return Err("invalid project display text");
        }
        if self.alias.as_ref().is_some_and(|alias| !alias_text(alias)) {
            return Err("invalid alias");
        }
        self.scan.validate()
    }
}

validated_tree_object!(RepositoryNode, RepositoryNodeWire, "RepositoryNode", {
    #[serde(with = "project_id")] pub repository_id: String,
    pub repo_key: RepoKey,
    pub display_name: String,
    pub display_path: String,
    pub relative_path: String,
    pub path_encoding: PathEncoding,
    pub is_project_root: bool,
    pub hidden: bool,
});
impl RepositoryNode {
    fn validate(&self) -> Result<(), &'static str> {
        validate_id(&self.repository_id, 128).map_err(|_| "invalid repository ID")?;
        if !text_len(&self.display_name, DISPLAY_NAME_BYTES)
            || !text_len(&self.display_path, DISPLAY_PATH_BYTES)
            || !text_len(&self.relative_path, DISPLAY_PATH_BYTES) {
            return Err("invalid repository display text");
        }
        if self.is_project_root != (self.relative_path == ".") {
            return Err("invalid project-root leaf");
        }
        Ok(())
    }
}

validated_tree_object!(TreeDropSummary, TreeDropSummaryWire, "TreeDropSummary", {
    #[serde(with = "safe_number")] pub drop_id: u64,
    #[serde(with = "safe_number")] pub revision: u64,
    #[serde(with = "safe_number")] pub added: u64,
    #[serde(with = "safe_number")] pub existing: u64,
    #[serde(with = "safe_number")] pub rejected: u64,
    pub expanded_project_ids: Vec<String>,
});
impl TreeDropSummary {
    fn validate(&self) -> Result<(), &'static str> {
        let successes = self.added.checked_add(self.existing).ok_or("invalid drop counts")?;
        if successes > DROP_EXPANSIONS as u64 { return Err("invalid drop counts"); }
        let total = successes.checked_add(self.rejected).ok_or("invalid drop counts")?;
        if total > MAX_SAFE_INTEGER as u64 { return Err("invalid drop counts"); }
        if self.expanded_project_ids.len() > successes as usize
            || !unique_ids(&self.expanded_project_ids) {
            return Err("invalid expanded project IDs");
        }
        Ok(())
    }
}

validated_tree_object!(MigrationEntry, MigrationEntryWire, "MigrationEntry", {
    pub display_path: String,
    pub path_encoding: PathEncoding,
    pub outcome: MigrationOutcome,
    #[serde(deserialize_with = "required_nullable")] pub reason: Option<MigrationReason>,
});
impl MigrationEntry {
    fn validate(&self) -> Result<(), &'static str> {
        if !text_len(&self.display_path, DISPLAY_PATH_BYTES) {
            return Err("invalid migration display path");
        }
        let valid = match self.outcome {
            MigrationOutcome::Imported => self.reason.is_none(),
            MigrationOutcome::SkippedLinked => self.reason == Some(MigrationReason::LinkedWorktree),
            MigrationOutcome::RetainedUnavailable => matches!(
                self.reason,
                Some(MigrationReason::Missing | MigrationReason::PermissionDenied | MigrationReason::Unverified)
            ),
        };
        if !valid { return Err("invalid migration outcome/reason"); }
        Ok(())
    }
}

validated_tree_object!(MigrationReport, MigrationReportWire, "MigrationReport", {
    pub source: MigrationSource,
    pub entries: Vec<MigrationEntry>,
});
impl MigrationReport {
    fn validate(&self) -> Result<(), &'static str> {
        if self.entries.len() > MIGRATIONS { return Err("too many migration entries"); }
        if self.source == MigrationSource::None && !self.entries.is_empty() {
            return Err("source none has entries");
        }
        self.entries.iter().try_for_each(MigrationEntry::validate)
    }
}

sized_tree_object!(ProjectList, ProjectListWire, "ProjectList", {
    #[serde(with = "safe_number")] pub revision: u64,
    pub projects: Vec<ProjectInfo>,
    #[serde(deserialize_with = "required_nullable")] pub active_repo_id: Option<String>,
    #[serde(deserialize_with = "required_nullable")] pub active_repo_key: Option<RepoKey>,
    pub active_project_ids: Vec<String>,
    #[serde(deserialize_with = "required_nullable")] pub last_drop: Option<TreeDropSummary>,
    pub migration: MigrationReport,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
});
impl ProjectList {
    fn validate(&self) -> Result<(), &'static str> {
        if self.projects.len() > PROJECTS { return Err("too many projects"); }
        if !unique_ids(&self.projects.iter().map(|project| project.project_id.clone()).collect::<Vec<_>>()) {
            return Err("duplicate project ID");
        }
        for project in &self.projects {
            project.validate()?;
            if project.status == ProjectStatus::Blocked && project.scan.cached_count != 0 {
                return Err("blocked project has cached repositories");
            }
            if project.tree_revision > self.revision {
                return Err("future project tree revision");
            }
        }

        match (&self.active_repo_id, &self.active_repo_key) {
            (None, None) | (Some(_), Some(_)) => {}
            _ => return Err("active repo fields must agree"),
        }
        if let Some(id) = &self.active_repo_id { validate_id(id, 128).map_err(|_| "invalid active repo ID")?; }
        if !self.active_project_ids.is_empty() && self.active_repo_id.is_none() {
            return Err("active projects without a repo");
        }
        if !unique_ids(&self.active_project_ids) { return Err("invalid active project IDs"); }
        let mut last = None;
        for id in &self.active_project_ids {
            let index = self.projects.iter().position(|project| &project.project_id == id)
                .ok_or("unknown active project")?;
            let project = &self.projects[index];
            if project.status == ProjectStatus::Blocked { return Err("blocked project is active"); }
            if project.scan.cached_count == 0 { return Err("active project has no cached repositories"); }
            if last.is_some_and(|previous| previous >= index) { return Err("active projects are not ordered"); }
            last = Some(index);
        }

        if let Some(drop) = &self.last_drop {
            drop.validate()?;
            if drop.revision > self.revision { return Err("future drop revision"); }
        }
        self.migration.validate()?;
        if !warnings_valid(&self.warnings) { return Err("invalid warnings"); }
        if self.wire_bytes() > LIST_BYTES { return Err("ProjectList too large"); }
        Ok(())
    }
}

sized_tree_object!(ProjectTree, ProjectTreeWire, "ProjectTree", {
    #[serde(with = "project_id")] pub project_id: String,
    #[serde(with = "safe_number")] pub revision: u64,
    #[serde(with = "safe_number")] pub generation: u64,
    pub repositories: Vec<RepositoryNode>,
    #[serde(with = "warnings")] pub warnings: Vec<Warning>,
});
impl ProjectTree {
    fn validate(&self) -> Result<(), &'static str> {
        validate_id(&self.project_id, 128).map_err(|_| "invalid project ID")?;
        if self.repositories.len() > REPOSITORIES { return Err("too many repositories"); }
        if !unique_ids(&self.repositories.iter().map(|node| node.repository_id.clone()).collect::<Vec<_>>())
            || !unique_keys(&self.repositories.iter().map(|node| node.repo_key.as_str()).collect::<Vec<_>>()) {
            return Err("duplicate repository identity");
        }
        for node in &self.repositories { node.validate()?; }
        if !warnings_valid(&self.warnings) { return Err("invalid warnings"); }
        if self.wire_bytes() > TREE_BYTES { return Err("ProjectTree too large"); }
        Ok(())
    }
}

sized_tree_object!(ProjectSnapshot, ProjectSnapshotWire, "ProjectSnapshot", {
    pub list: ProjectList,
    #[serde(deserialize_with = "required_nullable")] pub tree: Option<ProjectTree>,
});
impl ProjectSnapshot {
    fn validate(&self) -> Result<(), &'static str> {
        self.list.validate()?;
        if let Some(tree) = &self.tree {
            tree.validate()?;
            let parent = self.list.projects.iter()
                .find(|project| project.project_id == tree.project_id)
                .ok_or("tree project missing from list")?;
            if tree.revision != parent.tree_revision { return Err("tree revision mismatch"); }
            if tree.revision > self.list.revision { return Err("future tree revision"); }
            if tree.generation != parent.scan.generation { return Err("tree generation mismatch"); }
            if tree.repositories.len() as u64 != parent.scan.cached_count {
                return Err("cachedCount mismatch");
            }
            let listed = self.list.active_project_ids.iter().any(|id| id == &tree.project_id);
            let present = self.list.active_repo_key.as_ref().is_some_and(|active_key| {
                tree.repositories.iter().any(|node| !node.hidden && &node.repo_key == active_key)
            });
            if listed != present { return Err("active tree association mismatch"); }
        }
        if self.wire_bytes() > SNAPSHOT_BYTES { return Err("ProjectSnapshot too large"); }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddProjectResult {
    Cancelled {},
    Added { project_id: String, existing: bool, snapshot: ProjectSnapshot },
}
impl AddProjectResult {
    fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Cancelled {} => Ok(()),
            Self::Added { project_id, snapshot, .. } => {
                validate_id(project_id, 128).map_err(|_| "invalid project ID")?;
                let tree = snapshot.tree.as_ref().ok_or("added project result requires a tree")?;
                if &tree.project_id != project_id { return Err("added tree project mismatch"); }
                snapshot.validate()
            }
        }
    }
}
fn serialize_project_id_ref<S: Serializer>(value: &&str, serializer: S) -> Result<S::Ok, S::Error> {
    validate_id(value, 128).map_err(|_| serde::ser::Error::custom("invalid project ID"))?;
    serializer.serialize_str(value)
}
#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum AddProjectResultRef<'a> {
    Cancelled {},
    Added {
        #[serde(serialize_with = "serialize_project_id_ref")]
        project_id: &'a str,
        existing: bool,
        snapshot: &'a ProjectSnapshot,
    },
}
impl Serialize for AddProjectResult {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate().map_err(serde::ser::Error::custom)?;
        match self {
            Self::Cancelled {} => AddProjectResultRef::Cancelled {}.serialize(serializer),
            Self::Added { project_id, existing, snapshot } => AddProjectResultRef::Added {
                project_id,
                existing: *existing,
                snapshot,
            }
            .serialize(serializer),
        }
    }
}
impl<'de> Deserialize<'de> for AddProjectResult {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        strict_request! {
        #[serde(tag = "outcome", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
        enum AddWire "AddWire" {
            Cancelled {},
            Added { #[serde(with = "project_id")] project_id: String, existing: bool, snapshot: ProjectSnapshot },
        }
        }
        let result = match AddWire::deserialize(deserializer)? {
            AddWire::Cancelled {} => Self::Cancelled {},
            AddWire::Added { project_id, existing, snapshot } => Self::Added { project_id, existing, snapshot },
        };
        result.validate().map_err(serde::de::Error::custom)?;
        Ok(result)
    }
}
validated_tree_object!(OpenProjectResult, OpenProjectResultWire, "OpenProjectResult", {
    #[serde(with = "project_id")] pub project_id: String,
    #[serde(with = "project_id")] pub repository_id: String,
    pub repo_key: RepoKey,
    pub repo: RepoInfo,
});
impl OpenProjectResult {
    fn validate(&self) -> Result<(), &'static str> {
        validate_id(&self.project_id, 128).map_err(|_| "invalid project ID")?;
        validate_id(&self.repository_id, 128).map_err(|_| "invalid repository ID")?;
        if !text_len(&self.repo.display_name, DISPLAY_NAME_BYTES)
            || !text_len(&self.repo.display_path, DISPLAY_PATH_BYTES) {
            return Err("invalid repo display text");
        }
        Ok(())
    }
}

sized_tree_object!(ListProjectsRequest, ListProjectsRequestWire, "ListProjectsRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(deserialize_with = "required_nullable")] pub project_id: Option<String>,
});
impl ListProjectsRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if let Some(id) = &self.project_id { validate_id(id, 128).map_err(|_| "invalid project ID")?; }
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(AddProjectRequest, AddProjectRequestWire, "AddProjectRequest", {
    #[serde(with = "request_id")] pub request_id: String,
});
impl AddProjectRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(OpenProjectRequest, OpenProjectRequestWire, "OpenProjectRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "project_id")] pub project_id: String,
    #[serde(with = "project_id")] pub repository_id: String,
});
impl OpenProjectRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(RemoveProjectRequest, RemoveProjectRequestWire, "RemoveProjectRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "project_id")] pub project_id: String,
});
impl RemoveProjectRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(ReorderProjectsRequest, ReorderProjectsRequestWire, "ReorderProjectsRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(deserialize_with = "required_nullable")] pub project_id: Option<String>,
    pub order: Vec<String>,
});
impl ReorderProjectsRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if let Some(id) = &self.project_id { validate_id(id, 128).map_err(|_| "invalid project ID")?; }
        let max = if self.project_id.is_none() { PROJECTS } else { REPOSITORIES };
        if self.order.len() > max { return Err("too many reordered IDs"); }
        if !unique_ids(&self.order) { return Err("invalid reorder IDs"); }
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(RefreshProjectTreeRequest, RefreshProjectTreeRequestWire, "RefreshProjectTreeRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "project_id")] pub project_id: String,
    #[serde(with = "safe_number")] pub expected_generation: u64,
});
impl RefreshProjectTreeRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(CancelProjectScanRequest, CancelProjectScanRequestWire, "CancelProjectScanRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "project_id")] pub project_id: String,
    #[serde(with = "request_id")] pub scan_request_id: String,
    #[serde(with = "safe_number")] pub generation: u64,
});
impl CancelProjectScanRequest {
    fn validate(&self) -> Result<(), &'static str> {
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

sized_tree_object!(UpdateProjectTreeStateRequest, UpdateProjectTreeStateRequestWire, "UpdateProjectTreeStateRequest", {
    #[serde(with = "request_id")] pub request_id: String,
    #[serde(with = "project_id")] pub project_id: String,
    pub change: TreeStateChange,
});
impl UpdateProjectTreeStateRequest {
    fn validate(&self) -> Result<(), &'static str> {
        self.change.validate()?;
        if self.wire_bytes() > REQUEST_BYTES { return Err("request too large"); }
        Ok(())
    }
}

validated_tree_object!(CancelProjectScanResult, CancelProjectScanResultWire, "CancelProjectScanResult", {
    pub cancelled: bool,
});
impl CancelProjectScanResult { fn validate(&self) -> Result<(), &'static str> { Ok(()) } }

strict_request! {
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase", deny_unknown_fields)]
enum TreeStateChange "TreeStateChange" {
    Alias { #[serde(with = "alias_or_null")] alias: Option<String> },
    Expanded { expanded: bool },
    Hidden { #[serde(with = "project_id")] repository_id: String, hidden: bool },
}
}
impl TreeStateChange {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::Alias { alias } => {
                if alias.as_ref().is_some_and(|value| !alias_text(value)) { return Err("invalid alias"); }
            }
            Self::Expanded { .. } => {}
            Self::Hidden { repository_id, .. } => {
                validate_id(repository_id, 128).map_err(|_| "invalid repository ID")?;
            }
        }
        Ok(())
    }
}
