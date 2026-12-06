mod common;

use common::TestRepo;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::project_tree::test_support::{fail_next, Fault};
use treering_core::project_tree::test_support as store_ts;
use treering_core::service::project_tree_test_support as ts;
use treering_core::service::Service;
use treering_core::types::project_tree::{
    CancelProjectScanRequest, ProjectSnapshot, ProjectStatus, RefreshProjectTreeRequest, ScanReason,
    ScanState,
};
use treering_core::types::{ErrorCode, ObjectFormat};
use std::{
    ffi::OsString,
    fs,
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::PermissionsExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};

const TIMEOUT: Duration = Duration::from_secs(8);

fn env() -> DiscoveryEnv {
    DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }
}

fn fixed_domains() -> Vec<PathBuf> {
    ["/opt/homebrew", "/usr/local", "/usr"].into_iter().map(PathBuf::from).collect()
}

fn wait_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn wait_dead(pid: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let alive = Command::new("/bin/kill")
            .args(["-0", pid])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success();
        if !alive {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn error_code<T>(result: Result<T, treering_core::types::AppError>) -> ErrorCode {
    result.err().expect("expected an error").code
}

#[test]
fn browse_project_lease_cannot_persist_expansion() {
    use treering_core::types::{TreeStateChange, UpdateProjectTreeStateRequest};

    let fixture = Fixture::with_project(TestRepo::empty());
    let path = fixture.data.root.join("private/project-tree.json");
    let before = fs::read(&path).unwrap();
    let browse = Service::new(Runner::new(), env());
    browse.bind_project_tree_paths_read_only(path.clone(), fixture.data.root.join("private/projects.json")).unwrap();
    let lease = browse.begin_project_operation().unwrap();
    let list = browse.list_projects(&lease, None).unwrap();
    assert!(list.list.projects[0].expanded);
    let result = browse.update_project_tree_state(&lease, &UpdateProjectTreeStateRequest {
        request_id: "browse-expand".into(),
        project_id: list.list.projects[0].project_id.clone(),
        change: TreeStateChange::Expanded { expanded: false },
    });
    assert_eq!(fs::read(&path).unwrap(), before, "the browse lease must not replace the writer's file");
    assert_eq!(error_code(result), ErrorCode::PermissionDenied);
    assert!(browse.list_projects(&lease, None).unwrap().list.projects[0].expanded);
}

#[test]
fn browse_scan_honours_the_job_token_without_saving() {
    use treering_core::{exec::CancelToken, git::ReadCancellation};

    let fixture = Fixture::with_project(TestRepo::empty());
    let path = fixture.data.root.join("private/project-tree.json");
    let before = fs::read(&path).unwrap();
    let browse = Service::new(Runner::new(), env());
    browse.bind_project_tree_paths_read_only(path.clone(), fixture.data.root.join("private/projects.json")).unwrap();
    let snapshot = browse.read_only_snapshot(None).unwrap();
    let project_id = &snapshot.list.projects[0].project_id;
    let token = CancelToken::new();
    let cancel = ReadCancellation::from(token.clone());
    token.cancel();
    let snapshot = browse.read_only_scan(project_id, &cancel).unwrap();
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Cancelled);
    assert_eq!(snapshot.list.projects[0].scan.reason, Some(ScanReason::Cancelled));
    assert_eq!(fs::read(path).unwrap(), before);
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn legacy_document(roots: &[PathBuf]) -> Vec<u8> {
    let projects = roots.iter().map(|root| {
        serde_json::json!({ "root": hex(root.as_os_str().as_bytes()) })
    }).collect::<Vec<_>>();
    serde_json::to_vec(&serde_json::json!({ "version": 1, "projects": projects })).unwrap()
}

fn new_document(roots: &[PathBuf]) -> Vec<u8> {
    let projects = roots.iter().map(|root| {
        serde_json::json!({
            "root": hex(root.as_os_str().as_bytes()),
            "alias": null,
            "expanded": false,
            "repositoryOrder": [],
            "hiddenRepositories": [],
        })
    }).collect::<Vec<_>>();
    serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "migration": { "source": "none", "entries": [] },
        "projects": projects,
    })).unwrap()
}

struct Fixture {
    service: Arc<Service>,
    data: TestRepo,
    project: TestRepo,
}

impl Fixture {
    fn with_project(project: TestRepo) -> Self {
        let data = TestRepo::empty();
        let service = Arc::new(Service::new(Runner::new(), env()));
        service.bind_project_tree_paths(
            data.root.join("private/project-tree.json"),
            data.root.join("private/projects.json"),
        ).unwrap();
        service.attach_project_tree_paths(
            data.root.join("private/project-tree.json"),
            data.root.join("private/projects.json"),
        ).unwrap();
        service.bootstrap().unwrap();
        ts::add_project(&service, project.root.clone()).unwrap();
        Self { service, data, project }
    }

    fn project_id(&self) -> String {
        let lease = self.service.begin_project_operation().unwrap();
        let snapshot = self.service.project_snapshot(None, &lease).unwrap();
        snapshot.list.projects.iter().find(|project| project.display_path ==
            treering_core::git::display_bytes(self.project.root.as_os_str().as_bytes()).0
        ).expect("project missing").project_id.clone()
    }

    fn bind_settings(&self) {
        self.service.bind_data_dir(self.data.root.clone()).unwrap();
    }

    fn snapshot(&self, project_id: Option<&str>) -> ProjectSnapshot {
        let lease = self.service.begin_project_operation().unwrap();
        self.service.project_snapshot(project_id, &lease).unwrap()
    }

    fn scan(&self, project_id: &str) -> ProjectSnapshot {
        let view = ts::cache_view(&self.service, project_id).expect("cache");
        let lease = self.service.begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: "scan".into(),
            project_id: project_id.into(),
            expected_generation: view.generation,
        }).unwrap();
        self.service.refresh_project_tree(lease).unwrap()
    }

    fn begin(&self, project_id: &str, request_id: &str) -> treering_core::service::TreeScanLease {
        let view = ts::cache_view(&self.service, project_id).expect("cache");
        self.service.begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: request_id.into(),
            project_id: project_id.into(),
            expected_generation: view.generation,
        }).unwrap()
    }
}

fn init_repo(owner: &TestRepo, relative: &str) -> PathBuf {
    let destination = owner.root.join(relative);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    owner.git(&["init", relative]);
    let canonical = fs::canonicalize(&destination).unwrap();
    assert!(canonical.starts_with(&owner.root));
    canonical
}

fn worktree(main: &TestRepo, owner: &TestRepo, relative: &str) -> PathBuf {
    let destination = owner.root.join(relative);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    main.git(&["worktree", "add", "--detach", destination.to_str().unwrap()]);
    fs::canonicalize(&destination).unwrap()
}

fn service_for_new_file(roots: &[PathBuf]) -> (Arc<Service>, TestRepo) {
    let data = TestRepo::empty();
    fs::write(data.root.join("project-tree.json"), new_document(roots)).unwrap();
    let service = Arc::new(Service::new(Runner::new(), env()));
    service.bind_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    service.attach_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    service.bootstrap().unwrap();
    (service, data)
}

fn project_ids(service: &Service) -> Vec<String> {
    let lease = service.begin_project_operation().unwrap();
    service.project_snapshot(None, &lease).unwrap().list.projects
        .into_iter().map(|project| project.project_id).collect()
}

fn publish(service: &Service, project_id: &str, repositories: Vec<treering_core::project_tree::ScannedRepository>) -> ProjectSnapshot {
    let view = ts::cache_view(service, project_id).expect("cache");
    let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "candidate".into(),
        project_id: project_id.into(),
        expected_generation: view.generation,
    }).unwrap();
    ts::refresh_with_candidate(service, lease, ts::candidate(repositories)).unwrap()
}

