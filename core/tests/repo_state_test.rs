mod common;

use std::{
    fs,
    os::unix::{ffi::OsStrExt, fs::symlink},
    path::{Path, PathBuf},
};

use common::{TestRepo, TestService};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    types::*,
};

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

fn bound_service(data: &TestRepo) -> TestService {
    let service = TestService::new(Runner::new(), env());
    service.bind_data_dir(data.root.clone()).unwrap();
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    service
}

fn unbound_service() -> TestService {
    let service = TestService::new(Runner::new(), env());
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    service
}

fn open(service: &TestService, t: &TestRepo) -> RepoInfo {
    service.add_and_open(&t.root).unwrap()
}

fn get(service: &TestService, repo_id: &str) -> Result<RepoStateResult, AppError> {
    service.get_repo_state(GetRepoStateRequest { request_id: "get".into(), repo_id: repo_id.into() })
}

fn update(service: &TestService, repo_id: &str, state: RepoState) -> Result<RepoStateResult, AppError> {
    service.update_repo_state(UpdateRepoStateRequest {
        request_id: "update".into(), repo_id: repo_id.into(), state,
    })
}

fn fixtures() -> serde_json::Value {
    serde_json::from_str(include_str!("../../tests/fixtures/contracts-parity.json")).unwrap()
}

fn custom_state() -> RepoState {
    serde_json::from_value(fixtures()["repoState"]["custom"].clone()).unwrap()
}

fn repo_key(root: &Path) -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    let bytes = root.as_os_str().as_bytes();
    let mut key = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

fn commit_one(t: &TestRepo) {
    t.write(b"a", b"one\n");
    t.commit("one");
}

enum Swap { Directory, Symlink }

struct ReplacedRoot { original: PathBuf, saved: PathBuf, replacement: Option<PathBuf>, symlink: bool }

impl ReplacedRoot {
    fn new(t: &TestRepo, outside: &TestRepo, swap: Swap) -> Self {
        let original = t.root.clone();
        let saved = original.with_file_name(format!("{}-saved-root", original.file_name().unwrap().to_string_lossy()));
        fs::rename(&original, &saved).unwrap();
        match swap {
            Swap::Directory => {
                fs::rename(&outside.root, &original).unwrap();
                Self { original, saved, replacement: Some(outside.root.clone()), symlink: false }
            }
            Swap::Symlink => {
                symlink(&outside.root, &original).unwrap();
                Self { original, saved, replacement: None, symlink: true }
            }
        }
    }
}

impl Drop for ReplacedRoot {
    fn drop(&mut self) {
        if self.symlink { let _ = fs::remove_file(&self.original); }
        else if let Some(replacement) = &self.replacement { let _ = fs::rename(&self.original, replacement); }
        else { let _ = fs::remove_dir_all(&self.original); }
        let _ = fs::rename(&self.saved, &self.original);
    }
}

#[test]
fn default_without_record_does_not_write() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, RepoState::default());
    assert!(result.warnings.is_empty());
    assert!(!data.root.join("repo-states.json").exists(), "a default read must not create the store");
}

#[test]
fn default_fields_are_explicit_nulls() {
    let value = serde_json::to_value(RepoState::default()).unwrap();
    let object = value.as_object().unwrap();
    assert_eq!(object.len(), 14);
    for name in ["name", "onRepoLoadShowSpecificBranches", "issueLinkingConfig", "pullRequestConfig"] {
        assert!(object.contains_key(name), "missing explicit null field {name}");
        assert_eq!(object[name], serde_json::Value::Null, "{name} must be explicit null");
    }
}

#[test]
fn replaced_root_blocks_repo_state_read() {
    for swap in [Swap::Directory, Swap::Symlink] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&t);
        let outside = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&outside);
        let data = TestRepo::empty();
        let service = bound_service(&data);
        let repo = open(&service, &t);
        let _swap = ReplacedRoot::new(&t, &outside, swap);

        let error = get(&service, &repo.repo_id).unwrap_err();
        assert_eq!(error.code, ErrorCode::RepositoryChanged);
        assert_eq!(error.request_id, "get");
        let stale = get(&service, &repo.repo_id).unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleSession);
    }
}

#[test]
fn update_then_read_and_persist() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);

    let mut state = custom_state();
    state.pull_request_config.as_mut().unwrap().host_root_url = "https://h///".into();
    let mut expected = state.clone();
    expected.pull_request_config.as_mut().unwrap().host_root_url = "https://h".into();

    let updated = update(&service, &repo.repo_id, state).unwrap();
    assert_eq!(updated.state, expected);
    assert_eq!(get(&service, &repo.repo_id).unwrap().state, expected);

    let reopened = bound_service(&data);
    let reopened_repo = open(&reopened, &t);
    let result = get(&reopened, &reopened_repo.repo_id).unwrap();
    assert_eq!(result.state, expected);
    assert!(result.warnings.is_empty());
}

