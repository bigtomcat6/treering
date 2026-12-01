mod common;

use common::{add_and_scan, root_leaf, TestRepo};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    project_tree::ScanCandidate,
    service::project_tree_test_support as ts,
    service::Service,
    types::*,
};
use std::{
    fs,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
};

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

fn service(data: &TestRepo) -> Service {
    let service = Service::new(Runner::new(), env());
    service.bind_data_dir(data.root.clone()).unwrap();
    service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    service
}

fn publish_leaves(service: &Service, project_root: PathBuf, roots: &[PathBuf]) -> String {
    let project_id = ts::add_project(service, project_root).unwrap();
    let view = ts::cache_view(service, &project_id).unwrap();
    let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "synthetic".into(),
        project_id: project_id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let repositories = roots.iter().enumerate().map(|(index, root)| {
        ts::repository(root.clone(), format!("leaf{index}"), false)
    }).collect();
    ts::refresh_with_candidate(service, lease, ts::candidate(repositories)).unwrap();
    project_id
}

fn publish_candidate(service: &Service, project_id: &str, candidate: ScanCandidate) {
    let view = ts::cache_view(service, project_id).unwrap();
    let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "candidate".into(),
        project_id: project_id.into(),
        expected_generation: view.generation,
    }).unwrap();
    ts::refresh_with_candidate(service, lease, candidate).unwrap();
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
fn key(root: &Path) -> RepoKey { RepoKey::new(&repo_key(root)).unwrap() }

fn names(service: &Service, keys: Option<Vec<RepoKey>>) -> Result<RepoNamesResult, AppError> {
    let lease = service.begin_project_operation().unwrap();
    service.get_repo_names(GetRepoNamesRequest { request_id: "names".into(), repo_keys: keys }, &lease)
}

fn commit_one(t: &TestRepo) {
    t.write(b"a", b"one\n");
    t.commit("one");
}

fn init_repo(parent: &TestRepo, relative: &str) -> PathBuf {
    parent.git(&["init", relative]);
    fs::canonicalize(parent.root.join(relative)).unwrap()
}

fn write_names(data: &TestRepo, entries: &[(RepoKey, Option<&str>)]) {
    let mut repos = serde_json::Map::new();
    for (key, name) in entries {
        let mut state = RepoState::default();
        state.name = name.map(str::to_owned);
        repos.insert(key.as_str().to_owned(), serde_json::json!({
            "state": serde_json::to_value(&state).unwrap(),
            "lastImportAt": 42,
        }));
    }
    std::fs::write(data.root.join("repo-states.json"), serde_json::to_vec(&serde_json::json!({"version": 1, "repos": repos})).unwrap()).unwrap();
}

fn name_of<'a>(result: &'a RepoNamesResult, key: &RepoKey) -> Option<&'a str> {
    result.names.iter().find(|entry| &entry.repo_key == key).unwrap().name.as_deref()
}

