// Task 10: cross-layer hostile configuration / read-only invariant tests.
//
// Every fixture here lives in a unique test-owned temporary root. Product
// queries consume the real Service and system Git; nothing is mocked and the
// target/reference repositories are never touched.
mod common;

use std::{
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use common::{RepoSnapshot, TestRepo};
use common::TestService as Service;
use treering_core::{
    git::{DiscoveryEnv, Runner},
    types::{
        DetailsRequest, DiffRequest, DiffStatus, ErrorCode, LoadHistoryRequest, ObjectFormat,
        AddProjectResult, RepoInfo,
    },
};

fn env() -> DiscoveryEnv {
    DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }
}

/// Test-only accept loop shared by the real gauge and the injected-error test.
/// A non-`WouldBlock` accept error is recorded and ends the loop, so it can never
/// be mistaken for a clean zero. Once stopped, one final drain accept catches a
/// connection that completed after the last `WouldBlock`.
fn gauge_loop(
    mut accept: impl FnMut() -> std::io::Result<TcpStream>,
    stop: &AtomicBool,
    count: &AtomicUsize,
    error: &Mutex<Option<std::io::ErrorKind>>,
) {
    loop {
        match accept() {
            Ok(stream) => {
                count.fetch_add(1, Ordering::SeqCst);
                drop(stream);
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if stop.load(Ordering::SeqCst) {
                    match accept() {
                        Ok(stream) => {
                            count.fetch_add(1, Ordering::SeqCst);
                            drop(stream);
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            *error.lock().unwrap() = Some(e.kind());
                            break;
                        }
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
            Err(e) => {
                *error.lock().unwrap() = Some(e.kind());
                break;
            }
        }
    }
}

/// Test-only loopback gauge. It drains queued connections before joining (even
/// on panic, via `Drop`) so a zero count cannot be a false negative caused by
/// exiting before a completed connection is accepted.
struct ListenerGauge {
    stop: Arc<AtomicBool>,
    count: Arc<AtomicUsize>,
    error: Arc<Mutex<Option<std::io::ErrorKind>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}
impl ListenerGauge {
    fn start(listener: TcpListener) -> Self {
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let error = Arc::new(Mutex::new(None));
        let (flag, counter, err) = (stop.clone(), count.clone(), error.clone());
        let handle =
            std::thread::spawn(move || gauge_loop(|| listener.accept().map(|(s, _)| s), &flag, &counter, &err));
        Self { stop, count, error, handle: Some(handle) }
    }
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }
    /// Stops, drains, joins and only then reports success/size. A thread panic or
    /// a real accept error is propagated, never silently reported as zero.
    fn stop_and_join(&mut self) -> Result<usize, std::io::ErrorKind> {
        self.stop.store(true, Ordering::SeqCst);
        match self.handle.take() {
            Some(handle) => match handle.join() {
                Ok(()) => match *self.error.lock().unwrap() {
                    Some(kind) => Err(kind),
                    None => Ok(self.count.load(Ordering::SeqCst)),
                },
                Err(_) => Err(std::io::ErrorKind::Other),
            },
            None => Ok(self.count.load(Ordering::SeqCst)),
        }
    }
}
impl Drop for ListenerGauge {
    fn drop(&mut self) {
        // Best-effort during unwind; an explicit `stop_and_join` surfaces errors.
        let _ = self.stop_and_join();
    }
}

fn open(svc: &Service, t: &TestRepo) -> RepoInfo {
    svc.bootstrap().expect("bootstrap must discover fixture Git");
    common::add_and_open(svc, &t.root).expect("fixture must add, scan and open")
}

fn initial(repo_id: &str) -> LoadHistoryRequest {
    LoadHistoryRequest::Initial {
        request_id: "h".into(),
        repo_id: repo_id.into(),
        filter_ref_id: None,
        show_remote_branches: true,
    }
}

// 10.1: hostile local config/attributes plus a signed-looking raw commit must
// not execute helpers, and the byte-exact repository snapshot must survive the
// full bootstrap/open/history/details/diff path.
#[test]
fn hostile_configuration_has_no_side_effects() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    t.write(b"a", b"two\n");
    t.commit("two");
    t.write(b"a", b"three\n");
    t.write(b".gitattributes", b"* diff=hostile\n");
    t.git(&["add", "--all"]);
    let tree = t.plumbing(&["write-tree"], &[]);
    let head = t.commit_signed_looking(&tree, "ZmFrZQ==");
    // The hostile driver must already be committed in the target query tree
    // before any hostile helper config exists, so `--attr-source=<oid>` really
    // selects it during the read-only queries below.
    let attr = t.attr_at(&head, "a", "diff");
    assert!(attr.contains("hostile"), "committed .gitattributes did not select the driver: {attr}");
    let sentinel = t.configure_hostile_helpers();
    let before = RepoSnapshot::capture(&t);
    assert!(!sentinel.exists(), "helper ran during snapshot capture");

    let svc = Service::new(Runner::new(), env());
    let info = open(&svc, &t);
    assert!(!sentinel.exists(), "helper ran during open");
    let h = svc.history(initial(&info.repo_id)).unwrap();
    assert!(!sentinel.exists(), "helper ran during history");
    let d = svc
        .details(DetailsRequest {
            request_id: "d".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            commit_oid: h.commits[0].hash.clone(),
        })
        .unwrap();
    assert!(!sentinel.exists(), "helper ran during details");
    let change = d
        .file_changes
        .iter()
        .find(|c| {
            c.to.as_ref().is_some_and(|s| s.display_path == "a")
                || c.from.as_ref().is_some_and(|s| s.display_path == "a")
        })
        .expect("file a must be part of the signed-looking commit diff")
        .clone();
    let diff = svc
        .diff(DiffRequest {
            request_id: "f".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            details_id: d.details_id.clone(),
            file_id: change.file_id.clone(),
        })
        .unwrap();
    assert_eq!(diff.status, DiffStatus::Text);
    assert!(diff.patch.as_deref().unwrap().contains("+three"));

    assert!(!sentinel.exists(), "hostile helper executed during read-only queries");
    assert_eq!(before, RepoSnapshot::capture(&t), "read-only queries changed repository bytes");
    svc.shutdown();
}

// Partial-clone promisor fixture: a missing blob must surface as missingObject,
// the loopback sentinel must observe zero connections, and a status-free
// byte-exact snapshot must be unchanged.
#[test]
fn promisor_missing_blob_returns_missing_object_without_contacting_origin() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    t.write(b"a", b"two\n");
    t.commit("two");
    let missing = t.oid("HEAD:a");
    t.remove_loose_object(&missing);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut gauge = ListenerGauge::start(listener);

    t.configure_partial_clone_promisor(port);
    let before = RepoSnapshot::capture_without_status(&t);

    let svc = Service::new(Runner::new(), env());
    let info = open(&svc, &t);
    let h = svc.history(initial(&info.repo_id)).unwrap();
    let error = svc
        .details(DetailsRequest {
            request_id: "d".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            commit_oid: h.commits[0].hash.clone(),
        })
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::MissingObject, "{error:?}");

    gauge.stop_and_join().expect("promisor listener must stop cleanly");
    assert_eq!(gauge.count(), 0, "promisor origin was contacted");
    assert_eq!(
        before,
        RepoSnapshot::capture_without_status(&t),
        "missing-object query changed repository bytes"
    );
    svc.shutdown();
}

