mod common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{ActionFixture, TestRepo};
use treering_core::integrations::archive::SavePicker;
use treering_core::types::*;

struct FakePicker {
    suggested: Arc<Mutex<Vec<String>>>,
    path: Option<PathBuf>,
    hook: Option<Box<dyn Fn() + Send + Sync>>,
}

impl FakePicker {
    fn new(path: Option<PathBuf>) -> Self {
        Self { suggested: Arc::new(Mutex::new(Vec::new())), path, hook: None }
    }
    fn with_hook(path: Option<PathBuf>, hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self { suggested: Arc::new(Mutex::new(Vec::new())), path, hook: Some(Box::new(hook)) }
    }
    fn suggestions(&self) -> Vec<String> {
        self.suggested.lock().unwrap().clone()
    }
}

impl SavePicker for FakePicker {
    fn pick_archive(&self, suggested_name: &str) -> Result<Option<PathBuf>, AppError> {
        self.suggested.lock().unwrap().push(suggested_name.to_owned());
        if let Some(hook) = &self.hook {
            hook();
        }
        Ok(self.path.clone())
    }
}

fn request(f: &ActionFixture, request_id: &str, ref_id: &str) -> CreateArchiveRequest {
    CreateArchiveRequest {
        request_id: request_id.into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: f.history.query_id.clone(),
        ref_id: ref_id.into(),
    }
}

fn head_ref_id(f: &ActionFixture) -> String {
    f.history.refs.iter().find(|r| r.r#type == RefType::Head).unwrap_or_else(|| panic!("missing head ref")).ref_id.clone()
}

fn named_ref_id(f: &ActionFixture, name: &str, kind: RefType) -> String {
    f.history.refs.iter().find(|r| r.name == name && r.r#type == kind)
        .unwrap_or_else(|| panic!("missing ref {name}")).ref_id.clone()
}

fn assert_created(result: ArchiveResult, expected: &Path) {
    assert_eq!(result.status, ArchiveStatus::Created);
    assert_eq!(result.path.as_deref(), Some(expected.to_str().unwrap()));
    assert_eq!(result.path_encoding, Some(PathEncoding::Utf8));
    assert_eq!(result.message, None);
}

fn wait_exists(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn temp_entries(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new(); };
    entries.flatten().map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|name| name.to_string_lossy().contains(".treering-tmp-")))
        .collect()
}

fn wait_for_temp(dir: &Path) -> PathBuf {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(path) = temp_entries(dir).into_iter().next() {
            return path;
        }
        assert!(Instant::now() < deadline, "timed out waiting for an archive temporary file in {dir:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_no_temp(dir: &Path) {
    assert!(temp_entries(dir).is_empty(), "temporary archive files remained: {:?}", temp_entries(dir));
}

fn tar_listing(path: &Path) -> String {
    let out = Command::new("/usr/bin/tar").arg("-tf").arg(path).output().unwrap();
    assert!(out.status.success(), "tar failed: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn tar_and_zip_contents() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.write(b"dir/b.txt", b"beta\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    let dest = TestRepo::empty();
    let head = head_ref_id(&f);

    let tar = dest.root.join("bundle.tar");
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(tar.clone()))));
    let result = f.service.create_archive(request(&f, "tar", &head)).unwrap();
    assert_created(result, &tar);
    let listing = tar_listing(&tar);
    assert!(listing.lines().any(|line| line == "a.txt"), "tar missing a.txt: {listing:?}");
    assert!(listing.lines().any(|line| line == "dir/b.txt"), "tar missing dir/b.txt: {listing:?}");
    assert_no_temp(&dest.root);

    let zip = dest.root.join("bundle.ZIP");
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(zip.clone()))));
    let result = f.service.create_archive(request(&f, "zip", &head)).unwrap();
    assert_created(result, &zip);
    let out = Command::new("/usr/bin/zipinfo").arg("-1").arg(&zip).output().unwrap();
    assert!(out.status.success(), "zipinfo failed: {}", String::from_utf8_lossy(&out.stderr));
    let listing = String::from_utf8(out.stdout).unwrap();
    assert!(listing.lines().any(|line| line == "a.txt"), "zip missing a.txt: {listing:?}");
    assert!(listing.lines().any(|line| line == "dir/b.txt"), "zip missing dir/b.txt: {listing:?}");
    assert_no_temp(&dest.root);
}

#[test]
fn suggested_name_and_cancel() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    t.git(&["tag", "release/1.0"]);
    let f = ActionFixture::open(&t);
    let tag = named_ref_id(&f, "release/1.0", RefType::Tag);
    let picker = Arc::new(FakePicker::new(None));
    f.service.set_save_picker(picker.clone());
    let result = f.service.create_archive(request(&f, "cancel", &tag)).unwrap();
    assert_eq!(result.status, ArchiveStatus::Cancelled);
    assert_eq!(result.path, None);
    assert_eq!(result.path_encoding, None);
    assert_eq!(result.message, None);
    assert_eq!(picker.suggestions(), vec!["release-1.0.tar".to_owned()]);
}