#[test]
fn scan_publish_requires_original_generation() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let first = f.scan(&id);
    assert_eq!(first.tree.as_ref().unwrap().repositories.len(), 1);
    let before = f.snapshot(Some(&id));
    let generation = before.list.projects[0].scan.generation;
    let revision = before.list.revision;
    assert!(generation > 0);

    let wrong = f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "wrong".into(),
        project_id: id.clone(),
        expected_generation: generation + 99,
    });
    assert_eq!(error_code(wrong), ErrorCode::StaleRequest);
    let unchanged = f.snapshot(Some(&id));
    assert_eq!(unchanged.list.revision, revision);
    assert_eq!(unchanged.list.projects[0].scan.state, ScanState::Complete);

    let scan_lease = f.begin(&id, "blocked");
    let old_owner = ts::scan_owner(&scan_lease);
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(scan_lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();

    let busy = f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "busy".into(),
        project_id: id.clone(),
        expected_generation: generation + 1,
    });
    assert_eq!(error_code(busy), ErrorCode::Busy);
    assert!(ts::locks_available(&f.service), "scan must not hold the session or tree store lock while waiting");

    let scanning = f.snapshot(Some(&id));
    assert_eq!(scanning.list.projects[0].scan.state, ScanState::Scanning);
    assert_eq!(scanning.list.projects[0].scan.cached_count, 1);
    assert_eq!(scanning.tree.as_ref().unwrap().generation, generation + 1);

    f.service.invalidate();
    let invalidated = f.snapshot(Some(&id));
    assert_eq!(invalidated.list.projects[0].scan.state, ScanState::Unscanned);
    assert_eq!(invalidated.list.projects[0].scan.cached_count, 1);
    assert_eq!(invalidated.list.projects[0].scan.generation, generation + 2);
    assert_eq!(invalidated.tree.as_ref().unwrap().revision, invalidated.list.projects[0].tree_revision);
    let stable = f.snapshot(Some(&id));
    assert_eq!(stable.list.revision, invalidated.list.revision);
    assert_eq!(stable.list.projects[0].tree_revision, invalidated.list.projects[0].tree_revision);

    release_tx.send(()).unwrap();
    assert_eq!(error_code(worker.join().unwrap()), ErrorCode::StaleRequest);
    let after = f.snapshot(Some(&id));
    assert_eq!(after.list.projects[0].scan.state, ScanState::Unscanned);
    assert_eq!(after.list.projects[0].scan.cached_count, 1);

    let new_generation = after.list.projects[0].scan.generation;
    let new_lease = f.begin(&id, "new-owner");
    let new_owner = ts::scan_owner(&new_lease);
    let (started2_tx, started2_rx) = mpsc::channel();
    let (release2_tx, release2_rx) = mpsc::channel();
    let worker2 = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started2_tx.send(()).unwrap();
                    release2_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(new_lease)
        })
    };
    started2_rx.recv_timeout(TIMEOUT).unwrap();
    assert_ne!(old_owner, new_owner);
    ts::old_finally(&f.service, old_owner);
    assert_eq!(error_code(f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "steal".into(),
        project_id: id.clone(),
        expected_generation: new_generation + 1,
    })), ErrorCode::Busy, "the old scan's finish must not clear the new owner");
    release2_tx.send(()).unwrap();
    worker2.join().unwrap().unwrap();

    let remove_lease = f.begin(&id, "remove-during");
    let (started3_tx, started3_rx) = mpsc::channel();
    let (release3_tx, release3_rx) = mpsc::channel();
    let worker3 = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started3_tx.send(()).unwrap();
                    release3_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(remove_lease)
        })
    };
    started3_rx.recv_timeout(TIMEOUT).unwrap();
    let mutation = f.service.begin_project_operation().unwrap();
    f.service.remove_tree_project(&mutation, &id).unwrap();
    assert!(f.snapshot(None).list.projects.is_empty());
    release3_tx.send(()).unwrap();
    assert_eq!(error_code(worker3.join().unwrap()), ErrorCode::StaleRequest, "remove before finish must revoke publication");
    assert!(f.snapshot(None).list.projects.is_empty());
}

#[test]
fn scan_budget_starts_at_admission() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    f.scan(&id);
    ts::set_scan_budget(&f.service, Some(Duration::from_millis(300)));
    let scan_lease = f.begin(&id, "budget");
    let admitted = Instant::now();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(scan_lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();
    while admitted.elapsed() < Duration::from_millis(400) {
        std::thread::sleep(Duration::from_millis(5));
    }
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    let project = &snapshot.list.projects[0];
    assert_eq!(project.scan.state, ScanState::Partial);
    assert_eq!(project.scan.reason, Some(ScanReason::TimeLimit));
    assert_eq!(project.scan.cached_count, 1, "budget expiry must preserve the confirmed cache");
    ts::set_scan_budget(&f.service, None);
}

