use super::map_only;
use super::migration::{
    verify_source_evidence, MigrationCandidate, MigrationRecord, SourceEvidence, StoredMigration,
};
use crate::projects::{
    ancestors, allocate, file_valid, hex, identity, parent_valid, source_identity, unhex,
    valid_root, Identity, StoreTicket, Temp, DIRECTORY, NOFOLLOW, NONBLOCK,
};
use crate::types::project_tree::{MigrationOutcome, MigrationSource};
use crate::types::{validate_id, AppError, ErrorCode, RepoKey, Warning};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::HashSet,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::AtomicU64,
        Arc,
    },
};

const FILE_BYTES: usize = 4 * 1024 * 1024;
const ROOT_BYTES: usize = 4096;
const PROJECTS: usize = 200;
const REPOSITORIES: usize = 1000;
const REFERENCES: usize = 20000;
const ALIAS_BYTES: usize = 255;
const WARNINGS: usize = 32;
static IDS: AtomicU64 = AtomicU64::new(0);
static NONCES: AtomicU64 = AtomicU64::new(0);

fn storage() -> AppError { AppError::new("", ErrorCode::StorageFailed, "项目树存储不可用。", true) }
fn read_only() -> AppError { AppError::new("", ErrorCode::PermissionDenied, "The project list is read-only in this window.", false) }
fn replaced() -> AppError { AppError::new("", ErrorCode::StaleRequest, "The saved project list changed while being read. Select Refresh to try again.", true) }
fn committed_storage() -> AppError { AppError::new("", ErrorCode::StorageFailed, "项目树已提交，但存储身份异常；请重试项目树列表。", true) }
fn limit() -> AppError { AppError::new("", ErrorCode::OutputLimit, "项目树存储超过上限。", true) }
fn invalid() -> AppError { AppError::new("", ErrorCode::InvalidRequest, "项目树存储内容无效。", false) }
fn durability() -> Warning { Warning { code: "projectTreeDurabilityUncertain".into(), message: "项目树已保存，但磁盘持久性未确认。".into() } }

fn required_nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where D: Deserializer<'de>, T: Deserialize<'de> {
    Option::<T>::deserialize(deserializer)
}

fn valid_alias(alias: &str) -> bool {
    (1..=ALIAS_BYTES).contains(&alias.len()) && !alias.chars().any(char::is_control)
}

fn unique_keys(keys: &[RepoKey]) -> bool {
    keys.iter().enumerate().all(|(index, key)| keys[..index].iter().all(|other| other != key))
}

