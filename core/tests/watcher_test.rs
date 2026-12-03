mod common;

use common::{ActionFixture, TestRepo, TestService};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    notice::Notice,
    types::*,
    watcher::{RepoWatcher, WatchPaths},
};
use std::{
    sync::{atomic::{AtomicUsize, Ordering}, mpsc::{channel, Receiver, RecvTimeoutError}, Arc, Mutex},
    time::{Duration, Instant},
};

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

fn notifier() -> (treering_core::notice::Notifier, Receiver<Notice>) {
    let (tx, rx) = channel();
    (Arc::new(move |notice| { let _ = tx.send(notice); }), rx)
}

fn tracked_notifier() -> (treering_core::notice::Notifier, Receiver<Notice>, Arc<Mutex<u64>>) {
    let (tx, rx) = channel();
    (Arc::new(move |notice| { let _ = tx.send(notice); }), rx, Arc::new(Mutex::new(0)))
}

fn next_revision(rx: &Receiver<Notice>, last: &Mutex<u64>, what: &str) -> u64 {
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Notice::RepoChanged { revision, .. }) => {
            let mut last = last.lock().unwrap();
            assert!(revision > *last, "{what}: revision {revision} must exceed {}", *last);
            *last = revision;
            revision
        }
        Ok(Notice::PromptPending(_)) => panic!("{what}: unexpected prompt notice"),
        Ok(Notice::AvatarsReady(_)) => panic!("{what}: unexpected avatar notice"),
        Err(error) => panic!("{what}: no notification within 5 s: {error:?}"),
    }
}

fn drain_notices(rx: &Receiver<Notice>, last: &Mutex<u64>) {
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return; }
        match rx.recv_timeout(remaining.min(Duration::from_millis(1500))) {
            Ok(Notice::RepoChanged { revision, .. }) => {
                let mut last = last.lock().unwrap();
                assert!(revision > *last, "drained revision must be monotonic");
                *last = revision;
            }
            Ok(Notice::PromptPending(_)) => panic!("drain: unexpected prompt notice"),
            Ok(Notice::AvatarsReady(_)) => panic!("drain: unexpected avatar notice"),
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => panic!("drain: notifier disconnected"),
        }
    }
}

fn repo_changed(revision: u64) -> Notice {
    Notice::RepoChanged { repo_id: String::new(), revision }
}

fn assert_notice(rx: &Receiver<Notice>, want: Notice, what: &str) {
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(got) => match (got, want) {
            (
                Notice::RepoChanged { repo_id, revision },
                Notice::RepoChanged { repo_id: expected, revision: wanted },
            ) => {
                assert_eq!(revision, wanted, "{what}");
                if !expected.is_empty() {
                    assert_eq!(repo_id, expected, "{what}");
                }
            }
            (got, want) => assert_eq!(got, want, "{what}"),
        },
        Err(error) => panic!("{what}: no notification within 5 s: {error:?}"),
    }
}

fn assert_no_notice(rx: &Receiver<Notice>, what: &str, wait: Duration) {
    let deadline = Instant::now() + wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return; }
        match rx.recv_timeout(remaining) {
            Ok(notice) => panic!("{what}: unexpected {notice:?}"),
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => panic!("{what}: notifier disconnected"),
        }
    }
}

fn wait_exists(path: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn paths(t: &TestRepo) -> WatchPaths {
    let (common_dir, git_dir) = t.git_dirs();
    WatchPaths { root: t.root.clone(), git_dir, common_dir }
}

fn start(paths: WatchPaths) -> (RepoWatcher, Receiver<()>) {
    let (tx, rx) = channel();
    let watcher = RepoWatcher::start(paths, Arc::new(move || { let _ = tx.send(()); })).expect("watcher start");
    (watcher, rx)
}

fn start_counting(paths: WatchPaths) -> (RepoWatcher, Arc<AtomicUsize>) {
    let count = Arc::new(AtomicUsize::new(0));
    let sink = count.clone();
    let watcher = RepoWatcher::start(paths, Arc::new(move || {
        sink.fetch_add(1, Ordering::SeqCst);
    })).expect("watcher start");
    (watcher, count)
}

fn assert_fire(rx: &Receiver<()>, what: &str) {
    match rx.recv_timeout(Duration::from_secs(5)) {
        Ok(()) => {}
        Err(error) => panic!("{what}: no notification within 5 s: {error:?}"),
    }
}

fn assert_no_fire(rx: &Receiver<()>, what: &str) {
    let deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return; }
        match rx.recv_timeout(remaining) {
            Ok(()) => panic!("{what}: unexpected notification"),
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => panic!("{what}: watcher disconnected"),
        }
    }
}