#[test]
fn repos_isolated() {
    let first = TestRepo::new(ObjectFormat::Sha1);
    let second = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&first);
    commit_one(&second);
    let data = TestRepo::empty();
    let service = bound_service(&data);

    let first_repo = open(&service, &first);
    let mut first_state = RepoState::default();
    first_state.name = Some("First".into());
    update(&service, &first_repo.repo_id, first_state.clone()).unwrap();

    let second_repo = open(&service, &second);
    let result = get(&service, &second_repo.repo_id).unwrap();
    assert_eq!(result.state, RepoState::default());

    let mut second_state = RepoState::default();
    second_state.name = Some("Second".into());
    update(&service, &second_repo.repo_id, second_state.clone()).unwrap();

    let stale = get(&service, &first_repo.repo_id).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleSession);

    let first_again = open(&service, &first);
    assert_eq!(get(&service, &first_again.repo_id).unwrap().state, first_state);
    let second_again = open(&service, &second);
    assert_eq!(get(&service, &second_again.repo_id).unwrap().state, second_state);

    let file: serde_json::Value =
        serde_json::from_slice(&std::fs::read(data.root.join("repo-states.json")).unwrap()).unwrap();
    let repos = file["repos"].as_object().unwrap();
    assert_eq!(repos.len(), 2);
    assert!(repos.contains_key(&repo_key(&first.root)));
    assert!(repos.contains_key(&repo_key(&second.root)));
}

#[test]
fn not_bound_is_not_configured() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let service = unbound_service();
    let repo = open(&service, &t);
    assert_eq!(get(&service, &repo.repo_id).unwrap_err().code, ErrorCode::NotConfigured);
    assert_eq!(update(&service, &repo.repo_id, RepoState::default()).unwrap_err().code, ErrorCode::NotConfigured);
}

#[test]
fn field_rejections_name_the_field_and_never_write() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let mut valid = RepoState::default();
    valid.name = Some("Keep".into());
    update(&service, &repo.repo_id, valid).unwrap();
    let path = data.root.join("repo-states.json");
    let before = std::fs::read(&path).unwrap();

    let mut control = RepoState::default();
    control.hide_remotes = vec!["a\u{7}b".into()];
    let error = update(&service, &repo.repo_id, control).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("hideRemotes"), "{error:?}");
    assert_eq!(error.request_id, "update");
    assert_eq!(std::fs::read(&path).unwrap(), before, "invalid hideRemotes must not write");

    let mut nested = RepoState::default();
    let mut depth = serde_json::Map::new();
    depth.insert("a".into(), serde_json::json!({"b":{"c":{"d":{}}}}));
    nested.view = ViewState(depth);
    let error = update(&service, &repo.repo_id, nested).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("view"), "{error:?}");
    assert_eq!(std::fs::read(&path).unwrap(), before, "invalid view must not write");

    // Security-relevant URL validation is exercised through the native
    // repository-state updater rather than the removed settings UI state.
    for url in ["https://example.invalid/\u{7}", &"x".repeat(2049)] {
        let mut state = RepoState::default();
        state.issue_linking_config = Some(IssueLinkingConfig { issue: "#1".into(), url: url.into() });
        let error = update(&service, &repo.repo_id, state).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("issue url"), "{error:?}");
        assert_eq!(std::fs::read(&path).unwrap(), before, "an invalid issue URL must not write");
    }

    let mut state = RepoState::default();
    state.issue_linking_config = Some(IssueLinkingConfig { issue: "#1".into(), url: "https://example.invalid/issues/${issue}".into() });
    let saved = update(&service, &repo.repo_id, state).unwrap();
    assert_eq!(saved.state.issue_linking_config.unwrap().url, "https://example.invalid/issues/${issue}");
}

#[test]
fn obsolete_import_field_is_ignored_and_preserved_on_update() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let mut stored = RepoState::default();
    stored.name = Some("Stored".into());
    let repos = serde_json::json!({repo_key(&t.root): {"state": serde_json::to_value(&stored).unwrap(), "lastImportAt": 42}});
    let file = serde_json::json!({"version":1,"repos":repos});
    std::fs::write(data.root.join("repo-states.json"), serde_json::to_vec(&file).unwrap()).unwrap();

    let service = bound_service(&data);
    let repo = open(&service, &t);
    let before = get(&service, &repo.repo_id).unwrap();
    assert_eq!(before.state, stored);
    assert!(before.warnings.is_empty(), "obsolete import data must not invalidate the record");

    let mut next = RepoState::default();
    next.name = Some("Next".into());
    let updated = update(&service, &repo.repo_id, next.clone()).unwrap();
    assert_eq!(updated.state, next);
    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(data.root.join("repo-states.json")).unwrap()).unwrap();
    assert_eq!(saved["repos"][repo_key(&t.root)]["lastImportAt"], 42, "unrelated writes preserve the obsolete native field");
    assert_eq!(saved["repos"][repo_key(&t.root)]["state"]["name"], "Next");
}