#[test]
fn remote_branch_archive_resolves() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare"]);
    t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
    t.git(&["push", "origin", "HEAD:refs/heads/release/2.0"]);
    t.git(&["fetch", "origin"]);
    let f = ActionFixture::open(&t);
    let remote = named_ref_id(&f, "origin/release/2.0", RefType::Remote);
    let dest = TestRepo::empty();
    let target = dest.root.join("remote.tar");
    let picker = Arc::new(FakePicker::new(Some(target.clone())));
    f.service.set_save_picker(picker.clone());
    let result = f.service.create_archive(request(&f, "remote", &remote)).unwrap();
    assert_created(result, &target);
    assert!(tar_listing(&target).lines().any(|line| line == "a.txt"));
    assert_eq!(picker.suggestions(), vec!["origin-release-2.0.tar".to_owned()]);
    assert_no_temp(&dest.root);
}

#[test]
fn graph_query_ref_is_supported() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = ActionFixture::open_graph(&t);
    let graph = f.graph.as_ref().expect("graph query");
    let head = graph.refs.iter().find(|r| r.r#type == RefType::Head).expect("head ref").ref_id.clone();
    let dest = TestRepo::empty();
    let target = dest.root.join("graph.tar");
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let result = f.service.create_archive(CreateArchiveRequest {
        request_id: "graphArchive".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: graph.query_id.clone(),
        ref_id: head,
    }).unwrap();
    assert_created(result, &target);
    assert!(tar_listing(&target).lines().any(|line| line == "a.txt"));
    assert_no_temp(&dest.root);
}

#[test]
fn bad_extension_and_relative_path_are_invalid_file() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    let head = head_ref_id(&f);
    for path in [PathBuf::from("/x/a.tgz"), PathBuf::from("relative.tar"), PathBuf::from("/x/a")] {
        f.service.set_save_picker(Arc::new(FakePicker::new(Some(path.clone()))));
        let error = f.service.create_archive(request(&f, "bad", &head)).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidFile, "path {path:?}");
        assert_eq!(error.message, "只支持 .tar 与 .zip");
    }
}