/// Let events caused before the watched operation arrive and debounce out.
fn drain(rx: &Receiver<()>) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() { return; }
        match rx.recv_timeout(remaining.min(Duration::from_millis(250))) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => return,
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// A linked worktree's git dir lives under the owning TestRepo's registered
/// metadata root. Keep the owner alive and prove the fixture allowlist covers
/// both directories instead of bypassing the TestRepo guard.
fn linked_worktree(main: &TestRepo) -> TestRepo {
    let linked = TestRepo::empty();
    main.git_bytes(&[
        "worktree".into(), "add".into(), "--detach".into(), linked.root.clone().into_os_string(),
    ]);
    let (common, git_dir) = linked.git_dirs();
    assert!(common.starts_with(&main.root), "linked common dir is outside the owning fixture root");
    assert!(git_dir.starts_with(&main.root), "linked git dir is outside the owning fixture root");
    linked
}

fn linked_paths(main: &TestRepo, linked: &TestRepo) -> WatchPaths {
    let (common_dir, git_dir) = linked.git_dirs();
    assert!(common_dir.starts_with(&main.root));
    WatchPaths { root: linked.root.clone(), git_dir, common_dir }
}

fn prepare_stashes(t: &TestRepo) {
    t.write(b"f", b"base\n");
    t.commit("base");
    for index in 0..3 {
        t.write(b"f", format!("change {index}\n").as_bytes());
        let message = format!("stash {index}");
        t.git(&["stash", "push", "-m", &message]);
    }
}

fn stash_list(t: &TestRepo) -> Vec<(String, String)> {
    t.git(&["stash", "list", "--format=%gd%x00%H"]).lines().map(|line| {
        let (selector, oid) = line.split_once('\0').unwrap_or_else(|| panic!("bad stash line {line:?}"));
        (selector.to_owned(), oid.to_owned())
    }).collect()
}

fn stash_reflog(t: &TestRepo) -> Vec<u8> {
    let (common_dir, _) = t.git_dirs();
    std::fs::read(common_dir.join("logs/refs/stash")).expect("stash reflog")
}

fn check_reflog_only_drop(t: &TestRepo, before: &[(String, String)], top: &str, reflog: &[u8]) {
    assert_eq!(t.oid("refs/stash"), top, "dropping a non-top stash must keep the top OID");
    assert_ne!(stash_reflog(t), reflog, "stash reflog must change");
    let after = stash_list(t);
    assert_eq!(after.len(), before.len() - 1);
    assert_eq!(after[0], ("stash@{0}".into(), before[0].1.clone()));
    assert_eq!(after[1], ("stash@{1}".into(), before[2].1.clone()));
    assert_eq!(t.oid("refs/stash"), after[0].1);
}

#[test]
fn worktree_write_fires_within_5s() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let (watcher, rx) = start(paths(&t));
    t.write(b"src/new", b"content\n");
    assert_fire(&rx, "worktree write");
    drop(watcher);
}

#[test]
fn nested_existing_file_change_fires() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"src/deep/keep.txt", b"old\n");
    let (watcher, rx) = start(paths(&t));
    t.write(b"src/deep/keep.txt", b"new\n");
    assert_fire(&rx, "nested existing file change");
    drop(watcher);
}