#[test]
fn partial_never_replaces_confirmed_cache() {
    let project = TestRepo::empty();
    let first_partial = Fixture::with_project(project);
    let first_id = first_partial.project_id();
    let denied = first_partial.project.root.join("0-denied");
    fs::create_dir(&denied).unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    init_repo(&first_partial.project, "a-repo");
    let partial = first_partial.scan(&first_id);
    assert_eq!(partial.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(partial.list.projects[0].scan.cached_count, 0);
    assert!(partial.tree.as_ref().unwrap().repositories.is_empty());
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();

    let empty = TestRepo::empty();
    let empty_fixture = Fixture::with_project(empty);
    let empty_id = empty_fixture.project_id();
    let complete = empty_fixture.scan(&empty_id);
    assert_eq!(complete.list.projects[0].scan.state, ScanState::Complete);
    assert_eq!(complete.list.projects[0].scan.cached_count, 0);
    assert!(complete.tree.as_ref().unwrap().repositories.is_empty());

    let cache_fixture = Fixture::with_project(TestRepo::empty());
    let cache_id = cache_fixture.project_id();
    init_repo(&cache_fixture.project, "a-repo");
    let confirmed = cache_fixture.scan(&cache_id);
    let leaf_id = confirmed.tree.as_ref().unwrap().repositories[0].repository_id.clone();
    assert_eq!(confirmed.list.projects[0].scan.cached_count, 1);

    let denied = cache_fixture.project.root.join("0-denied");
    fs::create_dir(&denied).unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    init_repo(&cache_fixture.project, "z-repo");
    let partial = cache_fixture.scan(&cache_id);
    assert_eq!(partial.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(partial.list.projects[0].scan.cached_count, 1);
    let tree = partial.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 1);
    assert_eq!(tree.repositories[0].repository_id, leaf_id);
    assert_eq!(tree.repositories[0].relative_path, "a-repo");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
    fs::remove_dir(&denied).unwrap();

    let complete = cache_fixture.scan(&cache_id);
    let tree = complete.tree.as_ref().unwrap();
    assert_eq!(complete.list.projects[0].scan.cached_count, 2);
    assert_eq!(tree.repositories[0].repository_id, leaf_id, "live leaf ID must be retained");
    assert_eq!(tree.repositories.iter().map(|node| node.relative_path.as_str()).collect::<Vec<_>>(), vec!["a-repo", "z-repo"]);
    let z_id = tree.repositories[1].repository_id.clone();

    fs::remove_dir_all(cache_fixture.project.root.join("a-repo")).unwrap();
    let complete = cache_fixture.scan(&cache_id);
    let tree = complete.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 1);
    assert_eq!(tree.repositories[0].repository_id, z_id);
    assert_eq!(tree.repositories[0].relative_path, "z-repo");

    let moved = cache_fixture.project.root.with_extension("missing");
    fs::rename(&cache_fixture.project.root, &moved).unwrap();
    let failed = cache_fixture.scan(&cache_id);
    assert_eq!(failed.list.projects[0].scan.state, ScanState::Failed);
    assert_eq!(failed.list.projects[0].scan.reason, Some(ScanReason::RootUnavailable));
    assert_eq!(failed.list.projects[0].scan.cached_count, 1, "an unwalked tree must not lose confirmed leaves");
    fs::rename(&moved, &cache_fixture.project.root).unwrap();

    init_repo(&cache_fixture.project, "c-repo");
    fail_next(Fault::Rename);
    let view = ts::cache_view(&cache_fixture.service, &cache_id).unwrap();
    let lease = cache_fixture.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "order-fail".into(),
        project_id: cache_id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let result = cache_fixture.service.refresh_project_tree(lease);
    assert_eq!(error_code(result), ErrorCode::StorageFailed);
    let after = cache_fixture.snapshot(Some(&cache_id));
    assert_eq!(after.list.projects[0].scan.cached_count, 1, "a failed order save must not adopt candidates");
    assert_eq!(after.tree.as_ref().unwrap().repositories[0].repository_id, z_id);

    let linked_project = TestRepo::empty();
    let linked_fixture = Fixture::with_project(linked_project);
    let linked_id = linked_fixture.project_id();
    init_repo(&linked_fixture.project, "sub/repo");
    let confirmed = linked_fixture.scan(&linked_id);
    assert_eq!(confirmed.list.projects[0].scan.cached_count, 1);
    fs::remove_dir_all(linked_fixture.project.root.join("sub/repo")).unwrap();
    let main = TestRepo::new(ObjectFormat::Sha1);
    main.write(b"file", b"fixture\n");
    main.commit("one");
    worktree(&main, &linked_fixture.project, "sub/repo");
    let denied = linked_fixture.project.root.join("0-denied");
    fs::create_dir(&denied).unwrap();
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
    let partial = linked_fixture.scan(&linked_id);
    assert_eq!(partial.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(partial.list.projects[0].scan.cached_count, 0, "a confirmed linked subtree is revoked even on partial");
    fs::set_permissions(&denied, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn blocked_root_revokes_all_leaves_without_closing_current_graph() {
    let project = TestRepo::empty();
    init_repo(&project, "nested");
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let confirmed = f.scan(&id);
    assert_eq!(confirmed.list.projects[0].scan.cached_count, 1);

    let opened = TestRepo::new(ObjectFormat::Sha1);
    opened.write(b"file", b"fixture\n");
    opened.commit("one");
    let opened_repo = common::add_and_open(&f.service, &opened.root).unwrap();
    let active_before = ts::active_snapshot(&f.service).expect("active repository");

    let main = TestRepo::new(ObjectFormat::Sha1);
    main.write(b"file", b"fixture\n");
    main.commit("one");
    fs::remove_dir_all(&f.project.root).unwrap();
    fs::create_dir(&f.project.root).unwrap();
    main.git(&["worktree", "add", "--detach", f.project.root.to_str().unwrap()]);
    let blocked = f.scan(&id);
    assert_eq!(blocked.list.projects[0].status, ProjectStatus::Blocked);
    assert_eq!(blocked.list.projects[0].scan.state, ScanState::Failed);
    assert_eq!(blocked.list.projects[0].scan.reason, Some(ScanReason::LinkedWorktree));
    assert_eq!(blocked.list.projects[0].scan.cached_count, 0);
    assert!(blocked.tree.as_ref().unwrap().repositories.is_empty());
    let active_after = ts::active_snapshot(&f.service).expect("active repository");
    assert_eq!(active_after.0, active_before.0);
    assert_eq!(active_after.1, active_before.1);
    assert_eq!(active_after.2, active_before.2);
    assert_eq!(active_after.1.as_deref(), Some(opened_repo.repo_id.as_str()));
}

#[test]
fn tree_cache_and_snapshot_joint_limits() {
    let short = |index: usize| PathBuf::from(format!("/synthetic/project-{index}"));
    let roots = (0..11).map(short).collect::<Vec<_>>();
    let (service, _data) = service_for_new_file(&roots);
    let ids = project_ids(&service);
    let repository = |project: usize, index: usize| {
        ts::repository(
            PathBuf::from(format!("/synthetic/project-{project}/repo-{index}")),
            format!("repo-{index}"),
            false,
        )
    };
    for project in 0..10 {
        let snapshot = publish(&service, &ids[project], (0..1000).map(|index| repository(project, index)).collect());
        assert_eq!(snapshot.list.projects[project].scan.state, ScanState::Complete);
        assert_eq!(snapshot.list.projects[project].scan.cached_count, 1000);
    }
    let full = {
        let lease = service.begin_project_operation().unwrap();
        service.project_snapshot(None, &lease).unwrap()
    };
    assert_eq!(full.list.projects.iter().map(|project| project.scan.cached_count).sum::<u64>(), 10_000);
    let stable = {
        let lease = service.begin_project_operation().unwrap();
        service.project_snapshot(None, &lease).unwrap()
    };
    assert_eq!(stable.list.revision, full.list.revision, "reading a snapshot is not a change");
    let overflow = publish(&service, &ids[10], vec![repository(10, 0)]);
    assert_eq!(overflow.list.projects[10].scan.state, ScanState::Partial);
    assert_eq!(overflow.list.projects[10].scan.reason, Some(ScanReason::CacheLimit));
    assert_eq!(overflow.list.projects[10].scan.cached_count, 0);
    for project in &overflow.list.projects[..10] {
        assert_eq!(project.scan.cached_count, 1000, "another project must not be evicted");
    }

    publish(&service, &ids[0], (0..999).map(|index| repository(0, index)).collect());
    publish(&service, &ids[10], vec![repository(10, 0)]);
    let before = fs::read(_data.root.join("project-tree.json")).unwrap();
    let mut candidate = ts::candidate((1..999).map(|index| repository(0, index))
        .chain([repository(0, 1000), repository(0, 1001)]).collect());
    candidate.pruned.push(treering_core::project_tree::ScanPruned {
        path: PathBuf::from("/synthetic/project-0/repo-0"),
        reason: ScanReason::LinkedWorktree,
    });
    let view = ts::cache_view(&service, &ids[0]).unwrap();
    let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "cache-limit-revoke".into(),
        project_id: ids[0].clone(),
        expected_generation: view.generation,
    }).unwrap();
    let partial = ts::refresh_with_candidate(&service, lease, candidate).unwrap();
    assert_eq!(partial.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(partial.list.projects[0].scan.reason, Some(ScanReason::CacheLimit));
    assert_eq!(partial.list.projects[0].scan.cached_count, 998, "preflight partial must retain confirmed revocation");
    let leaves = &partial.tree.as_ref().unwrap().repositories;
    assert!(!leaves.iter().any(|leaf| matches!(leaf.relative_path.as_str(), "repo-0" | "repo-1000" | "repo-1001")));
    assert_eq!(fs::read(_data.root.join("project-tree.json")).unwrap(), before);

    let one_root = vec![PathBuf::from("/synthetic/one")];
    let (one, _data) = service_for_new_file(&one_root);
    let one_id = project_ids(&one)[0].clone();
    let too_many = publish(&one, &one_id, (0..1001).map(|index| {
        ts::repository(PathBuf::from(format!("/synthetic/one/repo-{index}")), format!("repo-{index}"), false)
    }).collect());
    assert_eq!(too_many.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(too_many.list.projects[0].scan.reason, Some(ScanReason::RepositoryLimit));

    let candidate_root = vec![PathBuf::from("/synthetic/candidate")];
    let (candidate_service, _data) = service_for_new_file(&candidate_root);
    let candidate_id = project_ids(&candidate_service)[0].clone();
    let candidate_repositories = (0..1000).map(|index| {
        let mut suffix = vec![0xFE; 4095];
        suffix[..8].copy_from_slice(format!("{index:08x}").as_bytes());
        let root = PathBuf::from(OsString::from_vec([b"/synthetic/candidate/".as_slice(), &suffix].concat()));
        let git_dir = PathBuf::from(OsString::from_vec([b"/synthetic/candidate/".as_slice(), &vec![0xFD; 4095]].concat()));
        let common_dir = PathBuf::from(OsString::from_vec([b"/synthetic/candidate/".as_slice(), &vec![0xFC; 4095]].concat()));
        let relative = PathBuf::from(OsString::from_vec(vec![0xFB; 4096]));
        ts::repository_with_metadata(root, git_dir, common_dir, relative, false)
    }).collect();
    let candidate_overflow = publish(&candidate_service, &candidate_id, candidate_repositories);
    assert_eq!(candidate_overflow.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(candidate_overflow.list.projects[0].scan.reason, Some(ScanReason::ByteLimit));
    assert_eq!(candidate_overflow.list.projects[0].scan.cached_count, 0);

    let tree_root = vec![PathBuf::from("/synthetic/tree")];
    let (tree_service, _data) = service_for_new_file(&tree_root);
    let tree_id = project_ids(&tree_service)[0].clone();
    let tree_repositories = (0..1000).map(|index| {
        let mut name = vec![0xFA; 512];
        name[..8].copy_from_slice(format!("{index:08x}").as_bytes());
        let root = PathBuf::from(OsString::from_vec([b"/synthetic/tree/".as_slice(), &name].concat()));
        let relative = PathBuf::from(OsString::from_vec(vec![0xF9; 4096]));
        ts::repository(root, relative, false)
    }).collect();
    let tree_overflow = publish(&tree_service, &tree_id, tree_repositories);
    assert_eq!(tree_overflow.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(tree_overflow.list.projects[0].scan.reason, Some(ScanReason::ByteLimit));
    assert_eq!(tree_overflow.list.projects[0].scan.cached_count, 0);

    let cache_roots = (0..8).map(|index| PathBuf::from(format!("/synthetic/cache-{index}"))).collect::<Vec<_>>();
    let (cache_service, _data) = service_for_new_file(&cache_roots);
    let cache_ids = project_ids(&cache_service);
    for project in 0..7 {
        let repositories = (0..1000).map(|index| {
            let git_dir = PathBuf::from(OsString::from_vec([b"/synthetic/meta/".as_slice(), &vec![0xE0 + project as u8; 4080]].concat()));
            let common_dir = PathBuf::from(OsString::from_vec([b"/synthetic/meta/".as_slice(), &vec![0xD0 + project as u8; 4080]].concat()));
            ts::repository_with_metadata(
                PathBuf::from(format!("/synthetic/cache-{project}/repo-{index}")),
                git_dir,
                common_dir,
                format!("repo{}", "r".repeat(696)),
                false,
            )
        }).collect();
        let snapshot = publish(&cache_service, &cache_ids[project], repositories);
        assert_eq!(snapshot.list.projects[project].scan.cached_count, 1000);
    }
    assert!(ts::cache_bytes(&cache_service) <= 64 * 1024 * 1024);
    let cache_overflow_repositories = (0..1000).map(|index| {
        ts::repository_with_metadata(
            PathBuf::from(format!("/synthetic/cache-7/repo-{index}")),
            PathBuf::from(OsString::from_vec([b"/synthetic/meta/".as_slice(), &vec![0xE7; 4080]].concat())),
            PathBuf::from(OsString::from_vec([b"/synthetic/meta/".as_slice(), &vec![0xD7; 4080]].concat())),
            format!("repo{}", "r".repeat(696)),
            false,
        )
    }).collect();
    let cache_overflow = publish(&cache_service, &cache_ids[7], cache_overflow_repositories);
    assert_eq!(cache_overflow.list.projects[7].scan.state, ScanState::Partial);
    assert_eq!(cache_overflow.list.projects[7].scan.reason, Some(ScanReason::ByteLimit));
    assert_eq!(cache_overflow.list.projects[7].scan.cached_count, 0);
    for project in &cache_overflow.list.projects[..7] {
        assert_eq!(project.scan.cached_count, 1000);
    }

    let long_roots = (0..200).map(|index| {
        let mut parent = vec![0xF8; 3070];
        parent[..8].copy_from_slice(format!("{index:08x}").as_bytes());
        let name = vec![0xF8; 1024];
        PathBuf::from(OsString::from_vec([b"/".as_slice(), &parent, b"/".as_slice(), &name].concat()))
    }).collect::<Vec<_>>();
    let (list_service, _data) = service_for_new_file(&long_roots);
    let list = {
        let lease = list_service.begin_project_operation().unwrap();
        list_service.project_snapshot(None, &lease).unwrap()
    };
    assert_eq!(list.list.projects.len(), 200);
    assert!(serde_json::to_vec(&list.list).unwrap().len() <= 8 * 1024 * 1024);
    let byte_snapshot = {
        let lease = list_service.begin_project_operation().unwrap();
        list_service.project_snapshot(None, &lease).unwrap()
    };
    assert!(serde_json::to_vec(&byte_snapshot).unwrap().len() <= 32 * 1024 * 1024);
}

#[test]
fn cancel_ack_does_not_release_scan() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let confirmed = f.scan(&id);
    let leaf = confirmed.tree.as_ref().unwrap().repositories[0].repository_id.clone();
    let generation = confirmed.list.projects[0].scan.generation;

    let scan_lease = f.begin(&id, "cancel-me");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(scan_lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();

    let wrong = |project_id: &str, scan_request_id: &str, generation: u64| CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: project_id.into(),
        scan_request_id: scan_request_id.into(),
        generation,
    };
    assert!(!f.service.cancel_project_scan(wrong("other", "cancel-me", generation + 1)).unwrap().cancelled);
    assert!(!f.service.cancel_project_scan(wrong(&id, "other", generation + 1)).unwrap().cancelled);
    assert!(!f.service.cancel_project_scan(wrong(&id, "cancel-me", generation + 99)).unwrap().cancelled);
    assert!(f.service.cancel_project_scan(wrong(&id, "cancel-me", generation + 1)).unwrap().cancelled);
    assert_eq!(error_code(f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "while-cancelled".into(),
        project_id: id.clone(),
        expected_generation: generation + 1,
    })), ErrorCode::Busy, "cancel acknowledgement must not release the active scan slot");
    assert_eq!(ts::cache_view(&f.service, &id).unwrap().cached_count, 1);
    release_tx.send(()).unwrap();
    let cancelled = worker.join().unwrap().unwrap();
    assert_eq!(cancelled.list.projects[0].scan.state, ScanState::Cancelled);
    assert_eq!(cancelled.list.projects[0].scan.reason, Some(ScanReason::Cancelled));
    assert_eq!(cancelled.list.projects[0].scan.cached_count, 1);
    assert_eq!(cancelled.tree.as_ref().unwrap().repositories[0].repository_id, leaf);
    let refreshed = f.scan(&id);
    assert_eq!(refreshed.list.projects[0].scan.state, ScanState::Complete);

    let before_invalidate = ts::cache_view(&f.service, &id).unwrap();
    let scan_lease = f.begin(&id, "invalidated");
    let (started2_tx, started2_rx) = mpsc::channel();
    let (release2_tx, release2_rx) = mpsc::channel();
    let worker2 = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started2_tx.send(()).unwrap();
                    release2_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(scan_lease)
        })
    };
    started2_rx.recv_timeout(TIMEOUT).unwrap();
    f.service.invalidate();
    assert!(!f.service.cancel_project_scan(wrong(&id, "invalidated", before_invalidate.generation + 1)).unwrap().cancelled);
    release2_tx.send(()).unwrap();
    assert_eq!(error_code(worker2.join().unwrap()), ErrorCode::StaleRequest);
    let after = f.snapshot(Some(&id));
    assert_eq!(after.list.projects[0].scan.state, ScanState::Unscanned);
    assert_eq!(after.list.projects[0].scan.cached_count, 1);
    assert_ne!(after.list.projects[0].scan.state, ScanState::Cancelled);

    let scan_lease = f.begin(&id, "publish-lock");
    let (started3_tx, started3_rx) = mpsc::channel();
    let (release3_tx, release3_rx) = mpsc::channel();
    let worker3 = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::PublishLocked {
                    started3_tx.send(()).unwrap();
                    release3_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(scan_lease)
        })
    };
    started3_rx.recv_timeout(TIMEOUT).unwrap();
    assert!(ts::scan_active(&f.service, &id, "publish-lock"));
    let cancel_service = f.service.clone();
    let cancel_id = id.clone();
    let cancel_generation = after.list.projects[0].scan.generation + 1;
    let (cancel_tx, cancel_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let result = cancel_service.cancel_project_scan(wrong(&cancel_id, "publish-lock", cancel_generation));
        cancel_tx.send(result).unwrap();
    });
    let late_cancel = cancel_rx.recv_timeout(Duration::from_secs(2)).expect("late cancel must not wait for the store lock").unwrap();
    assert!(!late_cancel.cancelled, "publication has started, so a late cancel must be refused");
    assert!(ts::scan_active(&f.service, &id, "publish-lock"), "a refused cancel must not release the scan slot");
    release3_tx.send(()).unwrap();
    let completed = worker3.join().unwrap().unwrap();
    assert_eq!(completed.list.projects[0].scan.state, ScanState::Complete);
    assert_eq!(completed.list.projects[0].scan.cached_count, 1);
    assert!(!ts::scan_active(&f.service, &id, "publish-lock"));
}