fn next_id(counter: &AtomicU64) -> Result<String, AppError> {
    Ok(format!("project_{}", allocate(counter)?))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectState {
    pub project_id: String,
    pub root: PathBuf,
    pub alias: Option<String>,
    pub expanded: bool,
    pub repository_order: Vec<RepoKey>,
    pub hidden_repositories: Vec<RepoKey>,
    pub retained_unavailable: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredProject {
    root: String,
    #[serde(deserialize_with = "required_nullable")]
    alias: Option<String>,
    expanded: bool,
    repository_order: Vec<RepoKey>,
    hidden_repositories: Vec<RepoKey>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StoredProjectWire {
    root: String,
    #[serde(deserialize_with = "required_nullable")]
    alias: Option<String>,
    expanded: bool,
    repository_order: Vec<RepoKey>,
    hidden_repositories: Vec<RepoKey>,
}

map_only!(StoredProject, StoredProjectWire { root, alias, expanded, repository_order, hidden_repositories });

#[derive(Serialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u8,
    migration: StoredMigration,
    projects: Vec<StoredProject>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentWire {
    version: u8,
    migration: StoredMigration,
    projects: Vec<StoredProject>,
}

map_only!(Document, DocumentWire { version, migration, projects });

struct Loaded {
    source: Identity,
    projects: Vec<ProjectState>,
    records: Vec<MigrationRecord>,
    migration_source: MigrationSource,
}

pub struct ProjectTreeStore {
    directory: File,
    path: PathBuf,
    source: Option<Identity>,
    unavailable: bool,
    read_only: bool,
    committed: bool,
    migration_source: MigrationSource,
    migration_records: Vec<MigrationRecord>,
    projects: Vec<ProjectState>,
    warnings: Vec<Warning>,
    #[cfg(debug_assertions)]
    ids: Option<Arc<AtomicU64>>,
    #[cfg(debug_assertions)]
    nonces: Option<Arc<AtomicU64>>,
}

impl ProjectTreeStore {
    pub(crate) fn validate_new_path(path: &Path) -> Result<(), AppError> {
        validate_path(path)
    }

    pub fn load_new(path: PathBuf) -> Result<Option<Self>, AppError> {
        Self::load_with(path, true)
    }

    /// Read an existing store for a browse-only window. This never creates the
    /// data directory, chmods the store or quarantines invalid bytes: the
    /// writer-only paths above own those side effects.
    pub fn load_new_read_only(path: PathBuf) -> Result<Option<Self>, AppError> {
        Self::load_with(path, false)
    }

    fn load_with(path: PathBuf, normalize_permissions: bool) -> Result<Option<Self>, AppError> {
        let directory = if normalize_permissions {
            prepare_directory(&path)?
        } else {
            prepare_directory_read_only(&path)?
        };
        let mut loaded = load_document_with(&path, &directory, normalize_permissions);
        if !normalize_permissions {
            for _ in 0..2 {
                if !matches!(&loaded, Err(error) if error.code == ErrorCode::StaleRequest) { break; }
                loaded = load_document_with(&path, &directory, false);
                if matches!(loaded, Ok(None)) { return Err(storage()); }
            }
        }
        let Some(loaded) = loaded? else {
            return Ok(None);
        };
        let projects = assign_ids(loaded.projects, None)?;
        Ok(Some(Self {
            directory,
            path,
            source: Some(loaded.source),
            unavailable: false,
            read_only: !normalize_permissions,
            committed: false,
            migration_source: loaded.migration_source,
            migration_records: loaded.records,
            projects,
            warnings: Vec::new(),
            #[cfg(debug_assertions)]
            ids: None,
            #[cfg(debug_assertions)]
            nonces: None,
        }))
    }

    pub fn commit_migration(path: PathBuf, candidate: MigrationCandidate, ticket: &StoreTicket) -> Result<Self, AppError> {
        Self::commit_migration_retained(path, candidate, ticket).map_err(|(error, _)| error)
    }

    pub fn commit_migration_retained(
        path: PathBuf,
        candidate: MigrationCandidate,
        ticket: &StoreTicket,
    ) -> Result<Self, (AppError, Option<Self>)> {
        let evidence = candidate.evidence.clone();
        let prepared = (|| -> Result<(File, Vec<ProjectState>, Vec<u8>, Vec<MigrationRecord>, MigrationSource), AppError> {
            let directory = prepare_directory(&path)?;
            match source_identity(&path) {
                Ok(None) => {}
                Ok(Some(_)) => return Err(storage()),
                Err(_) => return Err(storage()),
            }
            if let Some(evidence) = &evidence {
                verify_source_evidence(evidence).map_err(|_| storage())?;
            }
            let retained = candidate.retained_roots.iter()
                .map(|root| root.as_os_str().as_bytes().to_vec())
                .collect::<HashSet<_>>();
            let mut projects = Vec::new();
            for root in &candidate.project_roots {
                let project_id = next_id(&IDS)?;
                projects.push(ProjectState {
                    project_id,
                    root: root.clone(),
                    alias: None,
                    expanded: false,
                    repository_order: Vec::new(),
                    hidden_repositories: Vec::new(),
                    retained_unavailable: retained.contains(root.as_os_str().as_bytes()),
                });
            }
            validate_projects_for_write(&projects)?;
            let document = make_document(candidate.source, &candidate.records, &projects)?;
            let bytes = encode_document(&document)?;
            Ok((directory, projects, bytes, candidate.records, candidate.source))
        })();
        let (directory, projects, bytes, records, source) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => return Err((error, None)),
        };
        if let Err(error) = ticket.admit() { return Err((error, None)); }
        let mut store = Self {
            directory,
            path,
            source: None,
            unavailable: false,
            read_only: false,
            committed: false,
            migration_source: source,
            migration_records: records,
            projects: Vec::new(),
            warnings: Vec::new(),
            #[cfg(debug_assertions)]
            ids: None,
            #[cfg(debug_assertions)]
            nonces: None,
        };
        match store.write_document_checked(&bytes, &projects, evidence.as_ref()) {
            Ok(()) => Ok(store),
            Err(error) if store.committed => Err((error, Some(store))),
            Err(error) => Err((error, None)),
        }
    }

    pub fn recover(&mut self) -> Result<(), AppError> {
        if self.read_only { return Err(read_only()); }
        self.unavailable = true;
        self.committed = false;
        let path = self.path.clone();
        let directory = prepare_directory(&path)?;
        let Some(loaded) = load_document_with(&path, &directory, true)? else { return Err(storage()); };
        let projects = assign_ids(loaded.projects, Some(&self.projects))?;
        let warnings = self.warnings.clone();
        #[cfg(debug_assertions)]
        let ids = self.ids.clone();
        #[cfg(debug_assertions)]
        let nonces = self.nonces.clone();
        *self = Self {
            directory,
            path,
            source: Some(loaded.source),
            unavailable: false,
            read_only: false,
            committed: false,
            migration_source: loaded.migration_source,
            migration_records: loaded.records,
            projects,
            warnings,
            #[cfg(debug_assertions)]
            ids,
            #[cfg(debug_assertions)]
            nonces,
        };
        Ok(())
    }

    pub fn projects(&self) -> &[ProjectState] { &self.projects }
    pub fn migration_source(&self) -> MigrationSource { self.migration_source }
    pub fn migration_entries(&self) -> &[MigrationRecord] { &self.migration_records }
    pub fn warnings(&self) -> &[Warning] { &self.warnings }
    pub fn write_blocked(&self) -> bool { self.read_only || self.unavailable }
    pub fn last_write_committed(&self) -> bool { self.committed }

    pub fn project(&self, id: &str) -> Result<&ProjectState, AppError> {
        self.ready()?;
        self.projects.iter().find(|project| project.project_id == id).ok_or_else(invalid)
    }

    pub fn root_of(&self, id: &str) -> Result<PathBuf, AppError> {
        self.project(id).map(|project| project.root.clone())
    }

    pub fn add(&mut self, root: PathBuf, ticket: &StoreTicket) -> Result<(ProjectState, bool), AppError> {
        self.begin_write()?;
        if let Some(existing) = self.projects.iter()
            .find(|project| project.root.as_os_str().as_bytes() == root.as_os_str().as_bytes())
            .cloned()
        {
            if existing.expanded { return Ok((existing, false)); }
            let mut projects = self.projects.clone();
            let project = projects.iter_mut().find(|project| project.project_id == existing.project_id).unwrap();
            project.expanded = true;
            self.save(projects, ticket)?;
            return Ok((self.project(&existing.project_id)?.clone(), false));
        }
        let bytes = root.as_os_str().as_bytes();
        if bytes.len() > ROOT_BYTES { return Err(limit()); }
        if !valid_root(bytes) { return Err(invalid()); }
        if self.projects.len() >= PROJECTS { return Err(limit()); }
        let project = ProjectState {
            project_id: next_id(self.id_counter())?,
            root,
            alias: None,
            expanded: true,
            repository_order: Vec::new(),
            hidden_repositories: Vec::new(),
            retained_unavailable: false,
        };
        let mut projects = self.projects.clone();
        projects.push(project.clone());
        self.save(projects, ticket)?;
        Ok((project, true))
    }

    pub fn remove(&mut self, id: &str, ticket: &StoreTicket) -> Result<(), AppError> {
        self.begin_write()?;
        if !self.projects.iter().any(|project| project.project_id == id) { return Err(invalid()); }
        let projects = self.projects.iter().filter(|project| project.project_id != id).cloned().collect();
        self.save(projects, ticket)
    }

    pub fn reorder(&mut self, order: &[String], ticket: &StoreTicket) -> Result<(), AppError> {
        self.begin_write()?;
        if order.len() != self.projects.len() || order.iter().collect::<HashSet<_>>().len() != order.len() {
            return Err(invalid());
        }
        let projects = order.iter().map(|id| {
            self.projects.iter().find(|project| &project.project_id == id).cloned().ok_or_else(invalid)
        }).collect::<Result<Vec<_>, AppError>>()?;
        if order.iter().eq(self.projects.iter().map(|project| &project.project_id)) { return Ok(()); }
        self.save(projects, ticket)
    }

    pub fn update_alias(&mut self, id: &str, alias: Option<String>, ticket: &StoreTicket) -> Result<(), AppError> {
        self.begin_write()?;
        if alias.as_ref().is_some_and(|alias| !valid_alias(alias)) { return Err(invalid()); }
        let index = self.projects.iter().position(|project| project.project_id == id).ok_or_else(invalid)?;
        if self.projects[index].alias == alias { return Ok(()); }
        let mut projects = self.projects.clone();
        projects[index].alias = alias;
        self.save(projects, ticket)
    }

    pub fn update_expanded(&mut self, id: &str, expanded: bool, ticket: &StoreTicket) -> Result<(), AppError> {
        self.begin_write()?;
        let index = self.projects.iter().position(|project| project.project_id == id).ok_or_else(invalid)?;
        if self.projects[index].expanded == expanded { return Ok(()); }
        let mut projects = self.projects.clone();
        projects[index].expanded = expanded;
        self.save(projects, ticket)
    }

    pub fn update_hidden(&mut self, id: &str, key: &RepoKey, hidden: bool, ticket: &StoreTicket) -> Result<(), AppError> {
        self.begin_write()?;
        let index = self.projects.iter().position(|project| project.project_id == id).ok_or_else(invalid)?;
        let present = self.projects[index].hidden_repositories.contains(key);
        if present == hidden { return Ok(()); }
        let mut projects = self.projects.clone();
        if hidden {
            if projects[index].hidden_repositories.len() >= REPOSITORIES { return Err(limit()); }
            projects[index].hidden_repositories.push(key.clone());
        } else {
            projects[index].hidden_repositories.retain(|existing| existing != key);
        }
        self.save(projects, ticket)
    }

    pub fn reorder_repositories(&mut self, id: &str, order: &[RepoKey], ticket: &StoreTicket) -> Result<(), AppError> {
        self.reorder_repositories_with_tickets(id, order, &[ticket])
    }

    pub fn reorder_repositories_with_tickets(&mut self, id: &str, order: &[RepoKey], tickets: &[&StoreTicket]) -> Result<(), AppError> {
        self.begin_write()?;
        let index = self.projects.iter().position(|project| project.project_id == id).ok_or_else(invalid)?;
        if order.len() > REPOSITORIES { return Err(limit()); }
        if !unique_keys(order) { return Err(invalid()); }
        if self.projects[index].repository_order == order { return Ok(()); }
        let mut projects = self.projects.clone();
        projects[index].repository_order = order.to_vec();
        self.save_tickets(projects, tickets)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn set_test_counters(&mut self, ids: Option<u64>, nonces: Option<u64>) {
        self.ids = ids.map(|value| Arc::new(AtomicU64::new(value)));
        self.nonces = nonces.map(|value| Arc::new(AtomicU64::new(value)));
    }

    fn ready(&self) -> Result<(), AppError> { if self.unavailable { Err(storage()) } else { Ok(()) } }

    fn begin_write(&mut self) -> Result<(), AppError> {
        self.committed = false;
        if self.read_only { return Err(read_only()); }
        self.ready()
    }

    fn secure<T>(&mut self, result: Result<T, AppError>) -> Result<T, AppError> {
        if result.is_err() { self.unavailable = true; }
        result
    }

    fn check_storage(&mut self) -> Result<(), AppError> {
        let result = (|| {
            parent_valid(&self.directory, self.path.parent().unwrap()).map_err(|_| storage())?;
            if source_identity(&self.path).map_err(|_| storage())? != self.source { return Err(storage()); }
            Ok(())
        })();
        self.secure(result)
    }

    fn id_counter(&self) -> &AtomicU64 {
        #[cfg(debug_assertions)]
        if let Some(ids) = &self.ids { return ids; }
        &IDS
    }

    fn nonce_counter(&self) -> &AtomicU64 {
        #[cfg(debug_assertions)]
        if let Some(nonces) = &self.nonces { return nonces; }
        &NONCES
    }

    fn save(&mut self, projects: Vec<ProjectState>, ticket: &StoreTicket) -> Result<(), AppError> {
        self.save_tickets(projects, &[ticket])
    }

    fn save_tickets(&mut self, projects: Vec<ProjectState>, tickets: &[&StoreTicket]) -> Result<(), AppError> {
        self.ready()?;
        self.committed = false;
        validate_projects_for_write(&projects)?;
        let document = make_document(self.migration_source, &self.migration_records, &projects)?;
        let bytes = encode_document(&document)?;
        self.check_storage()?;
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::BeforeAdmit, &self.path);
        }
        for ticket in tickets { ticket.admit()?; }
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::Admitted, &self.path);
        }
        self.write_document(&bytes, &projects)
    }

    fn write_document(&mut self, bytes: &[u8], projects: &[ProjectState]) -> Result<(), AppError> {
        self.write_document_checked(bytes, projects, None)
    }

    fn write_document_checked(
        &mut self,
        bytes: &[u8],
        projects: &[ProjectState],
        source: Option<&SourceEvidence>,
    ) -> Result<(), AppError> {
        self.ready()?;
        self.committed = false;
        if injected("create") { return Err(storage()); }
        let mut temp = self.reserve()?;
        self.check_storage()?;
        self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::Write, &temp.path);
        }
        if injected("write") { return Err(storage()); }
        temp.file.write_all(bytes).map_err(|_| storage())?;
        if injected("file-sync") { return Err(storage()); }
        temp.file.sync_all().map_err(|_| storage())?;
        self.check_storage()?;
        self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::Rename, &temp.path);
        }
        self.check_storage()?;
        self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
        if let Some(source) = source { verify_source_evidence(source)?; }
        if injected("rename") {
            self.check_storage()?;
            self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
            return Err(storage());
        }
        if fs::rename(&temp.path, &self.path).is_err() {
            self.check_storage()?;
            self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
            return Err(storage());
        }
        temp.keep = true;
        self.source = Some(temp.identity);
        self.projects = projects.to_vec();
        self.committed = true;
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::Saved, &self.path);
        }
        if self.check_storage()
            .and_then(|_| self.secure(file_valid(&temp.file, &self.path, temp.identity).map_err(|_| storage())))
            .is_err()
        {
            return Err(committed_storage());
        }
        if injected("parent-sync") || self.directory.sync_all().is_err() {
            self.push_warning();
        }
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::Synced, &self.path);
        }
        self.check_storage()
            .and_then(|_| self.secure(file_valid(&temp.file, &self.path, temp.identity).map_err(|_| storage())))
            .map_err(|_| committed_storage())?;
        Ok(())
    }

    fn push_warning(&mut self) {
        if self.warnings.len() < WARNINGS && !self.warnings.iter().any(|warning| warning.code == "projectTreeDurabilityUncertain") {
            self.warnings.push(durability());
        }
    }

    fn reserve(&mut self) -> Result<Temp, AppError> {
        for _ in 0..16 {
            let nonce = allocate(self.nonce_counter())?;
            let mut name = self.path.file_name().ok_or_else(storage)?.to_os_string();
            name.push(format!(".tmp-{}-{nonce}", std::process::id()));
            let path = self.path.with_file_name(name);
            self.check_storage()?;
            let directory = self.directory.try_clone().map_err(|_| storage())?;
            match OpenOptions::new().write(true).create_new(true).mode(0o600).custom_flags(NOFOLLOW).open(&path) {
                Ok(file) => {
                    let metadata = file.metadata().map_err(|_| storage())?;
                    let temp = Temp {
                        identity: identity(&metadata),
                        path,
                        file,
                        directory,
                        keep: false,
                    };
                    #[cfg(debug_assertions)]
                    {
                        use test_support::Stage;
                        test_support::checkpoint(Stage::Reserved, &temp.path);
                    }
                    self.check_storage()?;
                    self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
                    self.secure(if injected("temp-permission") {
                        Err(storage())
                    } else {
                        temp.file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|_| storage())
                    })?;
                    self.secure(file_valid(&temp.file, &temp.path, temp.identity).map_err(|_| storage()))?;
                    return Ok(temp);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => {
                    self.check_storage()?;
                    return Err(storage());
                }
            }
        }
        Err(storage())
    }
}