#[test]
fn nested_directory_created_after_start_fires_for_later_write() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let (watcher, rx) = start(paths(&t));
    t.write(b"created/deep/file.txt", b"first\n");
    assert_fire(&rx, "new nested directory");
    drain(&rx);
    t.write(b"created/deep/file.txt", b"second\n");
    assert_fire(&rx, "write inside created nested directory");
    drop(watcher);
}

#[test]
fn renamed_directory_change_fires_after_rename() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"old/deep/file.txt", b"first\n");
    let (watcher, rx) = start(paths(&t));
    std::fs::rename(t.root.join("old"), t.root.join("new")).expect("rename fixture directory");
    assert_fire(&rx, "directory rename");
    drain(&rx);
    t.write(b"new/deep/file.txt", b"second\n");
    assert_fire(&rx, "write after directory rename");
    drop(watcher);
}

#[test]
fn moved_out_directory_change_does_not_fire() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"out/deep/file.txt", b"first\n");
    let outside = TestRepo::empty();
    let (watcher, rx) = start(paths(&t));
    std::fs::rename(t.root.join("out"), outside.root.join("out")).expect("move fixture directory out");
    assert_fire(&rx, "move out of the watched root");
    drain(&rx);
    outside.write(b"out/deep/file.txt", b"second\n");
    assert_no_fire(&rx, "write after move out");
    drop(watcher);
}

/// A replaced worktree ancestor must neither keep the old inode watched nor
/// follow the replacement symlink into another directory tree.
#[cfg(target_os = "linux")]
#[test]
fn replaced_directory_symlink_does_not_fire_from_outside() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"watched/deep/file.txt", b"inside\n");
    let outside = TestRepo::empty();
    outside.write(b"target/deep/file.txt", b"target\n");
    let (watcher, rx) = start(paths(&t));
    std::fs::rename(t.root.join("watched"), outside.root.join("moved")).expect("move watched directory out");
    std::os::unix::fs::symlink(outside.root.join("target"), t.root.join("watched")).expect("replace watched directory with symlink");
    assert_fire(&rx, "replace watched directory");
    drain(&rx);
    outside.write(b"moved/deep/file.txt", b"old inode\n");
    assert_no_fire(&rx, "write inside the moved-out directory");
    outside.write(b"target/deep/file.txt", b"symlink target\n");
    assert_no_fire(&rx, "write through the replacement symlink");
    drop(watcher);
}

/// APFS rejects these raw path bytes, so this byte-preservation check runs on
/// Linux where non-UTF-8 names are supported.
#[cfg(target_os = "linux")]
#[test]
fn non_utf8_nested_path_change_fires() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"raw-\xff-dir/file", b"old\n");
    let (watcher, rx) = start(paths(&t));
    t.write(b"raw-\xff-dir/file", b"new\n");
    assert_fire(&rx, "non-UTF-8 nested change");
    drop(watcher);
}

#[test]
fn start_rejects_missing_root() {
    let t = TestRepo::empty();
    let missing = t.root.join("missing");
    let result = RepoWatcher::start(
        WatchPaths { root: missing.clone(), git_dir: missing.clone(), common_dir: missing },
        Arc::new(|| {}),
    );
    match result {
        Err(error) => assert_eq!(error.code, ErrorCode::RepoUnavailable),
        Ok(_) => panic!("missing root must be rejected"),
    }
}

#[test]
fn objects_only_write_does_not_fire() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let (watcher, rx) = start(paths(&t));
    drain(&rx);
    t.write(b".git/objects/ab/cdef", b"not an object\n");
    assert_no_fire(&rx, "objects-only write");
    drop(watcher);
}

#[test]
fn stop_prevents_further_fires() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let (watcher, count) = start_counting(paths(&t));
    watcher.stop();
    t.write(b"after-stop", b"content\n");
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        assert_eq!(count.load(Ordering::SeqCst), 0, "write after stop: unexpected notification");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(count.load(Ordering::SeqCst), 0);
}