#[test]
fn accepted_cancel_preserves_cached_tree() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    project.write(b"file", b"fixture\n");
    project.commit("one");
    init_repo(&project, "nested");
    project.git(&["init", "--bare", "bare"]);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let confirmed = f.scan(&id);
    assert_eq!(confirmed.list.projects[0].scan.state, ScanState::Complete);
    let tree = confirmed.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 2);
    assert_eq!(tree.warnings[0].code, "treeScanBareRepository");
    let order = tree.repositories.iter().rev().map(|leaf| leaf.repository_id.clone()).collect::<Vec<_>>();
    let operation = f.service.begin_project_operation().unwrap();
    f.service.reorder_projects(&operation, Some(&id), &order).unwrap();
    let open = f.service.begin_open(&id, &common::root_leaf(&confirmed)).unwrap();
    f.service.open_project(&open).unwrap();
    let active_before = ts::active_snapshot(&f.service).unwrap();
    let document_path = f.data.root.join("private/project-tree.json");
    let document_before = fs::read(&document_path).unwrap();

    fs::remove_dir_all(f.project.root.join("bare")).unwrap();
    init_repo(&f.project, "new-leaf");
    let lease = f.begin(&id, "cancel-cached-tree");
    let scanning = f.snapshot(Some(&id));
    let mut expected_project = scanning.list.projects[0].clone();
    let request = CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id,
        scan_request_id: "cancel-cached-tree".into(),
        generation: expected_project.scan.generation,
    };
    let service = f.service.clone();
    let _cancel = ts::install(move |stage| {
        if stage == ts::Stage::BeforePublish {
            assert!(service.cancel_project_scan(request.clone()).unwrap().cancelled);
        }
    });
    let _no_write = store_ts::install(|stage, _| assert_ne!(stage, store_ts::Stage::Write));
    let cancelled = f.service.refresh_project_tree(lease).unwrap();

    expected_project.scan.state = ScanState::Cancelled;
    expected_project.scan.reason = Some(ScanReason::Cancelled);
    assert_eq!(cancelled.tree, scanning.tree, "cancel must not change the cached tree");
    assert_eq!(cancelled.list.projects[0], expected_project);
    assert_eq!(cancelled.list.revision, scanning.list.revision + 1);
    assert_eq!(cancelled.list.active_project_ids, scanning.list.active_project_ids);
    assert_eq!(ts::active_snapshot(&f.service).unwrap(), active_before);
    assert_eq!(fs::read(document_path).unwrap(), document_before);
}