fn injected(name: &str) -> bool {
    #[cfg(debug_assertions)]
    {
        use test_support::Fault;
        let fault = match name {
            "create" => Some(Fault::Create),
            "write" => Some(Fault::Write),
            "file-sync" => Some(Fault::FileSync),
            "rename" => Some(Fault::Rename),
            "parent-sync" => Some(Fault::ParentSync),
            "read" => Some(Fault::Read),
            "temp-permission" => Some(Fault::TempPermission),
            _ => None,
        };
        if fault.is_some_and(test_support::take_fault) { return true; }
    }
    let _ = name;
    false
}

fn validate_projects_for_write(projects: &[ProjectState]) -> Result<(), AppError> {
    if projects.len() > PROJECTS { return Err(limit()); }
    let mut roots = HashSet::new();
    let mut ids = HashSet::new();
    let mut references = 0usize;
    for project in projects {
        let bytes = project.root.as_os_str().as_bytes();
        if bytes.len() > ROOT_BYTES || !valid_root(bytes) || !roots.insert(bytes.to_vec()) {
            return Err(invalid());
        }
        validate_id(&project.project_id, 128).map_err(|_| invalid())?;
        if !ids.insert(project.project_id.clone()) { return Err(invalid()); }
        if project.alias.as_ref().is_some_and(|alias| !valid_alias(alias)) { return Err(invalid()); }
        if project.repository_order.len() > REPOSITORIES || project.hidden_repositories.len() > REPOSITORIES {
            return Err(limit());
        }
        if !unique_keys(&project.repository_order) || !unique_keys(&project.hidden_repositories) {
            return Err(invalid());
        }
        references = references
            .checked_add(project.repository_order.len())
            .and_then(|total| total.checked_add(project.hidden_repositories.len()))
            .ok_or_else(limit)?;
        if references > REFERENCES { return Err(limit()); }
    }
    Ok(())
}