#[test]
fn repo_names_use_the_cached_tree_whitelist_and_never_open() {
    let a = TestRepo::new(ObjectFormat::Sha1);
    let b = TestRepo::new(ObjectFormat::Sha1);
    let c = TestRepo::new(ObjectFormat::Sha1);
    for t in [&a, &b, &c] { commit_one(t); }
    let data = TestRepo::empty();
    let first = service(&data);
    let (_, _) = add_and_scan(&first, &a.root).unwrap();
    add_and_scan(&first, &b.root).unwrap();
    add_and_scan(&first, &c.root).unwrap();
    let keys = [key(&a.root), key(&b.root), key(&c.root)];
    write_names(&data, &[(keys[0].clone(), Some("Alias A")), (keys[1].clone(), Some("Alias B")), (keys[2].clone(), Some("Alias C"))]);
    // B/C are scanned and cached but never opened; array mode still reads both.
    let bc = names(&first, Some(vec![keys[1].clone(), keys[2].clone()])).unwrap();
    assert!(bc.bindings.is_empty());
    assert_eq!(name_of(&bc, &keys[1]), Some("Alias B"));
    assert_eq!(name_of(&bc, &keys[2]), Some("Alias C"));
    assert!(first.list_projects(&first.begin_project_operation().unwrap(), None).unwrap().list.active_repo_id.is_none());
    drop(first);

    // Rebuild: the tree discovery is in-memory, so a fresh service has no leaf
    // whitelist until it scans again. Registration alone never authorizes names.
    let service = service(&data);
    assert_eq!(names(&service, Some(vec![keys[0].clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
    let (a_snapshot, a_project) = add_and_scan(&service, &a.root).unwrap();
    let a_leaf = root_leaf(&a_snapshot);
    let all = names(&service, Some(vec![keys[0].clone()])).unwrap();
    assert_eq!(all.project_revision, service.list_projects(&service.begin_project_operation().unwrap(), None).unwrap().list.revision);
    assert!(all.bindings.is_empty());
    assert_eq!(name_of(&all, &keys[0]), Some("Alias A"));
    assert!(service.list_projects(&service.begin_project_operation().unwrap(), None).unwrap().list.active_repo_id.is_none(), "name reads never open a repository");

    // Hidden leaves remain authorized.
    let hide = UpdateProjectTreeStateRequest {
        request_id: "hide".into(), project_id: a_project.clone(),
        change: TreeStateChange::Hidden { repository_id: a_leaf.clone(), hidden: true },
    };
    service.update_project_tree_state(&service.begin_project_operation().unwrap(), &hide).unwrap();
    assert_eq!(name_of(&names(&service, Some(vec![keys[0].clone()])).unwrap(), &keys[0]), Some("Alias A"));

    // Removing the parent revokes its last association immediately.
    service.remove_project(&service.begin_project_operation().unwrap(), &a_project).unwrap();
    assert_eq!(names(&service, Some(vec![keys[0].clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
    // Registering another parent alone still has no cached leaf: a session or
    // registration entry cannot broaden the name whitelist without discovery.
    let added = service.add_selected(&service.begin_picker().unwrap(), &b.root).unwrap();
    assert!(matches!(added, AddProjectResult::Added { .. }));
    assert_eq!(names(&service, Some(vec![keys[1].clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn repo_names_null_is_rejected_and_array_mode_has_empty_bindings() {
    let repo = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&repo);
    let data = TestRepo::empty();
    let service = service(&data);
    let (_, project) = add_and_scan(&service, &repo.root).unwrap();
    let repo_key = key(&repo.root);
    write_names(&data, &[(repo_key.clone(), Some("Name"))]);
    assert_eq!(names(&service, None).unwrap_err().code, ErrorCode::InvalidRequest);
    let result = names(&service, Some(vec![repo_key.clone()])).unwrap();
    assert!(result.bindings.is_empty());
    assert_eq!(name_of(&result, &repo_key), Some("Name"));
    let _ = project;
}

#[test]
fn repo_names_known_keys_only_and_empty_skips_store() {
    let repo = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&repo);
    let data = TestRepo::empty();
    let service = service(&data);
    let (_, project) = add_and_scan(&service, &repo.root).unwrap();
    let known = key(&repo.root);
    write_names(&data, &[(known.clone(), Some("Known"))]);
    std::fs::set_permissions(data.root.join("repo-states.json"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let unknown = RepoKey::new("00").unwrap();
    assert_eq!(names(&service, Some(vec![unknown.clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
    assert_eq!(names(&service, Some(vec![unknown, known.clone()])).unwrap_err().code, ErrorCode::InvalidRequest, "one unknown key rejects the whole batch before loading");
    assert_eq!(names(&service, Some(vec![known.clone()])).unwrap_err().code, ErrorCode::StorageFailed, "a known key would have loaded the unreadable store");
    let empty = names(&service, Some(vec![])).unwrap();
    assert!(empty.names.is_empty() && empty.bindings.is_empty() && empty.warnings.is_empty());
    std::fs::set_permissions(data.root.join("repo-states.json"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let _ = project;
}

#[test]
fn repo_names_use_cached_root_after_move_without_stat() {
    let repo = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&repo);
    let data = TestRepo::empty();
    let service = service(&data);
    let (_, _project) = add_and_scan(&service, &repo.root).unwrap();
    let key = key(&repo.root);
    write_names(&data, &[(key.clone(), Some("Cached"))]);
    let saved = repo.root.with_extension("moved-away");
    std::fs::rename(&repo.root, &saved).unwrap();
    let result = names(&service, Some(vec![key.clone()])).unwrap();
    assert_eq!(name_of(&result, &key), Some("Cached"), "name reads use the cached discovery authority, not a new metadata probe");
    std::fs::rename(&saved, &repo.root).unwrap();
}

#[test]
fn tree_names_follow_discovery_authority() {
    let parent = TestRepo::empty();
    let nested = init_repo(&parent, "nested");
    let data = TestRepo::empty();
    let svc = service(&data);
    let (a_snapshot, a_project) = add_and_scan(&svc, &parent.root).unwrap();
    let (_, b_project) = add_and_scan(&svc, &nested).unwrap();
    let nested_key = key(&nested);
    let nested_leaf = a_snapshot.tree.as_ref().unwrap().repositories.iter()
        .find(|node| !node.is_project_root).expect("nested leaf").repository_id.clone();
    write_names(&data, &[(nested_key.clone(), Some("Nested"))]);
    let store_path = data.root.join("repo-states.json");
    let store_before = fs::read(&store_path).unwrap();

    // Overlapping parent and nested projects both authorize the leaf key.
    assert_eq!(name_of(&names(&svc, Some(vec![nested_key.clone()])).unwrap(), &nested_key), Some("Nested"));

    // The current Session keeps its independently trusted name after it is
    // opened; a later tree removal must not turn that into a name:null.
    let opened = svc.open_project(&svc.begin_open(&a_project, &nested_leaf).unwrap()).unwrap();
    assert_eq!(opened.repo_key, nested_key);
    let before_state = svc.get_repo_state(GetRepoStateRequest {
        request_id: "state".into(), repo_id: opened.repo.repo_id.clone(),
    }).unwrap();
    assert_eq!(before_state.state.name.as_deref(), Some("Nested"));
    assert_eq!(before_state.last_import_at, 42);
    assert!(before_state.pending_import.is_none());

    // Hidden leaves remain authorized.
    let hide = UpdateProjectTreeStateRequest {
        request_id: "hide".into(), project_id: a_project.clone(),
        change: TreeStateChange::Hidden { repository_id: nested_leaf, hidden: true },
    };
    svc.update_project_tree_state(&svc.begin_project_operation().unwrap(), &hide).unwrap();
    assert_eq!(name_of(&names(&svc, Some(vec![nested_key.clone()])).unwrap(), &nested_key), Some("Nested"));

    // A partial scan keeps the previously confirmed leaf and its name grant.
    let mut partial = ts::candidate(Vec::new());
    partial.state = ScanState::Partial;
    partial.reason = Some(ScanReason::TimeLimit);
    publish_candidate(&svc, &a_project, partial);
    assert_eq!(names(&svc, Some(vec![nested_key.clone()])).unwrap().names.len(), 1);

    // Removing the nested project revokes only its own association; the
    // overlapping parent still authorizes the same repoKey.
    svc.remove_project(&svc.begin_project_operation().unwrap(), &b_project).unwrap();
    assert_eq!(name_of(&names(&svc, Some(vec![nested_key.clone()])).unwrap(), &nested_key), Some("Nested"));
    assert_eq!(fs::read(&store_path).unwrap(), store_before, "a name read never writes the names store");

    // One unknown but syntactically valid hex key rejects the whole batch
    // before the unreadable names store is touched.
    std::fs::set_permissions(&store_path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let unknown = RepoKey::new(&repo_key(Path::new("/unknown"))).unwrap();
    let error = names(&svc, Some(vec![unknown, nested_key.clone()])).unwrap_err();
    std::fs::set_permissions(&store_path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    // Removing the last discovery association revokes the batch grant while
    // the already-open current session can still display its stored name.
    svc.remove_project(&svc.begin_project_operation().unwrap(), &a_project).unwrap();
    assert_eq!(names(&svc, Some(vec![nested_key.clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
    let after_state = svc.get_repo_state(GetRepoStateRequest {
        request_id: "state".into(), repo_id: opened.repo.repo_id.clone(),
    }).unwrap();
    assert_eq!(after_state.state.name.as_deref(), Some("Nested"));
    assert_eq!(after_state.last_import_at, 42);
    assert!(after_state.pending_import.is_none());

    // A safely revoked blocked root drops all cached leaves and their grants.
    let blocked = TestRepo::empty();
    let blocked_repo = init_repo(&blocked, "leaf");
    let (_, blocked_project) = add_and_scan(&svc, &blocked.root).unwrap();
    let blocked_key = key(&blocked_repo);
    write_names(&data, &[(blocked_key.clone(), Some("Blocked"))]);
    assert_eq!(names(&svc, Some(vec![blocked_key.clone()])).unwrap().names.len(), 1);
    let mut blocked_candidate = ts::candidate(Vec::new());
    blocked_candidate.state = ScanState::Failed;
    blocked_candidate.reason = Some(ScanReason::LinkedWorktree);
    publish_candidate(&svc, &blocked_project, blocked_candidate);
    assert_eq!(names(&svc, Some(vec![blocked_key])).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn repo_names_joint_byte_limits() {
    let data = TestRepo::empty();
    let svc = service(&data);

    let short_root = PathBuf::from("/short-project");
    let short_roots = (0..200).map(|index| short_root.join(format!("repo{index:03}"))).collect::<Vec<_>>();
    let _short_project = publish_leaves(&svc, short_root.clone(), &short_roots);
    let short_keys = short_roots.iter().map(|root| key(root)).collect::<Vec<_>>();
    write_names(&data, &short_keys.iter().map(|key| (key.clone(), Some("Short"))).collect::<Vec<_>>());
    let request = GetRepoNamesRequest { request_id: "short".into(), repo_keys: Some(short_keys.clone()) };
    assert!(serde_json::to_vec(&request).unwrap().len() <= 512 * 1024);
    let lease = svc.begin_project_operation().unwrap();
    let result = svc.get_repo_names(request, &lease).unwrap();
    assert_eq!(result.names.len(), 200);
    assert!(result.bindings.is_empty());
    let mut sorted = short_keys.clone();
    sorted.sort();
    assert_eq!(result.names.iter().map(|name| name.repo_key.clone()).collect::<Vec<_>>(), sorted);
    let reply = Reply { request_id: "short".to_string(), data: result };
    assert!(serde_json::to_vec(&reply).unwrap().len() <= 1024 * 1024);

    // A 201st key is a shape rejection even though every key is valid hex.
    let mut too_many = short_keys;
    too_many.push(RepoKey::new("00").unwrap());
    let lease = svc.begin_project_operation().unwrap();
    assert_eq!(svc.get_repo_names(GetRepoNamesRequest { request_id: "too-many".into(), repo_keys: Some(too_many) }, &lease).unwrap_err().code, ErrorCode::InvalidRequest);

    // 200 keys can still exceed the joint byte bound. This complete canonical
    // request is over 512 KiB, so it is rejected before the names store is read
    // even though every key is a discovered leaf.
    let long_root = PathBuf::from(format!("/{}", "p".repeat(1500)));
    let long_roots = (0..200).map(|index| long_root.join(format!("{}{index:03}", "a".repeat(2500)))).collect::<Vec<_>>();
    let _long_project = publish_leaves(&svc, long_root.clone(), &long_roots);
    let long_keys = long_roots.iter().map(|root| key(root)).collect::<Vec<_>>();
    write_names(&data, &long_keys.iter().map(|key| (key.clone(), Some("Long"))).collect::<Vec<_>>());
    let request = GetRepoNamesRequest { request_id: "long".into(), repo_keys: Some(long_keys) };
    assert!(serde_json::to_vec(&request).unwrap().len() > 512 * 1024);
    let store_path = data.root.join("repo-states.json");
    std::fs::set_permissions(&store_path, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let lease = svc.begin_project_operation().unwrap();
    let error = svc.get_repo_names(request, &lease).unwrap_err();
    std::fs::set_permissions(&store_path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert_eq!(error.code, ErrorCode::OutputLimit, "an oversized request must not fall through to storage");
}