#[test]
fn cancel_acceptance_and_publication_start_are_mutually_exclusive() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let confirmed = f.scan(&id);
    let old_leaves = confirmed.tree.as_ref().unwrap().repositories.clone();
    let document_path = f.data.root.join("private/project-tree.json");
    let document_before = fs::read(&document_path).unwrap();
    init_repo(&f.project, "late-added");

    // Before the barrier: the cancel is accepted and the candidate must not be
    // published; the confirmed cache and the persisted order stay untouched.
    let lease = f.begin(&id, "cancel-before-publish");
    let generation = ts::cache_view(&f.service, &id).unwrap().generation;
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::BeforePublish {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(lease)
        })
    };
    entered_rx.recv_timeout(TIMEOUT).unwrap();
    let accepted = f.service.cancel_project_scan(CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id.clone(),
        scan_request_id: "cancel-before-publish".into(),
        generation,
    }).unwrap();
    assert!(accepted.cancelled);
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Cancelled);
    assert_eq!(snapshot.list.projects[0].scan.reason, Some(ScanReason::Cancelled));
    assert_eq!(snapshot.tree.as_ref().unwrap().repositories, old_leaves);
    assert_eq!(fs::read(&document_path).unwrap(), document_before);
    assert!(!ts::scan_active(&f.service, &id, "cancel-before-publish"));

    // After the barrier, pause inside the durable store save. The cancel must
    // be refused while the owner is still held; releasing it publishes the
    // complete candidate and only then frees the slot.
    let lease = f.begin(&id, "late-cancel");
    let generation = ts::cache_view(&f.service, &id).unwrap().generation;
    let (write_tx, write_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let mut paused = false;
            let _hook = store_ts::install(move |stage, _| {
                if stage == store_ts::Stage::Write && !paused {
                    paused = true;
                    write_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(lease)
        })
    };
    write_rx.recv_timeout(TIMEOUT).unwrap();
    assert!(ts::scan_active(&f.service, &id, "late-cancel"));
    let late = f.service.cancel_project_scan(CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id.clone(),
        scan_request_id: "late-cancel".into(),
        generation,
    }).unwrap();
    assert!(!late.cancelled, "publication has started, so this cancel must be refused");
    assert!(ts::scan_active(&f.service, &id, "late-cancel"), "a refused cancel must keep the scan slot owned");
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert!(!ts::scan_active(&f.service, &id, "late-cancel"));
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Complete);
    let tree = snapshot.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 2);
    assert!(tree.repositories.iter().any(|repository| repository.relative_path == "late-added"));
    assert_ne!(fs::read(&document_path).unwrap(), document_before);
    assert!(!f.service.cancel_project_scan(CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id.clone(),
        scan_request_id: "late-cancel".into(),
        generation,
    }).unwrap().cancelled);

    // After the cache publication but before the worker settles, a cancel is
    // still refused and the slot remains owned until the guard drops.
    init_repo(&f.project, "published-added");
    let lease = f.begin(&id, "after-cache-publication");
    let generation = ts::cache_view(&f.service, &id).unwrap().generation;
    let (applied_tx, applied_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::PublishApplied {
                    applied_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(lease)
        })
    };
    applied_rx.recv_timeout(TIMEOUT).unwrap();
    assert_eq!(ts::cache_view(&f.service, &id).unwrap().state, ScanState::Complete);
    assert_eq!(ts::cache_view(&f.service, &id).unwrap().cached_count, 3);
    assert!(ts::scan_active(&f.service, &id, "after-cache-publication"));
    let late = f.service.cancel_project_scan(CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id.clone(),
        scan_request_id: "after-cache-publication".into(),
        generation,
    }).unwrap();
    assert!(!late.cancelled, "the published candidate must not be retroactively cancelled");
    assert_eq!(error_code(f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "still-busy".into(),
        project_id: id.clone(),
        expected_generation: generation + 1,
    })), ErrorCode::Busy, "the publishing worker still owns the scan slot");
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert!(!ts::scan_active(&f.service, &id, "after-cache-publication"));
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Complete);
    assert_eq!(snapshot.tree.as_ref().unwrap().repositories.len(), 3);
}

#[test]
fn repository_order_survives_restart_with_empty_cache() {
    let project = TestRepo::empty();
    let f = Fixture::with_project(project);
    let id = f.project_id();
    init_repo(&f.project, "a-repo");
    init_repo(&f.project, "z-repo");
    let confirmed = f.scan(&id);
    let tree = confirmed.tree.as_ref().unwrap();
    assert_eq!(
        tree.repositories.iter().map(|repository| repository.relative_path.as_str()).collect::<Vec<_>>(),
        vec!["a-repo", "z-repo"]
    );
    let keys = tree.repositories.iter().map(|repository| repository.repo_key.clone()).collect::<Vec<_>>();
    ts::reorder_repositories(&f.service, &id, &[keys[1].clone(), keys[0].clone()]).unwrap();

    let Fixture { service, data, project } = f;
    drop(service);
    assert!(project.root.join("a-repo/.git").is_dir());
    let new_path = data.root.join("private/project-tree.json");
    let legacy_path = data.root.join("private/projects.json");
    let reopened = Arc::new(Service::new(Runner::new(), env()));
    reopened.bind_project_tree_paths(new_path.clone(), legacy_path.clone()).unwrap();
    reopened.attach_project_tree_paths(new_path.clone(), legacy_path).unwrap();
    reopened.bootstrap().unwrap();
    let lease = reopened.begin_project_operation().unwrap();
    let listed = reopened.project_snapshot(None, &lease).unwrap();
    assert_eq!(listed.list.projects.len(), 1);
    let reopened_id = listed.list.projects[0].project_id.clone();
    let view = ts::cache_view(&reopened, &reopened_id).unwrap();
    assert_eq!(view.cached_count, 0, "a restart must not restore scan results from cache");
    let scan_lease = reopened.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "restart-order".into(),
        project_id: reopened_id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let scanned = reopened.refresh_project_tree(scan_lease).unwrap();
    assert_eq!(
        scanned.tree.as_ref().unwrap().repositories.iter()
            .map(|repository| repository.relative_path.as_str()).collect::<Vec<_>>(),
        vec!["z-repo", "a-repo"],
        "the persisted repositoryOrder must survive a cache-empty restart"
    );
    let document: serde_json::Value = serde_json::from_slice(&fs::read(&new_path).unwrap()).unwrap();
    let order = document["projects"][0]["repositoryOrder"].as_array().unwrap()
        .iter().map(|value| value.as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(order, vec![keys[1].as_str().to_owned(), keys[0].as_str().to_owned()]);
}

#[test]
fn expired_budget_at_publish_admission_keeps_cache_and_order() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let confirmed = f.scan(&id);
    assert_eq!(confirmed.list.projects[0].scan.cached_count, 1);
    let old_key = confirmed.tree.as_ref().unwrap().repositories[0].repo_key.clone();
    let document_path = f.data.root.join("private/project-tree.json");
    init_repo(&f.project, "z-repo");
    ts::set_scan_budget(&f.service, Some(Duration::from_secs(1)));
    let lease = f.begin(&id, "expired-at-publish");
    let (before_tx, before_rx) = mpsc::channel();
    let (release_before_tx, release_before_rx) = mpsc::channel();
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_locked_tx, release_locked_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| match stage {
                ts::Stage::BeforePublish => {
                    before_tx.send(()).unwrap();
                    release_before_rx.recv().unwrap();
                }
                ts::Stage::PublishLocked => {
                    locked_tx.send(()).unwrap();
                    release_locked_rx.recv().unwrap();
                }
                _ => {}
            });
            service.refresh_project_tree(lease)
        })
    };
    before_rx.recv_timeout(TIMEOUT).unwrap();
    let traversal_commit_free = ts::commit_available(&f.service);
    std::thread::sleep(Duration::from_millis(1_200));
    release_before_tx.send(()).unwrap();
    locked_rx.recv_timeout(TIMEOUT).unwrap();
    let admission_commit_free = ts::commit_available(&f.service);
    release_locked_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert!(traversal_commit_free, "Git/FS traversal must not hold the coordination lock");
    assert!(!admission_commit_free, "publish admission must hold the coordination lock");
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Partial);
    assert_eq!(snapshot.list.projects[0].scan.reason, Some(ScanReason::TimeLimit));
    assert_eq!(snapshot.list.projects[0].scan.cached_count, 1, "an expired publish must keep the confirmed cache");
    let tree = snapshot.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 1);
    assert_eq!(tree.repositories[0].repo_key, old_key);
    let document: serde_json::Value = serde_json::from_slice(&fs::read(&document_path).unwrap()).unwrap();
    let order = document["projects"][0]["repositoryOrder"].as_array().unwrap()
        .iter().map(|value| value.as_str().unwrap().to_owned()).collect::<Vec<_>>();
    assert_eq!(order, vec![old_key.as_str().to_owned()], "an expired partial must not save the new repository order");
    ts::set_scan_budget(&f.service, None);
}