// The gauge must count a connection that is already queued when the listener is
// stopped; this makes the zero assertion in the promisor test meaningful.
#[test]
fn listener_gauge_drains_a_queued_connection_before_zero() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut gauge = ListenerGauge::start(listener);
    {
        let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    }
    gauge.stop_and_join().expect("gauge stop must be clean");
    assert_eq!(gauge.count(), 1, "queued connection was not drained/counted");
}

// A real accept error must be propagated, not treated as a clean zero.
#[test]
fn listener_gauge_propagates_a_real_accept_error_instead_of_reporting_zero() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let _client = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
    let stop = AtomicBool::new(false);
    let count = AtomicUsize::new(0);
    let error = Mutex::new(None);
    let mut accepted = false;
    let mut not_ready = true;
    gauge_loop(
        || {
            if !accepted {
                // connect() can return before a nonblocking accept is ready.
                let result = if std::mem::take(&mut not_ready) {Err(std::io::Error::from(std::io::ErrorKind::WouldBlock))}else {listener.accept().map(|(s, _)| s)};
                accepted = result.is_ok();
                result
            } else {
                Err(std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
            }
        },
        &stop,
        &count,
        &error,
    );
    assert_eq!(count.load(Ordering::SeqCst), 1, "queued connection must be counted before the injected error");
    assert_eq!(
        *error.lock().unwrap(),
        Some(std::io::ErrorKind::ConnectionAborted),
        "injected accept error must be propagated, not swallowed as zero"
    );
}