fn make_document(source: MigrationSource, records: &[MigrationRecord], projects: &[ProjectState]) -> Result<Document, AppError> {
    let migration = StoredMigration::from_records(source, records)?;
    Ok(Document {
        version: 1,
        migration,
        projects: projects.iter().map(|project| StoredProject {
            root: hex(project.root.as_os_str().as_bytes()),
            alias: project.alias.clone(),
            expanded: project.expanded,
            repository_order: project.repository_order.clone(),
            hidden_repositories: project.hidden_repositories.clone(),
        }).collect(),
    })
}

fn encode_document(document: &Document) -> Result<Vec<u8>, AppError> {
    let bytes = serde_json::to_vec(document).map_err(|_| storage())?;
    if bytes.len() > FILE_BYTES { return Err(limit()); }
    Ok(bytes)
}

fn validate_path(path: &Path) -> Result<(), AppError> {
    if !valid_root(path.as_os_str().as_bytes())
        || path.parent().is_none_or(|parent| parent.as_os_str().is_empty())
        || path.file_name().is_none()
    {
        return Err(storage());
    }
    Ok(())
}

fn prepare_directory(path: &Path) -> Result<File, AppError> {
    prepare_directory_with(path, true)
}

fn prepare_directory_read_only(path: &Path) -> Result<File, AppError> {
    prepare_directory_with(path, false)
}