#[test]
fn late_scan_downgrades_preserve_linked_revocation_and_cancel_semantics() {
    const PROBE: &str = "PROJECT_TREE_LATE_DOWNGRADE_PROBE";
    if std::env::var_os(PROBE).is_none() {
        let home = TestRepo::empty();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "late_scan_downgrades_preserve_linked_revocation_and_cancel_semantics", "--nocapture"])
            .env(PROBE, "1")
            .env("HOME", &home.root)
            .output().unwrap();
        assert!(output.status.success(), "isolated late-downgrade probe failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    let mut failures = Vec::new();
    // Cancellation is only accepted before the publish barrier. A cancel after
    // publication starts is refused (covered separately), so exercise the
    // downgrade paths here without asserting that late cancellation succeeds.
    for (stage, cancelled) in [
        (ts::Stage::BeforePublish, false),
        (ts::Stage::BeforePublish, true),
        (ts::Stage::PublishLocked, false),
    ] {
        let f = Fixture::with_project(TestRepo::empty());
        let id = f.project_id();
        init_repo(&f.project, "a-linked");
        init_repo(&f.project, "a-linked/nested");
        init_repo(&f.project, "b-keep");
        let confirmed = f.scan(&id);
        let old_leaves = confirmed.tree.as_ref().unwrap().repositories.clone();
        assert_eq!(old_leaves.len(), 3);
        let document_path = f.data.root.join("private/project-tree.json");
        let before = fs::read(&document_path).unwrap();
        fs::remove_dir_all(f.project.root.join("a-linked")).unwrap();
        let main = TestRepo::new(ObjectFormat::Sha1);
        main.write(b"file", b"fixture\n");
        main.commit("one");
        worktree(&main, &f.project, "a-linked");
        init_repo(&f.project, "z-new");

        let budget = Duration::from_secs(2);
        ts::set_scan_budget(&f.service, Some(budget));
        let admitted = Instant::now();
        let lease = f.begin(&id, "late-downgrade");
        let generation = ts::cache_view(&f.service, &id).unwrap().generation;
        let service = f.service.clone();
        let project_id = id.clone();
        let hook = ts::install(move |reached| {
            if reached == ts::Stage::BeforePublish {
                assert!(admitted.elapsed() < budget, "traversal must finish before the injected expiry");
            }
            if reached == stage {
                if cancelled {
                    assert!(service.cancel_project_scan(CancelProjectScanRequest {
                        request_id: "cancel-late".into(),
                        project_id: project_id.clone(),
                        scan_request_id: "late-downgrade".into(),
                        generation,
                    }).unwrap().cancelled);
                } else {
                    std::thread::sleep(budget.saturating_sub(admitted.elapsed()) + Duration::from_millis(50));
                }
            }
        });
        let snapshot = f.service.refresh_project_tree(lease).unwrap();
        drop(hook);
        let scan = &snapshot.list.projects[0].scan;
        let tree = snapshot.tree.as_ref().unwrap();
        assert_eq!(fs::read(&document_path).unwrap(), before, "a downgrade must not save candidate order");
        assert_eq!(scan.generation, generation);
        assert_eq!(tree.repositories.len() as u64, scan.cached_count);
        assert!(tree.warnings.len() <= 32);
        assert!(tree.warnings.iter().all(|warning| warning.message.len() <= 4096));
        if cancelled {
            assert_eq!(scan.state, ScanState::Cancelled);
            assert_eq!(scan.reason, Some(ScanReason::Cancelled));
            assert_eq!(tree.repositories, old_leaves, "explicit cancellation preserves the original cache");
        } else {
            assert_eq!(scan.state, ScanState::Partial);
            assert_eq!(scan.reason, Some(ScanReason::TimeLimit));
            assert!(tree.warnings.iter().any(|warning| warning.code == "treeScanTimeLimit"));
            let expected = old_leaves.iter().filter(|leaf| leaf.relative_path == "b-keep").cloned().collect::<Vec<_>>();
            if tree.repositories != expected {
                failures.push(format!("{stage:?}: cached_count={}, leaves={:?}", scan.cached_count,
                    tree.repositories.iter().map(|leaf| &leaf.relative_path).collect::<Vec<_>>()));
            }
        }
    }
    assert!(failures.is_empty(), "expired partial retained confirmed linked subtrees: {failures:?}");
}

#[test]
fn remove_before_rename_failure_keeps_live_scan_owner_and_cache() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let lease = f.begin(&id, "remove-precommit");
    let generation = ts::cache_view(&f.service, &id).unwrap().generation;
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();
    let mutation = f.service.begin_project_operation().unwrap();
    fail_next(Fault::Rename);
    let error = f.service.remove_tree_project(&mutation, &id).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert_eq!(ts::cache_view(&f.service, &id).unwrap().state, ScanState::Scanning);
    assert_eq!(error_code(f.service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "still-owned".into(),
        project_id: id.clone(),
        expected_generation: generation,
    })), ErrorCode::Busy, "a pre-commit remove failure must not release the real scan owner");
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Complete);
    assert_eq!(snapshot.list.projects[0].scan.cached_count, 1);
}

#[test]
fn remove_after_rename_failure_adopts_committed_deletion_and_revokes_scan() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    let f = Fixture::with_project(project);
    let id = f.project_id();
    let lease = f.begin(&id, "remove-postcommit");
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = f.service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::ScanStarted {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.refresh_project_tree(lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();
    let private = f.data.root.join("private");
    let moved = f.data.root.join("moved-private");
    let hook_private = private.clone();
    let hook_moved = moved.clone();
    let _hook = store_ts::install(move |stage, _| {
        if stage == store_ts::Stage::Saved {
            fs::rename(&hook_private, &hook_moved).unwrap();
            fs::create_dir(&hook_private).unwrap();
        }
    });
    let mutation = f.service.begin_project_operation().unwrap();
    let error = f.service.remove_tree_project(&mutation, &id).unwrap_err();
    drop(_hook);
    let cache_absent = ts::cache_view(&f.service, &id).is_none();
    fs::remove_dir(&private).unwrap();
    fs::rename(&moved, &private).unwrap();
    let snapshot = f.snapshot(None);
    release_tx.send(()).unwrap();
    let worker_result = worker.join().unwrap();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert!(error.message.contains("已提交"), "{}", error.message);
    assert!(cache_absent, "the cache must adopt a committed deletion");
    assert!(snapshot.list.projects.is_empty(), "a committed deletion must not be resurrected from cache");
    assert_eq!(error_code(worker_result), ErrorCode::StaleRequest);
}

#[test]
fn cancelled_discovery_reaps_version_child_and_skips_later_candidates() {
    let helper = TestRepo::empty();
    let first_pid = helper.root.join("first.pid");
    let first_started = helper.root.join("first.started");
    let second_pid = helper.root.join("second.pid");
    let second_started = helper.root.join("second.started");
    let script = |pid: &Path, started: &Path| {
        format!(
            "#!/bin/sh\necho $$ > \"{}\"\ntouch \"{}\"\nwhile :; do :; done\n",
            pid.display(),
            started.display()
        )
    };
    let first = helper.executable(b"first/git", script(&first_pid, &first_started).as_bytes());
    let second = helper.executable(b"second/git", script(&second_pid, &second_started).as_bytes());
    let path = std::env::join_paths([first.parent().unwrap(), second.parent().unwrap()]).unwrap();
    let data = TestRepo::empty();
    let runner = Runner::new();
    let service = Arc::new(Service::new(runner.clone(), DiscoveryEnv { path: Some(path), excluded: fixed_domains() }));
    service.bind_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    service.attach_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    let real = treering_core::git::discover_git(
        &Runner::new(),
        &DiscoveryEnv { path: None, excluded: vec![] },
        &treering_core::git::Budget::rpc(),
    ).unwrap();
    ts::seed_git(&service, real);
    let project = TestRepo::new(ObjectFormat::Sha1);
    let id = ts::add_project(&service, project.root.clone()).unwrap();
    let view = ts::cache_view(&service, &id).unwrap();
    let request_id = "cancel-discovery";
    let lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: request_id.into(),
        project_id: id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let generation = ts::cache_view(&service, &id).unwrap().generation;
    let worker = {
        let service = service.clone();
        std::thread::spawn(move || service.refresh_project_tree(lease))
    };
    wait_file(&first_started, TIMEOUT);
    let cancelled = service.cancel_project_scan(CancelProjectScanRequest {
        request_id: "cancel".into(),
        project_id: id.clone(),
        scan_request_id: request_id.into(),
        generation,
    }).unwrap();
    assert!(cancelled.cancelled);
    let pid = fs::read_to_string(&first_pid).unwrap().trim().to_owned();
    let killed_quickly = wait_dead(&pid, Duration::from_secs(2));
    let snapshot = worker.join().unwrap().unwrap();
    assert!(killed_quickly, "a cancelled discovery must reap its --version child instead of running to timeout");
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Cancelled);
    assert!(!second_started.exists(), "discovery continued to a later candidate after cancellation");
    runner.test_spawn_read(Path::new("/usr/bin/true"), Duration::from_secs(1)).unwrap();
}