#[test]
fn busy_while_action_running() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    t.git(&["branch", "feature"]);
    let marker = t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout", format!("#!/bin/sh\n: > '{}'\n/bin/sleep 30\n", marker.display()).as_bytes());
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let worker = {
        let f = f.clone();
        std::thread::spawn(move || f.run(Action::CheckoutBranch {
            ref_id: named_ref_id(&f, "feature", RefType::Head), pull_afterwards: None,
        }))
    };
    wait_exists(&marker);

    let dest = TestRepo::empty();
    let target = dest.root.join("busy.tar");
    let picker = Arc::new(FakePicker::new(Some(target.clone())));
    f.service.set_save_picker(picker.clone());
    let error = f.service.create_archive(request(&f, "busyArchive", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::Busy);
    assert_eq!(picker.suggestions(), vec![f.history.refs.iter().find(|r| r.r#type == RefType::Head).unwrap().name.clone() + ".tar"]);
    assert!(!target.exists());
    assert_no_temp(&dest.root);

    assert!(f.service.cancel_action(CancelActionRequest {
        request_id: "cancel".into(), action_request_id: "act".into(),
    }).unwrap().cancelled);
    assert_eq!(worker.join().unwrap().unwrap().status, ActionStatus::Cancelled);
}

#[test]
fn ref_moved_after_snapshot_is_repository_changed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("moved.tar");
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    t.git(&["commit", "--allow-empty", "-m", "moved"]);
    let error = f.service.create_archive(request(&f, "moved", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert!(!target.exists());
    assert_no_temp(&dest.root);
}

#[test]
fn cancel_slow_archive_removes_partial_temporary_file() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitattributes", b"* filter=slow\n");
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let marker = t.root.join("filter-started");
    let filter = t.executable(b"slow-filter.sh", format!("#!/bin/sh\n: > '{}'\n/bin/sleep 5\ncat\n", marker.display()).as_bytes());
    t.git(&["config", "filter.slow.smudge", filter.to_str().unwrap()]);
    t.git(&["config", "filter.slow.required", "true"]);
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("slow.tar");
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let worker = {
        let f = f.clone();
        let request = request(&f, "slowArchive", &head);
        std::thread::spawn(move || f.service.create_archive(request))
    };
    wait_exists(&marker);
    wait_for_temp(&dest.root);

    let started = Instant::now();
    assert!(f.service.cancel_action(CancelActionRequest {
        request_id: "cancel".into(), action_request_id: "slowArchive".into(),
    }).unwrap().cancelled);
    let result = worker.join().unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "cancelled archive returned after {:?}", started.elapsed());
    assert_eq!(result.status, ArchiveStatus::Cancelled);
    assert_eq!(result.path, None);
    assert_eq!(result.message, None);
    assert!(!target.exists());
    assert_no_temp(&dest.root);
}

#[test]
fn cancel_keeps_existing_target() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitattributes", b"* filter=slow\n");
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let marker = t.root.join("filter-started");
    let filter = t.executable(b"slow-filter.sh", format!("#!/bin/sh\n: > '{}'\n/bin/sleep 5\ncat\n", marker.display()).as_bytes());
    t.git(&["config", "filter.slow.smudge", filter.to_str().unwrap()]);
    t.git(&["config", "filter.slow.required", "true"]);
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("existing.tar");
    std::fs::write(&target, b"old").unwrap();
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let worker = {
        let f = f.clone();
        let request = request(&f, "keepArchive", &head);
        std::thread::spawn(move || f.service.create_archive(request))
    };
    wait_exists(&marker);
    wait_for_temp(&dest.root);
    assert!(f.service.cancel_action(CancelActionRequest {
        request_id: "cancel".into(), action_request_id: "keepArchive".into(),
    }).unwrap().cancelled);
    let result = worker.join().unwrap().unwrap();
    assert_eq!(result.status, ArchiveStatus::Cancelled);
    assert_eq!(std::fs::read(&target).unwrap(), b"old", "cancelling replaced the existing target");
    assert_no_temp(&dest.root);
}

#[test]
fn invalidate_during_slow_archive_keeps_created_result() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitattributes", b"* filter=slow\n");
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let marker = t.root.join("filter-started");
    let filter = t.executable(b"slow-filter.sh", format!("#!/bin/sh\n: > '{}'\n/bin/sleep 5\ncat\n", marker.display()).as_bytes());
    t.git(&["config", "filter.slow.smudge", filter.to_str().unwrap()]);
    t.git(&["config", "filter.slow.required", "true"]);
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("invalidated.tar");
    std::fs::write(&target, b"old").unwrap();
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let worker = {
        let f = f.clone();
        let request = request(&f, "invalidateArchive", &head);
        std::thread::spawn(move || f.service.create_archive(request))
    };
    wait_exists(&marker);
    wait_for_temp(&dest.root);
    // Page reload while Git is still writing the archive. The successful
    // rename is the commit point; losing the page must not turn it into a
    // reported failure after it already replaced the old target.
    f.service.invalidate();
    let result = worker.join().unwrap().unwrap();
    assert_created(result, &target);
    let listing = tar_listing(&target);
    assert!(listing.lines().any(|line| line == "a.txt"), "archive content is wrong: {listing:?}");
    assert!(!f.service.cancel_action(CancelActionRequest {
        request_id: "cancel".into(), action_request_id: "invalidateArchive".into(),
    }).unwrap().cancelled, "the archive action slot must be released");
    assert_no_temp(&dest.root);
}