fn prepare_directory_with(path: &Path, normalize_permissions: bool) -> Result<File, AppError> {
    validate_path(path)?;
    let parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).ok_or_else(storage)?;
    path.file_name().ok_or_else(storage)?;
    ancestors(parent.parent().ok_or_else(storage)?).map_err(|_| storage())?;
    match fs::symlink_metadata(parent) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if normalize_permissions {
                fs::DirBuilder::new().mode(0o700).create(parent).map_err(|_| storage())?;
            } else {
                return Err(storage());
            }
        }
        _ => return Err(storage()),
    }
    let expected = identity(&fs::symlink_metadata(parent).map_err(|_| storage())?);
    #[cfg(debug_assertions)]
    {
        use test_support::Stage;
        test_support::checkpoint(Stage::DirOpen, parent);
    }
    let directory = OpenOptions::new().read(true).custom_flags(NOFOLLOW | DIRECTORY | NONBLOCK).open(parent)
        .map_err(|_| storage())?;
    let metadata = directory.metadata().map_err(|_| storage())?;
    if !metadata.is_dir() || identity(&metadata) != expected { return Err(storage()); }
    parent_valid(&directory, parent).map_err(|_| storage())?;
    if normalize_permissions {
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::DirPermissions, parent);
        }
        directory.set_permissions(fs::Permissions::from_mode(0o700)).map_err(|_| storage())?;
        parent_valid(&directory, parent).map_err(|_| storage())?;
    }
    Ok(directory)
}