#[test]
fn discovery_never_probes_git_in_nested_ancestor_domain() {
    let ancestor = TestRepo::empty();
    ancestor.git(&["init"]);
    ancestor.git(&["init", "project"]);
    let project = ancestor.root.join("project");
    let sentinel = ancestor.root.join("ancestor-git-ran");
    let real = common::git_binary();
    let wrapper = ancestor.executable(
        b"tools/git",
        format!("#!/bin/sh\ntouch \"{}\"\nexec \"{}\" \"$@\"\n", sentinel.display(), real.display()).as_bytes(),
    );
    let data = TestRepo::empty();
    fs::write(data.root.join("projects.json"), legacy_document(&[project.clone()])).unwrap();
    let service = Service::new(
        Runner::new(),
        DiscoveryEnv { path: Some(wrapper.parent().unwrap().as_os_str().to_os_string()), excluded: fixed_domains() },
    );
    service.bind_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    service.attach_project_tree_paths(
        data.root.join("project-tree.json"),
        data.root.join("projects.json"),
    ).unwrap();
    assert!(!sentinel.exists(), "migration discovery probed Git from a nested ancestor marker domain");
    let lease = service.begin_project_operation().unwrap();
    let snapshot = service.project_snapshot(None, &lease).unwrap();
    assert_eq!(snapshot.list.projects.len(), 1);
    assert_eq!(snapshot.list.migration.entries.len(), 1);
    assert_eq!(
        snapshot.list.migration.entries[0].reason,
        Some(treering_core::types::project_tree::MigrationReason::Unverified)
    );
    let real = treering_core::git::discover_git(
        &Runner::new(),
        &DiscoveryEnv { path: None, excluded: vec![] },
        &treering_core::git::Budget::rpc(),
    ).unwrap();
    ts::seed_git(&service, real);
    let id = snapshot.list.projects[0].project_id.clone();
    let view = ts::cache_view(&service, &id).unwrap();
    let scan_lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "ancestor-domain".into(),
        project_id: id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let scanned = service.refresh_project_tree(scan_lease).unwrap();
    assert!(!sentinel.exists(), "scan discovery probed Git from a nested ancestor marker domain");
    let info = scanned.list.projects.iter().find(|project| project.project_id == id).unwrap();
    assert_eq!(info.scan.state, ScanState::Failed);
    assert_eq!(info.scan.reason, Some(ScanReason::InvalidMetadata));
}

#[test]
fn tree_initialization_new_file_wins_and_never_falls_back() {
    let data = TestRepo::empty();
    let legacy = data.root.join("projects.json");
    let new = data.root.join("project-tree.json");
    let project = TestRepo::new(ObjectFormat::Sha1);
    fs::write(&legacy, legacy_document(&[project.root.clone()])).unwrap();
    fs::write(&new, b"not json").unwrap();
    let service = Service::new(Runner::new(), env());
    service.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    let lease = service.begin_project_operation().unwrap();
    assert_eq!(error_code(service.project_snapshot(None, &lease)), ErrorCode::StorageFailed);
    assert_eq!(fs::read(&new).unwrap(), b"not json");
    assert_eq!(fs::read(&legacy).unwrap(), legacy_document(&[project.root.clone()]));
}

#[test]
fn tree_initialization_uses_original_page_ticket_and_preserves_legacy() {
    let data = TestRepo::empty();
    let legacy = data.root.join("projects.json");
    let new = data.root.join("project-tree.json");
    let project = TestRepo::new(ObjectFormat::Sha1);
    let bytes = legacy_document(&[project.root.clone()]);
    fs::write(&legacy, &bytes).unwrap();
    let before_mode = fs::metadata(&legacy).unwrap().permissions().mode() & 0o777;
    let service = Arc::new(Service::new(Runner::new(), env()));
    service.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    let lease = service.begin_project_operation().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::InitBeforeCommit {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.project_snapshot(None, &lease)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();
    service.invalidate();
    release_tx.send(()).unwrap();
    assert_eq!(error_code(worker.join().unwrap()), ErrorCode::StaleRequest);
    assert!(!new.exists(), "a revoked page ticket must not commit the first migration");
    assert_eq!(fs::read(&legacy).unwrap(), bytes);
    assert_eq!(fs::metadata(&legacy).unwrap().permissions().mode() & 0o777, before_mode);

    let retry = service.begin_project_operation().unwrap();
    let snapshot = service.project_snapshot(None, &retry).unwrap();
    assert_eq!(snapshot.list.projects.len(), 1);
    assert!(new.exists());
    assert_eq!(fs::read(&legacy).unwrap(), bytes);
    assert_eq!(fs::metadata(&legacy).unwrap().permissions().mode() & 0o777, before_mode);
}

#[test]
fn depth_setting_is_used_by_scans_and_revokes_old_generation() {
    let project = TestRepo::empty();
    init_repo(&project, "nested");
    let f = Fixture::with_project(project);
    f.bind_settings();
    let id = f.project_id();
    let complete = f.scan(&id);
    assert_eq!(complete.list.projects[0].scan.max_depth, Some(3));
    assert_eq!(complete.list.projects[0].scan.cached_count, 1);

    let set_depth = |depth: u8| {
        let changes = treering_core::types::PreferencesPatch {
            discovery: Some(treering_core::types::DiscoveryPatch { scan_depth: Some(depth) }),
            ..treering_core::types::PreferencesPatch::default()
        };
        f.service.update_settings(treering_core::types::UpdateSettingsRequest {
            request_id: "depth".into(), changes,
        }).unwrap();
    };
    set_depth(0);
    let view = ts::cache_view(&f.service, &id).unwrap();
    assert_eq!(view.state, ScanState::Unscanned, "a depth change invalidates the old generation");
    assert_eq!(view.cached_count, 1, "the old cache remains visible while unscanned");
    let lease = f.begin(&id, "depth-0");
    assert_eq!(ts::scan_depth(&lease), 0);
    let shallow = f.service.refresh_project_tree(lease).unwrap();
    assert_eq!(shallow.list.projects[0].scan.state, ScanState::Complete);
    assert_eq!(shallow.list.projects[0].scan.max_depth, Some(0));
    assert_eq!(shallow.list.projects[0].scan.cached_count, 0);

    set_depth(16);
    let lease = f.begin(&id, "depth-16");
    assert_eq!(ts::scan_depth(&lease), 16);
    let deep = f.service.refresh_project_tree(lease).unwrap();
    assert_eq!(deep.list.projects[0].scan.max_depth, Some(16));
    assert_eq!(deep.list.projects[0].scan.cached_count, 1);
}

#[test]
fn tree_initialization_is_single_owner() {
    let data = TestRepo::empty();
    let legacy = data.root.join("projects.json");
    let new = data.root.join("project-tree.json");
    let project = TestRepo::empty();
    fs::write(&legacy, legacy_document(&[project.root.clone()])).unwrap();
    fs::write(project.root.join("keep"), b"keep").unwrap();
    let service = Arc::new(Service::new(Runner::new(), env()));
    service.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    let first = service.begin_project_operation().unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = {
        let service = service.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::InitClassify {
                    started_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                }
            });
            service.project_snapshot(None, &first)
        })
    };
    started_rx.recv_timeout(TIMEOUT).unwrap();
    let second = service.begin_project_operation().unwrap();
    assert_eq!(error_code(service.project_snapshot(None, &second)), ErrorCode::Busy);
    release_tx.send(()).unwrap();
    let snapshot = worker.join().unwrap().unwrap();
    assert_eq!(snapshot.list.projects.len(), 1);
    assert_eq!(fs::read_dir(&data.root).unwrap().count(), 2, "only the legacy source and new file remain");
}

#[test]
fn retained_unavailable_root_starts_missing() {
    let data = TestRepo::empty();
    let legacy = data.root.join("projects.json");
    let new = data.root.join("project-tree.json");
    let missing = data.root.join("missing-project");
    let bytes = legacy_document(&[missing.clone()]);
    fs::write(&legacy, &bytes).unwrap();
    let service = Service::new(Runner::new(), env());
    service.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    service.attach_project_tree_paths(new, legacy.clone()).unwrap();
    let lease = service.begin_project_operation().unwrap();
    let snapshot = service.project_snapshot(None, &lease).unwrap();
    assert_eq!(snapshot.list.projects.len(), 1);
    let project = &snapshot.list.projects[0];
    assert_eq!(project.status, ProjectStatus::Missing);
    assert_eq!(project.scan.state, ScanState::Unscanned);
    assert_eq!(project.scan.cached_count, 0);
    assert_eq!(snapshot.list.migration.entries.len(), 1);
    assert_eq!(snapshot.list.migration.entries[0].outcome, treering_core::types::project_tree::MigrationOutcome::RetainedUnavailable);
    assert_eq!(snapshot.list.migration.entries[0].reason, Some(treering_core::types::project_tree::MigrationReason::Missing));
    assert_eq!(fs::read(&legacy).unwrap(), bytes);
}