// The five real Service replies (plus bootstrap and both picker outcomes) must
// serialize to the exact public wire shape and deserialize back to an equal
// typed value — the contract the non-Rust front end consumes. This drives the
// real system Git through the real Service; it does not copy fixtures by hand.
fn roundtrip<T>(value: &T, label: &str)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let wire = serde_json::to_value(value).unwrap_or_else(|e| panic!("{label} serialize: {e}"));
    let back: T = serde_json::from_value(wire.clone())
        .unwrap_or_else(|e| panic!("{label} deserialize from {wire}: {e}"));
    assert_eq!(&back, value, "{label} typed round-trip mismatch");
}

#[test]
fn actual_service_replies_roundtrip_through_the_wire_contract() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    t.write(b"a", b"two\n");
    t.commit("two");

    let svc = Service::new(Runner::new(), env());
    let boot = svc.bootstrap().expect("bootstrap");
    roundtrip(&boot, "bootstrap reply");
    let added = svc.add_selected(&svc.begin_picker().unwrap(), &t.root).unwrap();
    roundtrip(&added, "add reply");
    let project_id = match &added {
        AddProjectResult::Added { project_id, .. } => project_id.clone(),
        AddProjectResult::Cancelled {} => panic!("fixture must add"),
    };
    let list = svc.list_projects().unwrap();
    let generation = list.list.projects.iter().find(|project| project.project_id == project_id).unwrap().scan.generation;
    let lease = svc.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest { request_id:"scan".into(), project_id:project_id.clone(), expected_generation:generation }).unwrap();
    let snapshot = svc.refresh_project_tree(lease).unwrap();
    let repository_id = snapshot.tree.unwrap().repositories.into_iter().find(|repository| repository.is_project_root).unwrap().repository_id;
    let open = svc.open_project(&svc.begin_open(&project_id, &repository_id).unwrap()).unwrap();
    roundtrip(&open, "open reply");
    let info = open.repo.clone();

    // The logical picker's cancel reply is also a wire value.
    let cancelled = svc.cancel_picker(&svc.begin_picker().unwrap()).unwrap();
    assert_eq!(cancelled, AddProjectResult::Cancelled {});
    roundtrip(&cancelled, "cancelled picker reply");

    let h = svc.history(initial(&info.repo_id)).unwrap();
    // `subject_utf8` is a local-only copy source and is deliberately excluded
    // from the wire (`#[serde(skip)]`) so the public reply shape is unchanged.
    // Prove the skipped field cannot alter the serialized reply, then compare
    // the exact wire-visible value through the typed round-trip.
    let wire = serde_json::to_value(&h).unwrap();
    let mut wire_visible = h.clone();
    for commit in &mut wire_visible.commits {
        commit.subject_utf8 = None;
    }
    assert_eq!(
        wire,
        serde_json::to_value(&wire_visible).unwrap(),
        "local-only subject bytes must not change the public history wire shape"
    );
    roundtrip(&wire_visible, "history reply");
    let d = svc
        .details(DetailsRequest {
            request_id: "d".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            commit_oid: h.commits[0].hash.clone(),
        })
        .unwrap();
    roundtrip(&d, "details reply");
    let change = d
        .file_changes
        .iter()
        .find(|c| {
            c.to.as_ref().is_some_and(|s| s.display_path == "a")
                || c.from.as_ref().is_some_and(|s| s.display_path == "a")
        })
        .expect("file a must be part of the commit diff")
        .clone();
    let diff = svc
        .diff(DiffRequest {
            request_id: "f".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            details_id: d.details_id.clone(),
            file_id: change.file_id.clone(),
        })
        .unwrap();
    roundtrip(&diff, "diff reply");
    svc.shutdown();
}

// `--no-replace-objects` must keep raw identity: a replace ref that rewrites a
// commit's tree cannot leak into details, and the snapshot is unchanged.
#[test]
fn replace_objects_are_not_followed_by_read_only_queries() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"first\n");
    let first = t.commit("first");
    t.write(b"a", b"second\n");
    let head = t.commit("second");
    let first_blob = t.oid(&format!("{first}:a"));
    t.git(&["replace", &first, &head]);
    let before = RepoSnapshot::capture(&t);

    let svc = Service::new(Runner::new(), env());
    let info = open(&svc, &t);
    let h = svc.history(initial(&info.repo_id)).unwrap();
    let d = svc
        .details(DetailsRequest {
            request_id: "d".into(),
            repo_id: info.repo_id.clone(),
            query_id: h.query_id.clone(),
            commit_oid: first.clone(),
        })
        .unwrap();
    let side = d.file_changes[0].to.as_ref().expect("root commit adds a file");
    assert_eq!(side.object_oid, first_blob, "replace object was followed");
    assert_eq!(before, RepoSnapshot::capture(&t), "replace query changed repository bytes");
    svc.shutdown();
}