fn load_document_with(path: &Path, directory: &File, normalize_permissions: bool) -> Result<Option<Loaded>, AppError> {
    let check_parent = || parent_valid(directory, path.parent().unwrap()).map_err(|_| storage());
    check_parent()?;
    #[cfg(debug_assertions)]
    {
        use test_support::Stage;
        test_support::checkpoint(Stage::FileOpen, path);
    }
    check_parent()?;
    let expected = match source_identity(path) {
        Ok(Some(identity)) => identity,
        Ok(None) => {
            check_parent()?;
            return Ok(None);
        }
        Err(_) => return Err(storage()),
    };
    let check_file = |file: &File| {
        if normalize_permissions {
            return file_valid(file, path, expected).map_err(|_| storage());
        }
        let metadata = file.metadata().map_err(|_| storage())?;
        let opened = identity(&metadata);
        let current = source_identity(path).map_err(|_| storage())?.ok_or_else(storage)?;
        if !metadata.is_file() { return Err(storage()); }
        if opened == expected && current == expected { return Ok(()); }
        check_parent()?;
        // A regular file replaced the original inode under the same directory.
        // Anything else (including disappearance or an unsafe path) is not a retry.
        if current.dev == expected.dev && current != expected && (opened == expected || opened == current) {
            return Err(replaced());
        }
        Err(storage())
    };
    check_parent()?;
    let file = OpenOptions::new().read(true).custom_flags(NOFOLLOW | NONBLOCK).open(path)
        .map_err(|_| storage())?;
    check_parent()?;
    #[cfg(debug_assertions)]
    {
        use test_support::Stage;
        test_support::checkpoint(Stage::FileOpened, path);
    }
    check_parent()?;
    check_file(&file)?;
    check_parent()?;
    if normalize_permissions {
        #[cfg(debug_assertions)]
        {
            use test_support::Stage;
            test_support::checkpoint(Stage::FilePermissions, path);
        }
        check_parent()?;
        file.set_permissions(fs::Permissions::from_mode(0o600)).map_err(|_| storage())?;
        check_parent()?;
        file_valid(&file, path, expected).map_err(|_| storage())?;
        check_parent()?;
    }
    #[cfg(debug_assertions)]
    {
        use test_support::Stage;
        test_support::checkpoint(Stage::Read, path);
    }
    check_parent()?;
    let mut bytes = Vec::new();
    (&file).take((FILE_BYTES + 1) as u64).read_to_end(&mut bytes).map_err(|_| storage())?;
    check_parent()?;
    #[cfg(debug_assertions)]
    {
        use test_support::Stage;
        test_support::checkpoint(Stage::AfterRead, path);
    }
    check_parent()?;
    check_file(&file)?;
    check_parent()?;
    if injected("read") { return Err(storage()); }
    if bytes.len() > FILE_BYTES { return Err(limit()); }
    let document: Document = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(_) => return Err(storage()),
    };
    if document.version != 1 { return Err(storage()); }
    let records = document.migration.records().map_err(|_| storage())?;
    if document.projects.len() > PROJECTS { return Err(storage()); }
    let retained = records.iter().filter(|record| record.outcome == MigrationOutcome::RetainedUnavailable)
        .map(|record| record.root.as_os_str().as_bytes().to_vec()).collect::<HashSet<_>>();
    let mut roots = HashSet::new();
    let mut references = 0usize;
    let mut projects = Vec::new();
    for stored in &document.projects {
        let bytes = unhex(&stored.root).ok_or_else(storage)?;
        if bytes.len() > ROOT_BYTES || !valid_root(&bytes) || !roots.insert(bytes.clone()) {
            return Err(storage());
        }
        if stored.alias.as_ref().is_some_and(|alias| !valid_alias(alias)) { return Err(storage()); }
        if stored.repository_order.len() > REPOSITORIES || stored.hidden_repositories.len() > REPOSITORIES {
            return Err(storage());
        }
        if !unique_keys(&stored.repository_order) || !unique_keys(&stored.hidden_repositories) {
            return Err(storage());
        }
        references = references
            .checked_add(stored.repository_order.len())
            .and_then(|total| total.checked_add(stored.hidden_repositories.len()))
            .ok_or_else(storage)?;
        if references > REFERENCES { return Err(storage()); }
        projects.push(ProjectState {
            project_id: String::new(),
            root: PathBuf::from(std::ffi::OsString::from_vec(bytes.clone())),
            alias: stored.alias.clone(),
            expanded: stored.expanded,
            repository_order: stored.repository_order.clone(),
            hidden_repositories: stored.hidden_repositories.clone(),
            retained_unavailable: retained.contains(&bytes),
        });
    }
    check_parent()?;
    Ok(Some(Loaded {
        source: expected,
        projects,
        records,
        migration_source: document.migration.source,
    }))
}