#[test]
fn invalid_entry_dropped_with_warning() {
    let bad_repo = TestRepo::new(ObjectFormat::Sha1);
    let good_repo = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&bad_repo);
    commit_one(&good_repo);
    let data = TestRepo::empty();

    let mut bad_state = serde_json::to_value(RepoState::default()).unwrap();
    bad_state.as_object_mut().unwrap().remove("showTags");
    let mut good_state = RepoState::default();
    good_state.name = Some("Valid".into());
    let good_state = serde_json::to_value(&good_state).unwrap();
    let mut repos = serde_json::Map::new();
    repos.insert(repo_key(&bad_repo.root), serde_json::json!({"state":bad_state,"lastImportAt":5}));
    repos.insert(repo_key(&good_repo.root), serde_json::json!({"state":good_state,"lastImportAt":42}));
    let mut file = serde_json::Map::new();
    file.insert("version".into(), serde_json::json!(1));
    file.insert("repos".into(), serde_json::Value::Object(repos));
    std::fs::write(data.root.join("repo-states.json"), serde_json::to_vec(&serde_json::Value::Object(file)).unwrap()).unwrap();

    let service = bound_service(&data);
    let bad = open(&service, &bad_repo);
    let result = get(&service, &bad.repo_id).unwrap();
    assert_eq!(result.state, RepoState::default());
    assert_eq!(result.warnings.len(), 1);
    assert_eq!(result.warnings[0].code, "invalidRepoState");

    let good = open(&service, &good_repo);
    let result = get(&service, &good.repo_id).unwrap();
    assert_eq!(result.state.name.as_deref(), Some("Valid"));
    assert!(result.warnings.is_empty());
}

#[test]
fn name_null_clears_on_reopen_without_touching_the_import_field() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let mut stored = RepoState::default();
    stored.name = Some("Persisted".into());
    let repos = serde_json::json!({repo_key(&t.root): {"state": serde_json::to_value(&stored).unwrap(), "lastImportAt": 42}});
    std::fs::write(
        data.root.join("repo-states.json"),
        serde_json::to_vec(&serde_json::json!({"version":1,"repos":repos})).unwrap(),
    ).unwrap();
    let file = data.root.join("repo-states.json");
    let before = std::fs::read(&file).unwrap();

    let service = bound_service(&data);
    let repo = open(&service, &t);
    let read = get(&service, &repo.repo_id).unwrap();
    assert_eq!(read.state.name.as_deref(), Some("Persisted"));
    assert_eq!(
        std::fs::read(&file).unwrap(), before,
        "reading a stored name must not rewrite the store"
    );

    let reopened = bound_service(&data);
    let reopened_repo = open(&reopened, &t);
    let mut state = stored;
    state.name = None;
    update(&reopened, &reopened_repo.repo_id, state).unwrap();
    let read_back = get(&reopened, &reopened_repo.repo_id).unwrap();
    assert_eq!(read_back.state.name, None, "name:null must clear the stored name");
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(saved["repos"][repo_key(&t.root)]["lastImportAt"], 42, "clearing a name must not drop the obsolete native field");
}

#[test]
fn oversized_or_unreadable_store_is_isolated() {
    use std::os::unix::fs::PermissionsExt;
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let path = data.root.join("repo-states.json");
    std::fs::write(&path, vec![b'x'; 4 * 1024 * 1024 + 1]).unwrap();

    let service = bound_service(&data);
    let repo = open(&service, &t);
    let quarantined = get(&service, &repo.repo_id).unwrap();
    assert_eq!(quarantined.state, RepoState::default());
    assert_eq!(quarantined.warnings.len(), 1);
    assert_eq!(quarantined.warnings[0].code, "storeQuarantined");
    assert!(!path.exists(), "the oversized store must be quarantined, not read");

    let recovered = get(&service, &repo.repo_id).unwrap();
    assert_eq!(recovered.state, RepoState::default());
    assert!(recovered.warnings.is_empty());

    std::fs::write(&path, serde_json::to_vec(&serde_json::json!({"version":1,"repos":{}})).unwrap()).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = get(&service, &repo.repo_id);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(unreadable.unwrap_err().code, ErrorCode::StorageFailed);
}