#[test]
fn rollback_after_migration_keeps_legacy_source_and_never_reimports() {
    use treering_core::types::project_tree::{
        MigrationOutcome, MigrationSource, TreeStateChange, UpdateProjectTreeStateRequest,
    };
    use std::os::unix::fs::MetadataExt;

    let data = TestRepo::empty();
    let directory = data.root.join("private");
    fs::create_dir_all(&directory).unwrap();
    let legacy = directory.join("projects.json");
    let new = directory.join("project-tree.json");

    let original = TestRepo::new(ObjectFormat::Sha1);
    original.write(b"a", b"one\n");
    original.commit("one");
    init_repo(&original, "nested");
    let second = TestRepo::empty();
    let roots = vec![original.root.clone(), second.root.clone()];
    let legacy_bytes = legacy_document(&roots);
    fs::write(&legacy, &legacy_bytes).unwrap();
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o640)).unwrap();
    let before = fs::metadata(&legacy).unwrap();
    assert_eq!(before.permissions().mode() & 0o777, 0o640);
    let identity = (before.dev(), before.ino());

    let service = Arc::new(Service::new(Runner::new(), env()));
    service.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    service.attach_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    service.bootstrap().unwrap();
    let lease = service.begin_project_operation().unwrap();
    let migrated = service.project_snapshot(None, &lease).unwrap();
    drop(lease);
    assert_eq!(migrated.list.projects.len(), 2);
    assert_eq!(migrated.list.migration.source, MigrationSource::ProjectsV1);
    assert_eq!(migrated.list.migration.entries.len(), 2);
    assert!(migrated.list.migration.entries.iter().all(|entry| entry.outcome == MigrationOutcome::Imported));
    assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    assert_eq!(fs::metadata(&legacy).unwrap().permissions().mode() & 0o777, 0o640);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 2);

    let find_id = |service: &Service, root: &Path| {
        let lease = service.begin_project_operation().unwrap();
        let snapshot = service.project_snapshot(None, &lease).unwrap();
        let display = treering_core::git::display_bytes(root.as_os_str().as_bytes()).0;
        snapshot.list.projects.iter().find(|project| project.display_path == display)
            .expect("project is listed").project_id.clone()
    };
    let original_id = find_id(&service, &original.root);
    let second_id = find_id(&service, &second.root);

    // Add, alias, reorder both layers, and hide on the new tree only.
    let added = TestRepo::new(ObjectFormat::Sha1);
    added.write(b"c", b"three\n");
    added.commit("three");
    let result = service.add_selected(&service.begin_picker().unwrap(), &added.root).unwrap();
    let treering_core::types::AddProjectResult::Added { project_id: added_id, existing, .. } = result else {
        panic!("added project must register");
    };
    assert!(!existing);

    let view = ts::cache_view(&service, &original_id).unwrap();
    let scan_lease = service.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "rollback-scan".into(),
        project_id: original_id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let scanned = service.refresh_project_tree(scan_lease).unwrap();
    let tree = scanned.tree.as_ref().unwrap();
    assert_eq!(tree.repositories.len(), 2);
    let repository_ids = tree.repositories.iter()
        .map(|repository| repository.repository_id.clone()).collect::<Vec<_>>();
    let ordered_keys = tree.repositories.iter()
        .map(|repository| repository.repo_key.as_str().to_owned()).collect::<Vec<_>>();
    let nested_key = tree.repositories.iter()
        .find(|repository| repository.relative_path != ".")
        .expect("nested repository").repo_key.as_str().to_owned();
    let nested_id = tree.repositories.iter()
        .find(|repository| repository.relative_path != ".")
        .expect("nested repository").repository_id.clone();
    let reversed_ids = vec![repository_ids[1].clone(), repository_ids[0].clone()];
    let reversed_keys = vec![ordered_keys[1].clone(), ordered_keys[0].clone()];

    service.reorder_projects(
        &service.begin_project_operation().unwrap(),
        Some(&original_id),
        &reversed_ids,
    ).unwrap();
    service.reorder_projects(
        &service.begin_project_operation().unwrap(),
        None,
        &[added_id.clone(), original_id.clone(), second_id.clone()],
    ).unwrap();
    service.update_project_tree_state(
        &service.begin_project_operation().unwrap(),
        &UpdateProjectTreeStateRequest {
            request_id: "rollback-alias".into(),
            project_id: added_id.clone(),
            change: TreeStateChange::Alias { alias: Some("Rollback alias".into()) },
        },
    ).unwrap();
    let hidden = service.update_project_tree_state(
        &service.begin_project_operation().unwrap(),
        &UpdateProjectTreeStateRequest {
            request_id: "rollback-hide".into(),
            project_id: original_id.clone(),
            change: TreeStateChange::Hidden { repository_id: nested_id, hidden: true },
        },
    ).unwrap();
    assert!(hidden.tree.as_ref().unwrap().repositories.iter()
        .find(|repository| repository.repo_key.as_str() == nested_key)
        .unwrap().hidden);

    let hex_root = |root: &Path| hex(root.as_os_str().as_bytes());
    let staged: serde_json::Value = serde_json::from_slice(&fs::read(&new).unwrap()).unwrap();
    assert_eq!(staged["migration"]["source"], "projects-v1");
    assert_eq!(staged["migration"]["entries"].as_array().unwrap().len(), 2);
    assert_eq!(staged["projects"].as_array().unwrap().len(), 3);
    assert_eq!(staged["projects"][0]["root"].as_str().unwrap(), hex_root(&added.root));
    assert_eq!(staged["projects"][0]["alias"], "Rollback alias");
    assert_eq!(staged["projects"][1]["root"].as_str().unwrap(), hex_root(&original.root));
    assert_eq!(staged["projects"][1]["repositoryOrder"], serde_json::json!(reversed_keys));
    assert_eq!(staged["projects"][1]["hiddenRepositories"], serde_json::json!([nested_key]));
    assert_eq!(staged["projects"][2]["root"].as_str().unwrap(), hex_root(&second.root));
    let new_bytes = fs::read(&new).unwrap();
    assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    assert_eq!(fs::metadata(&legacy).unwrap().permissions().mode() & 0o777, 0o640);

    // Restart: the existing new file wins and the legacy v1 list is neither
    // imported again nor modified.
    drop(service);
    let reopened = Arc::new(Service::new(Runner::new(), env()));
    reopened.bind_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    let _no_reimport = ts::install(|stage| {
        assert_ne!(stage, ts::Stage::InitClassify, "restart re-ran legacy migration");
    });
    reopened.attach_project_tree_paths(new.clone(), legacy.clone()).unwrap();
    reopened.bootstrap().unwrap();
    let lease = reopened.begin_project_operation().unwrap();
    let listed = reopened.project_snapshot(None, &lease).unwrap();
    drop(lease);
    assert_eq!(listed.list.projects.len(), 3);
    assert_eq!(listed.list.migration.source, MigrationSource::ProjectsV1);
    assert_eq!(listed.list.migration.entries.len(), 2, "no repeated import");
    let display = |root: &Path| treering_core::git::display_bytes(root.as_os_str().as_bytes()).0;
    assert_eq!(
        listed.list.projects.iter().map(|project| project.display_path.clone()).collect::<Vec<_>>(),
        vec![display(&added.root), display(&original.root), display(&second.root)],
    );
    let added_listed = listed.list.projects.iter()
        .find(|project| project.display_path == display(&added.root)).unwrap();
    assert_eq!(added_listed.alias.as_deref(), Some("Rollback alias"));
    let original_listed = listed.list.projects.iter()
        .find(|project| project.display_path == display(&original.root)).unwrap();
    assert_eq!(fs::read(&new).unwrap(), new_bytes, "loading the new tree must not rewrite it");

    let view = ts::cache_view(&reopened, &original_listed.project_id).unwrap();
    let scan_lease = reopened.begin_tree_scan(&RefreshProjectTreeRequest {
        request_id: "rollback-rescan".into(),
        project_id: original_listed.project_id.clone(),
        expected_generation: view.generation,
    }).unwrap();
    let rescanned = reopened.refresh_project_tree(scan_lease).unwrap();
    let tree = rescanned.tree.as_ref().unwrap();
    assert_eq!(
        tree.repositories.iter().map(|repository| repository.repo_key.as_str().to_owned()).collect::<Vec<_>>(),
        reversed_keys,
        "the persisted repository order survives a cache-empty restart",
    );
    assert!(tree.repositories.iter()
        .find(|repository| repository.repo_key.as_str() == nested_key)
        .unwrap().hidden, "the hidden repository survives a restart");

    let after = fs::metadata(&legacy).unwrap();
    assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes, "legacy bytes must stay unchanged");
    assert_eq!(after.permissions().mode() & 0o777, 0o640, "legacy mode must stay 0640");
    assert_eq!((after.dev(), after.ino()), identity, "legacy file must not be replaced");
    let mut names = fs::read_dir(&directory).unwrap()
        .map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
    names.sort();
    assert_eq!(names, vec![OsString::from("project-tree.json"), OsString::from("projects.json")]);
    let source = treering_core::project_tree::migration::read_legacy_v1(&legacy).unwrap().unwrap();
    assert_eq!(source.roots(), roots.as_slice(), "the old reader still sees the original list");
    assert_eq!(source.path(), legacy.as_path());
    assert_eq!(fs::read(&legacy).unwrap(), legacy_bytes);
    assert_eq!(fs::metadata(&legacy).unwrap().permissions().mode() & 0o777, 0o640);
}