fn assign_ids(projects: Vec<ProjectState>, previous: Option<&[ProjectState]>) -> Result<Vec<ProjectState>, AppError> {
    projects.into_iter().map(|mut project| {
        let preserved = previous.and_then(|previous| previous.iter()
            .find(|old| old.root.as_os_str().as_bytes() == project.root.as_os_str().as_bytes())
            .map(|old| old.project_id.clone()));
        project.project_id = match preserved {
            Some(id) => id,
            None => next_id(&IDS)?,
        };
        Ok(project)
    }).collect()
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod test_support {
    pub use crate::projects::{DIRECTORY, NOFOLLOW, NONBLOCK};
    use std::{
        cell::{Cell, RefCell},
        path::Path,
    };

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Stage {
        DirOpen, DirPermissions, FileOpen, FileOpened, FilePermissions, Read, AfterRead,
        Reserved, Write, Rename, Saved, Synced, BeforeAdmit, Admitted,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Fault { Create, Write, FileSync, Rename, ParentSync, Read, TempPermission }

    thread_local! {
        static HOOK: RefCell<Option<Box<dyn FnMut(Stage, &Path)>>> = RefCell::new(None);
        static FAULT: Cell<Option<Fault>> = Cell::new(None);
    }

    pub struct TestHook;

    impl Drop for TestHook {
        fn drop(&mut self) { HOOK.with(|hook| *hook.borrow_mut() = None); }
    }

    pub fn install(hook: impl FnMut(Stage, &Path) + 'static) -> TestHook {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
        TestHook
    }

    pub fn fail_next(fault: Fault) { FAULT.with(|slot| slot.set(Some(fault))); }

    pub(crate) fn checkpoint(stage: Stage, path: &Path) {
        HOOK.with(|hook| {
            if let Some(hook) = hook.borrow_mut().as_mut() { hook(stage, path); }
        });
    }

    pub(crate) fn take_fault(fault: Fault) -> bool {
        FAULT.with(|slot| {
            if slot.get() == Some(fault) { slot.set(None); true } else { false }
        })
    }
}