#[test]
fn invalidate_during_picker_still_rejects_old_request() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("picker-invalidated.tar");
    std::fs::write(&target, b"old").unwrap();
    let picker = FakePicker::with_hook(Some(target.clone()), {
        let f = f.clone();
        move || f.service.invalidate()
    });
    f.service.set_save_picker(Arc::new(picker));
    let error = f.service.create_archive(request(&f, "pickerInvalidated", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(std::fs::read(&target).unwrap(), b"old", "an invalidated picker must keep the old target");
    assert!(!target.is_symlink());
    assert_no_temp(&dest.root);
}

#[test]
fn switch_repository_during_picker_does_not_touch_new_repository() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"old.txt", b"old\n");
    t.commit("old");
    let new = TestRepo::new(ObjectFormat::Sha1);
    new.write(b"new.txt", b"new\n");
    new.commit("new");
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("old.tar");
    let switched = Arc::new(Mutex::new(None::<String>));
    let picker = FakePicker::with_hook(Some(target.clone()), {
        let f = f.clone();
        let new_root = new.root.clone();
        let switched = switched.clone();
        move || {
            f.service.invalidate();
            let repo = f.service.add_and_open(&new_root).unwrap();
            f.service.history(LoadHistoryRequest::Initial {
                request_id: "newHistory".into(), repo_id: repo.repo_id.clone(),
                filter_ref_id: None, show_remote_branches: true,
            }).unwrap();
            *switched.lock().unwrap() = Some(repo.repo_id);
        }
    });
    f.service.set_save_picker(Arc::new(picker));
    let error = f.service.create_archive(request(&f, "switchArchive", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert!(!target.exists());
    assert_no_temp(&dest.root);
    let repo_id = switched.lock().unwrap().clone().expect("picker switched repositories");
    assert!(f.service.get_repo_config(RepoConfigRequest { request_id: "probe".into(), repo_id }).is_ok(),
        "the old archive request must not revoke the repository opened during the picker");
}

#[test]
fn metadata_replacement_during_picker_is_rejected() {
    let t = Arc::new(TestRepo::new(ObjectFormat::Sha1));
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = Arc::new(ActionFixture::open(&t));
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("metadata.tar");
    let picker = FakePicker::with_hook(Some(target.clone()), {
        let t = t.clone();
        move || t.replace_metadata_directory()
    });
    f.service.set_save_picker(Arc::new(picker));
    let error = f.service.create_archive(request(&f, "metadataArchive", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert!(!target.exists());
    assert_no_temp(&dest.root);
    assert_eq!(f.service.get_repo_config(RepoConfigRequest {
        request_id: "probe".into(), repo_id: f.repo.repo_id.clone(),
    }).unwrap_err().code, ErrorCode::StaleSession, "metadata replacement must revoke the old binding");
}

#[test]
fn invalid_refs_are_rejected_before_the_picker() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare"]);
    t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
    t.git(&["push", "origin", "HEAD:refs/heads/release/2.0"]);
    t.git(&["fetch", "origin"]);
    t.git(&["symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/release/2.0"]);
    let mut f = ActionFixture::open(&t);
    let symbolic = f.history.refs.iter()
        .find(|r| r.r#type == RefType::Remote && r.symbolic_target.is_some())
        .expect("symbolic remote head").ref_id.clone();
    let dest = TestRepo::empty();
    let target = dest.root.join("invalid.tar");
    let picker = Arc::new(FakePicker::new(Some(target.clone())));
    f.service.set_save_picker(picker.clone());
    let error = f.service.create_archive(request(&f, "symbolic", &symbolic)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRef);
    assert!(picker.suggestions().is_empty(), "the picker must not run for an invalid reference");

    let oid = t.oid("HEAD");
    t.git(&["update-ref", "refs/heads/-x", &oid]);
    f.refresh();
    let dash = named_ref_id(&f, "-x", RefType::Head);
    let picker = Arc::new(FakePicker::new(Some(target.clone())));
    f.service.set_save_picker(picker.clone());
    let error = f.service.create_archive(request(&f, "dash", &dash)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidName);
    assert!(picker.suggestions().is_empty(), "the picker must not run for an invalid short name");
    assert!(!target.exists());
    assert_no_temp(&dest.root);
}

#[test]
fn failed_archive_preserves_existing_target() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitattributes", b"* filter=broken\n");
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    t.git(&["config", "filter.broken.smudge", "false"]);
    t.git(&["config", "filter.broken.required", "true"]);
    let f = ActionFixture::open(&t);
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let target = dest.root.join("failed.tar");
    std::fs::write(&target, b"old").unwrap();
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let result = f.service.create_archive(request(&f, "failed", &head)).unwrap();
    assert_eq!(result.status, ArchiveStatus::Failed);
    assert_eq!(result.path, None);
    assert_eq!(result.path_encoding, None);
    let message = result.message.expect("failed archive needs a message");
    assert!(!message.is_empty() && message.len() <= 4096, "message: {message:?}");
    assert_eq!(std::fs::read(&target).unwrap(), b"old", "a failed archive must keep the existing target");
    assert_no_temp(&dest.root);
}

#[test]
fn missing_picker_is_not_configured() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    let head = head_ref_id(&f);
    let error = f.service.create_archive(request(&f, "noPicker", &head)).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);
}

#[test]
fn created_archive_replaces_target_symlink_without_following_it() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"alpha\n");
    t.commit("one");
    let f = ActionFixture::open(&t);
    let head = head_ref_id(&f);
    let dest = TestRepo::empty();
    let outside = dest.root.join("outside.bin");
    std::fs::write(&outside, b"outside").unwrap();
    let target = dest.root.join("symlink.tar");
    std::os::unix::fs::symlink(&outside, &target).unwrap();
    f.service.set_save_picker(Arc::new(FakePicker::new(Some(target.clone()))));
    let result = f.service.create_archive(request(&f, "symlinkArchive", &head)).unwrap();
    assert_created(result, &target);
    assert!(!std::fs::symlink_metadata(&target).unwrap().file_type().is_symlink(), "target stayed a symlink");
    assert_eq!(std::fs::read(&outside).unwrap(), b"outside", "archive followed the target symlink");
    assert!(tar_listing(&target).lines().any(|line| line == "a.txt"));
    assert_no_temp(&dest.root);
}