#[test]
fn linked_worktree_common_dir_change_fires() {
    let main = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    main.write(b"a", b"one\n");
    main.commit("base");
    let linked = linked_worktree(&main);
    let (watcher, rx) = start(linked_paths(&main, &linked));
    drain(&rx);
    main.git(&["branch", "newb"]);
    assert_fire(&rx, "linked common refs/heads change");
    drop(watcher);
}

#[test]
fn dropping_non_top_stash_fires() {
    let t = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    prepare_stashes(&t);
    let before = stash_list(&t);
    assert_eq!(before.len(), 3);
    let top = t.oid("refs/stash");
    let reflog = stash_reflog(&t);
    let (watcher, rx) = start(paths(&t));
    drain(&rx);
    t.git(&["stash", "drop", "refs/stash@{1}"]);
    assert_fire(&rx, "non-top stash drop");
    check_reflog_only_drop(&t, &before, &top, &reflog);
    drop(watcher);
}

#[test]
fn dropping_non_top_stash_fires_for_linked_worktree() {
    let main = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    prepare_stashes(&main);
    let before = stash_list(&main);
    assert_eq!(before.len(), 3);
    let linked = linked_worktree(&main);
    let (watcher, rx) = start(linked_paths(&main, &linked));
    drain(&rx);
    let top = main.oid("refs/stash");
    let reflog = stash_reflog(&main);
    main.git(&["stash", "drop", "refs/stash@{1}"]);
    assert_fire(&rx, "non-top stash drop in a linked worktree");
    check_reflog_only_drop(&main, &before, &top, &reflog);
    drop(watcher);
}

#[test]
fn service_notifies_after_open_and_add() {
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a", b"one\n");
    a.commit("one");
    let b = TestRepo::new(ObjectFormat::Sha1);
    b.write(b"b", b"one\n");
    b.commit("one");
    let s = TestService::new(Runner::new(), env());
    s.bootstrap().unwrap();
    let (notify, rx) = notifier();
    s.set_notifier(notify);

    let (a_snapshot, a_project) = common::add_and_scan(&s, &a.root).unwrap();
    let a_leaf = common::root_leaf(&a_snapshot);
    assert_no_notice(&rx, "add/picker must not start a watcher", Duration::from_millis(300));
    s.invalidate();
    let lease = s.begin_open(&a_project, &a_leaf).unwrap();
    s.open_project(&lease).unwrap();
    a.write(b"src/open-project", b"content\n");
    assert_notice(&rx, repo_changed(1), "open_project watcher");

    let (b_snapshot, b_project) = common::add_and_scan(&s, &b.root).unwrap();
    let b_leaf = common::root_leaf(&b_snapshot);
    b.write(b"src/add-selected", b"content\n");
    assert_no_notice(&rx, "add/scan must not switch the watcher", Duration::from_millis(1500));
    a.write(b"src/old-repo", b"content\n");
    assert_notice(&rx, repo_changed(2), "active repository keeps its watcher");
    let _ = (b_project, b_leaf);
}

#[test]
fn action_mutes_notifications() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    t.git(&["branch", "feature"]);
    let marker = t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout", format!("#!/bin/sh\n: > '{}'\n/bin/sleep 2\n", marker.display()).as_bytes());
    let f = Arc::new(ActionFixture::open(&t));
    let (notify, rx) = notifier();
    f.service.set_notifier(notify);
    let worker = {
        let f = f.clone();
        let action = Action::CheckoutBranch { ref_id: f.ref_id("feature", RefType::Head), pull_afterwards: None };
        std::thread::spawn(move || f.run(action))
    };
    wait_exists(&marker);
    assert_no_notice(&rx, "notification during action", Duration::from_millis(1400));
    assert_eq!(worker.join().unwrap().unwrap().status, ActionStatus::Succeeded);
    assert_no_notice(&rx, "notification right after action", Duration::from_millis(1400));
    t.write(b"after-action", b"content\n");
    assert_notice(&rx, repo_changed(1), "write after action quiet period");
}

#[test]
fn invalidate_and_shutdown_stop_watching() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    let s = TestService::new(Runner::new(), env());
    s.bootstrap().unwrap();
    let (notify, rx) = notifier();
    s.set_notifier(notify);
    let (snapshot, project) = common::add_and_scan(&s, &t.root).unwrap();
    let leaf = common::root_leaf(&snapshot);

    s.invalidate();
    t.write(b"after-invalidate", b"content\n");
    assert_no_notice(&rx, "write after invalidate", Duration::from_millis(1500));

    let lease = s.begin_open(&project, &leaf).unwrap();
    s.open_project(&lease).unwrap();
    t.write(b"after-reopen", b"content\n");
    assert_notice(&rx, repo_changed(1), "write after reopen");

    s.shutdown();
    t.write(b"after-shutdown", b"content\n");
    assert_no_notice(&rx, "write after shutdown", Duration::from_millis(1500));
}

#[test]
fn bootstrap_stops_old_watch_and_reopen_restores_monotonic_revision() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    let s = TestService::new(Runner::new(), env());
    s.bootstrap().unwrap();
    let (notify, rx, last) = tracked_notifier();
    s.set_notifier(notify);
    let (snapshot, project) = common::add_and_scan(&s, &t.root).unwrap();
    let leaf = common::root_leaf(&snapshot);
    s.invalidate();
    let lease = s.begin_open(&project, &leaf).unwrap();
    s.open_project(&lease).unwrap();
    t.write(b"before-bootstrap", b"content\n");
    let first = next_revision(&rx, &last, "write before bootstrap");

    s.bootstrap().unwrap();
    assert!(s.list_projects().unwrap().list.active_repo_id.is_none());
    drain_notices(&rx, &last);
    t.write(b"after-bootstrap", b"content\n");
    assert_no_notice(&rx, "old repository after bootstrap", Duration::from_millis(1500));

    let lease = s.begin_open(&project, &leaf).unwrap();
    s.open_project(&lease).unwrap();
    t.write(b"after-bootstrap-reopen", b"content\n");
    let next = next_revision(&rx, &last, "write after bootstrap reopen");
    assert!(next > first, "revision must stay monotonic across bootstrap and reopen");
    s.shutdown();
}

#[test]
fn metadata_revocation_stops_old_watch_and_reopen_restores_monotonic_revision() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    let s = TestService::new(Runner::new(), env());
    s.bootstrap().unwrap();
    let (notify, rx, last) = tracked_notifier();
    s.set_notifier(notify);
    let (snapshot, project) = common::add_and_scan(&s, &t.root).unwrap();
    let leaf = common::root_leaf(&snapshot);
    s.invalidate();
    let lease = s.begin_open(&project, &leaf).unwrap();
    let repo = s.open_project(&lease).unwrap().repo;
    t.write(b"before-metadata-revoke", b"content\n");
    let first = next_revision(&rx, &last, "write before metadata revoke");

    t.replace_metadata_directory();
    let result = s.history(LoadHistoryRequest::Initial {
        request_id: "metadata-revoke".into(), repo_id: repo.repo_id.clone(), filter_ref_id: None, show_remote_branches: true,
    });
    assert!(result.is_err(), "metadata replacement must revoke the history read");
    assert!(s.list_projects().unwrap().list.active_repo_id.is_none());
    drain_notices(&rx, &last);
    t.write(b"after-metadata-revoke", b"content\n");
    assert_no_notice(&rx, "old repository after metadata revoke", Duration::from_millis(1500));

    // The old cached identity is no longer openable; after the user revisits
    // the project a complete scan refreshes the cached identity. The retained
    // leaf ID is then explicitly re-opened, not silently replaced.
    let refreshed = s.refresh(&project);
    let leaf = common::root_leaf(&refreshed);
    let lease = s.begin_open(&project, &leaf).unwrap();
    s.open_project(&lease).unwrap();
    t.write(b"after-metadata-reopen", b"content\n");
    let next = next_revision(&rx, &last, "write after metadata reopen");
    assert!(next > first, "revision must stay monotonic across metadata revocation and reopen");
    s.shutdown();
}
