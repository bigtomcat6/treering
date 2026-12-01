mod common;

use std::os::unix::ffi::OsStrExt;
use std::path::{Path,PathBuf};
use std::sync::{Arc,Mutex};

use common::{git_binary, graph_options, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::opener::Opener;
use treering_core::types::*;

struct Opened { service: TestService, repo: RepoInfo, _home: TestRepo, _data: TestRepo }
impl Opened {
    fn load(&self) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::Load {
            request_id: "g".into(), repo_id: self.repo.repo_id.clone(), selection: GraphSelection::All, options: graph_options(), count: 100,
        }).unwrap()
    }
    fn details(&self, query_id: &str, target: ChangeTarget) -> ChangeDetailsResult {
        self.service.get_change_details(ChangeDetailsRequest {
            request_id: "d".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), target,
        }).unwrap()
    }
    fn diff_result(&self, query_id: &str, details_id: &str, file_id: &str) -> Result<ChangeDiffResult, AppError> {
        self.service.get_change_diff(ChangeDiffRequest {
            request_id: "f".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), details_id: details_id.into(), file_id: file_id.into(),
        })
    }
    fn diff(&self, query_id: &str, details_id: &str, file_id: &str) -> ChangeDiffResult {
        self.diff_result(query_id, details_id, file_id).unwrap()
    }
    fn content_result(&self, query_id: &str, details_id: &str, file_id: &str, side: FileSideKind) -> Result<FileContentResult, AppError> {
        self.service.get_file_content(FileContentRequest {
            request_id: "content".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(),
            details_id: details_id.into(), file_id: file_id.into(), side,
        })
    }
    fn content(&self, query_id: &str, details_id: &str, file_id: &str, side: FileSideKind) -> FileContentResult {
        self.content_result(query_id, details_id, file_id, side).unwrap()
    }
    fn path_result(&self, query_id: &str, details_id: &str, file_id: &str, absolute: bool) -> Result<FilePathResult, AppError> {
        self.service.get_file_path(FilePathRequest {
            request_id: "path".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(),
            details_id: details_id.into(), file_id: file_id.into(), absolute,
        })
    }
    fn path(&self, query_id: &str, details_id: &str, file_id: &str, absolute: bool) -> FilePathResult {
        self.path_result(query_id, details_id, file_id, absolute).unwrap()
    }
    fn set_file_encoding(&self, value: &str) {
        let mut changes = serde_json::Map::new();
        changes.insert("fileEncoding".into(), serde_json::json!(value));
        self.service.update_settings(UpdateSettingsRequest { request_id: "settings".into(), changes, ui_state: None }).unwrap();
    }
    fn set_open_file_app(&self, value: &str) {
        let mut changes = serde_json::Map::new();
        changes.insert("integrations.openFileApp".into(), serde_json::json!(value));
        self.service.update_settings(UpdateSettingsRequest { request_id: "settings".into(), changes, ui_state: None }).unwrap();
    }
    fn working_result(&self, query_id: &str, details_id: &str, file_id: &str) -> Result<WorkingFileDiffResult, AppError> {
        self.service.get_working_file_diff(WorkingFileDiffRequest {
            request_id: "working".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(),
            details_id: details_id.into(), file_id: file_id.into(),
        })
    }
    fn working(&self, query_id: &str, details_id: &str, file_id: &str) -> WorkingFileDiffResult {
        self.working_result(query_id, details_id, file_id).unwrap()
    }
    fn open_result(&self, query_id: &str, details_id: &str, file_id: &str) -> Result<OpenedResult, AppError> {
        self.service.open_file(OpenFileRequest {
            request_id: "open".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(),
            details_id: details_id.into(), file_id: file_id.into(),
        })
    }
    fn open_handle(&self, query_id: &str, details_id: &str, file_id: &str) -> OpenedResult {
        self.open_result(query_id, details_id, file_id).unwrap()
    }
}
#[derive(Default)]
struct FakeOpener { calls: Arc<Mutex<Vec<(PathBuf,Option<String>)>>> }
impl FakeOpener {
    fn calls(&self) -> Vec<(PathBuf,Option<String>)> { self.calls.lock().unwrap().clone() }
}
impl Opener for FakeOpener {
    fn open_path(&self, path: &Path, app: Option<&str>) -> Result<(), AppError> {
        self.calls.lock().unwrap().push((path.to_path_buf(),app.map(str::to_owned)));
        Ok(())
    }
    fn open_url(&self, _url: &str) -> Result<(), AppError> { Ok(()) }
}
fn open(t: &TestRepo) -> Opened {
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let data = TestRepo::empty();
    service.bind_data_dir(data.root.clone()).unwrap();
    let repo = service.add_and_open(&t.root).unwrap();
    Opened { service, repo, _home: home, _data: data }
}
fn find_file<'a>(files: &'a [ChangeFile], path: &str) -> &'a ChangeFile {
    files.iter().find(|f| f.to.as_ref().is_some_and(|s| s.display_path == path) || f.from.as_ref().is_some_and(|s| s.display_path == path))
        .unwrap_or_else(|| panic!("missing change file {path}"))
}

#[test]
fn latin1_patch_decoded_with_setting() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n");
    t.commit("base");
    t.write(b"tracked", b"caf\xe9\n");
    t.write(b"untracked", b"caf\xe9\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let tracked = find_file(&details.files, "tracked");
    let untracked = find_file(&details.files, "untracked");
    for file in [tracked, untracked] {
        let diff = o.diff(&graph.query_id, &details.details_id, &file.file_id);
        assert_eq!(diff.status, DiffStatus::UnsupportedEncoding);
        assert_eq!(diff.patch, None, "default UTF-8 must not produce a patch");
    }
    o.set_file_encoding("latin1");
    for file in [tracked, untracked] {
        let diff = o.diff(&graph.query_id, &details.details_id, &file.file_id);
        assert_eq!(diff.status, DiffStatus::Text);
        let patch = diff.patch.expect("latin1 patch");
        assert!(patch.contains("+café"), "{patch}");
    }
}

#[test]
fn content_both_sides() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"keep.txt", b"keep\n");
    t.write(b"a.txt", b"one\n");
    let base = t.commit("base");
    t.write(b"a.txt", b"two\n");
    t.write(b"new.txt", b"new\n");
    let second = t.commit("change");
    let old_blob = t.oid("HEAD^:a.txt");
    let new_blob = t.oid("HEAD:a.txt");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: second.clone() });
    let file = find_file(&details.files, "a.txt");
    let from = o.content(&graph.query_id, &details.details_id, &file.file_id, FileSideKind::From);
    assert_eq!(from.status, DiffStatus::Text);
    assert_eq!(from.content.as_deref(), Some("one\n"));
    assert_eq!(from.object_oid.as_deref(), Some(old_blob.as_str()));
    assert_eq!(from.display_path, "a.txt");
    let to = o.content(&graph.query_id, &details.details_id, &file.file_id, FileSideKind::To);
    assert_eq!(to.status, DiffStatus::Text);
    assert_eq!(to.content.as_deref(), Some("two\n"));
    assert_eq!(to.object_oid.as_deref(), Some(new_blob.as_str()));
    assert_eq!(to.display_path, "a.txt");
    let added = find_file(&details.files, "new.txt");
    assert_eq!(o.content_result(&graph.query_id, &details.details_id, &added.file_id, FileSideKind::From).unwrap_err().code, ErrorCode::InvalidRequest);
    // Range sides from a two-commit comparison carry the same per-side OIDs.
    let compared = o.details(&graph.query_id, ChangeTarget::Compare {
        from: CompareEnd::Commit { oid: base }, to: CompareEnd::Commit { oid: second },
    });
    let ranged = find_file(&compared.files, "a.txt");
    let range_from = o.content(&graph.query_id, &compared.details_id, &ranged.file_id, FileSideKind::From);
    let range_to = o.content(&graph.query_id, &compared.details_id, &ranged.file_id, FileSideKind::To);
    assert_eq!(range_from.content.as_deref(), Some("one\n"));
    assert_eq!(range_from.object_oid.as_deref(), Some(old_blob.as_str()));
    assert_eq!(range_to.content.as_deref(), Some("two\n"));
    assert_eq!(range_to.object_oid.as_deref(), Some(new_blob.as_str()));
}

#[test]
fn content_worktree_side() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked.txt", b"one\n");
    t.commit("base");
    t.write(b"tracked.txt", b"two\n");
    t.write(b"untracked.txt", b"u\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let tracked = find_file(&details.files, "tracked.txt");
    let from = o.content(&graph.query_id, &details.details_id, &tracked.file_id, FileSideKind::From);
    assert_eq!(from.content.as_deref(), Some("one\n"));
    assert!(from.object_oid.is_some());
    let to = o.content(&graph.query_id, &details.details_id, &tracked.file_id, FileSideKind::To);
    assert_eq!(to.status, DiffStatus::Text);
    assert_eq!(to.content.as_deref(), Some("two\n"));
    assert_eq!(to.object_oid, None);
    let untracked = find_file(&details.files, "untracked.txt");
    let disk = o.content(&graph.query_id, &details.details_id, &untracked.file_id, FileSideKind::To);
    assert_eq!(disk.status, DiffStatus::Text);
    assert_eq!(disk.content.as_deref(), Some("u\n"));
    assert_eq!(disk.object_oid, None);
    assert_eq!(o.content_result(&graph.query_id, &details.details_id, &untracked.file_id, FileSideKind::From).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn content_binary_large_and_submodule() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base.txt", b"base\n");
    let base = t.commit("base");
    t.write(b"binary.bin", b"a\0b\n");
    t.write(b"large.bin", &vec![b'x'; 2 * 1024 * 1024 + 1]);
    t.git(&["add", "--all"]);
    t.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{base},sub")]);
    t.git(&["commit", "-m", "objects"]);
    let commit = t.oid("HEAD");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let binary = find_file(&details.files, "binary.bin");
    let binary_result = o.content(&graph.query_id, &details.details_id, &binary.file_id, FileSideKind::To);
    assert_eq!(binary_result.status, DiffStatus::Binary);
    assert_eq!(binary_result.content, None);
    let large = find_file(&details.files, "large.bin");
    let large_result = o.content(&graph.query_id, &details.details_id, &large.file_id, FileSideKind::To);
    assert_eq!(large_result.status, DiffStatus::TooLarge);
    assert_eq!(large_result.content, None);
    let submodule = find_file(&details.files, "sub");
    let submodule_result = o.content(&graph.query_id, &details.details_id, &submodule.file_id, FileSideKind::To);
    assert_eq!(submodule_result.status, DiffStatus::Submodule);
    assert_eq!(submodule_result.content, None);
    assert_eq!(submodule_result.object_oid.as_deref(), Some(base.as_str()));
}

#[test]
fn content_latin1_and_bad_label() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"caf.txt", b"caf\xe9\n");
    let commit = t.commit("latin1");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "caf.txt");
    o.set_file_encoding("latin1");
    let latin1 = o.content(&graph.query_id, &details.details_id, &file.file_id, FileSideKind::To);
    assert_eq!(latin1.status, DiffStatus::Text);
    assert_eq!(latin1.content.as_deref(), Some("café\n"));
    o.set_file_encoding("no-such-enc");
    let bad = o.content(&graph.query_id, &details.details_id, &file.file_id, FileSideKind::To);
    assert_eq!(bad.status, DiffStatus::UnsupportedEncoding);
    assert_eq!(bad.content, None);
}

#[test]
fn file_path_absolute_relative_non_utf8() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    let a_blob = t.blob(b"a\n");
    let e_blob = t.blob(b"e\n");
    let dir = t.tree(&[(b"a.txt", "100644", &a_blob)]);
    let root = t.tree(&[(b"dir", "040000", &dir), (b"caf\xe9.txt", "100644", &e_blob)]);
    let commit = t.commit_object(&root, &[]);
    t.git(&["symbolic-ref", "HEAD", "refs/heads/main"]);
    t.git(&["update-ref", "refs/heads/main", &commit]);
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "dir/a.txt");
    let relative = o.path(&graph.query_id, &details.details_id, &file.file_id, false);
    assert_eq!(relative.path, "dir/a.txt");
    assert_eq!(relative.path_encoding, PathEncoding::Utf8);
    let absolute = o.path(&graph.query_id, &details.details_id, &file.file_id, true);
    let mut expected = t.root.as_os_str().as_bytes().to_vec();
    expected.extend_from_slice(b"/dir/a.txt");
    assert_eq!(absolute.path.as_bytes(), expected);
    assert_eq!(absolute.path_encoding, PathEncoding::Utf8);
    let (escaped, encoding) = treering_core::git::display_bytes(b"caf\xe9.txt");
    assert_eq!(encoding, PathEncoding::EscapedBytes);
    let non_utf8 = find_file(&details.files, &escaped);
    let non_utf8_path = o.path(&graph.query_id, &details.details_id, &non_utf8.file_id, false);
    assert_eq!(non_utf8_path.path, escaped);
    assert_eq!(non_utf8_path.path_encoding, PathEncoding::EscapedBytes);
}

#[test]
fn file_path_utf8_special_chars_are_literal() {
    struct RelocatedRepo { t: TestRepo, original: std::path::PathBuf }
    impl Drop for RelocatedRepo {
        fn drop(&mut self) {
            if self.t.root != self.original {
                let _ = std::fs::rename(&self.t.root, &self.original);
                self.t.root = self.original.clone();
            }
        }
    }
    let t = TestRepo::new(ObjectFormat::Sha1);
    let fixtures: &[(&[u8], &[u8])] = &[
        (b"back\\slash.txt", b"backslash\n"),
        (b"new\nline.txt", b"newline\n"),
        (b"tab\tchar.txt", b"tab\n"),
    ];
    for (path, body) in fixtures { t.write(path, body); }
    let commit = t.commit("special");
    let original = t.root.clone();
    let name = original.file_name().unwrap().to_string_lossy().into_owned();
    let special = original.with_file_name(format!("{name}-root\\dir\nline\ttab"));
    std::fs::rename(&original, &special).unwrap();
    let repo = RelocatedRepo { t: { let mut t = t; t.root = special.clone(); t }, original };
    {
        let o = open(&repo.t);
        let graph = o.load();
        let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
        for (raw, body) in fixtures {
            let display = treering_core::git::display_bytes(raw).0;
            let file = find_file(&details.files, &display);
            let relative = o.path(&graph.query_id, &details.details_id, &file.file_id, false);
            assert_eq!(relative.path_encoding, PathEncoding::Utf8);
            assert_eq!(relative.path.as_bytes(), *raw);
            assert_eq!(std::fs::read(repo.t.root.join(&relative.path)).unwrap(), *body);
            let absolute = o.path(&graph.query_id, &details.details_id, &file.file_id, true);
            let mut expected = repo.t.root.as_os_str().as_bytes().to_vec();
            expected.push(b'/');
            expected.extend_from_slice(raw);
            assert_eq!(absolute.path_encoding, PathEncoding::Utf8);
            assert_eq!(absolute.path.as_bytes(), expected);
            assert_eq!(std::fs::read(&absolute.path).unwrap(), *body);
            for result in [relative, absolute] {
                let encoded = serde_json::to_vec(&result).unwrap();
                let roundtrip: FilePathResult = serde_json::from_slice(&encoded).unwrap();
                assert_eq!(roundtrip, result);
            }
        }
    }
}

#[test]
fn working_diff_four_states() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let commit = t.commit("C");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "a.txt").file_id.clone();

    let unchanged = o.working(&graph.query_id, &details.details_id, &file);
    assert_eq!(unchanged.state, WorkingFileState::Unchanged);
    assert_eq!(unchanged.status, DiffStatus::Text);
    assert_eq!(unchanged.patch.as_deref(), Some(""));
    assert_eq!(unchanged.working_path.as_deref(), Some("a.txt"));

    t.write(b"a.txt", b"two\n");
    let modified = o.working(&graph.query_id, &details.details_id, &file);
    assert_eq!(modified.state, WorkingFileState::Modified);
    assert_eq!(modified.status, DiffStatus::Text);
    assert_eq!(modified.working_path.as_deref(), Some("a.txt"));
    let patch = modified.patch.expect("modified patch");
    assert!(patch.contains("-one") && patch.contains("+two"), "{patch}");

    std::fs::remove_file(t.root.join("a.txt")).unwrap();
    let deleted = o.working(&graph.query_id, &details.details_id, &file);
    assert_eq!(deleted.state, WorkingFileState::Deleted);
    assert_eq!(deleted.working_path, None);
    assert_eq!(deleted.status, DiffStatus::Text);
    assert!(deleted.patch.as_deref().is_some_and(|p| p.contains("-one")), "{:?}", deleted.patch);

    t.write(b"a.txt", b"one\n");
    t.git(&["mv", "a.txt", "b.txt"]);
    let renamed = o.working(&graph.query_id, &details.details_id, &file);
    assert_eq!(renamed.state, WorkingFileState::Renamed);
    assert_eq!(renamed.working_path.as_deref(), Some("b.txt"));
    assert_eq!(renamed.status, DiffStatus::Text);
    let patch = renamed.patch.expect("rename patch");
    assert!(patch.contains("rename from a.txt") && patch.contains("rename to b.txt"), "{patch}");
}

#[test]
fn renamed_and_modified_in_worktree() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"line 1\nline 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\n");
    let commit = t.commit("C");
    t.git(&["mv", "a.txt", "b.txt"]);
    t.write(b"b.txt", b"line 1\nchanged 2\nline 3\nline 4\nline 5\nline 6\nline 7\nline 8\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "a.txt").file_id.clone();
    let working = o.working(&graph.query_id, &details.details_id, &file);
    assert_eq!(working.state, WorkingFileState::Renamed);
    assert_eq!(working.working_path.as_deref(), Some("b.txt"));
    assert_eq!(working.status, DiffStatus::Text);
    let patch = working.patch.expect("renamed and modified patch");
    assert!(patch.contains("rename from a.txt") && patch.contains("rename to b.txt"), "{patch}");
    assert!(patch.contains("-line 2") && patch.contains("+changed 2"), "{patch}");
}

#[test]
fn working_diff_rejections() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"keep.txt", b"keep\n");
    t.write(b"gone.txt", b"gone\n");
    t.commit("A");
    std::fs::remove_file(t.root.join("gone.txt")).unwrap();
    let commit = t.commit("C");
    t.write(b"keep.txt", b"changed\n");
    t.write(b"untracked.txt", b"new\n");
    let o = open(&t);
    let graph = o.load();
    let uncommitted = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let tracked = find_file(&uncommitted.files, "keep.txt");
    assert_eq!(o.working_result(&graph.query_id, &uncommitted.details_id, &tracked.file_id).unwrap_err().code, ErrorCode::InvalidRequest);
    let untracked = find_file(&uncommitted.files, "untracked.txt");
    assert_eq!(o.working_result(&graph.query_id, &uncommitted.details_id, &untracked.file_id).unwrap_err().code, ErrorCode::InvalidRequest);
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let deleted_in_commit = find_file(&details.files, "gone.txt");
    assert_eq!(o.working_result(&graph.query_id, &details.details_id, &deleted_in_commit.file_id).unwrap_err().code, ErrorCode::InvalidRequest);
}

enum RootSwap { Directory, Symlink }
struct ReplacedRoot { original: PathBuf, saved: PathBuf, replacement: Option<PathBuf>, symlink: bool }
impl ReplacedRoot {
    fn new(t: &TestRepo, outside: &TestRepo, kind: RootSwap) -> Self {
        let original = t.root.clone();
        let saved = original.with_file_name(format!("{}-saved-root", original.file_name().unwrap().to_string_lossy()));
        std::fs::rename(&original, &saved).unwrap();
        let (replacement, symlink) = match kind {
            RootSwap::Directory => {
                // Move a complete, valid repository into the original root path.
                std::fs::rename(&outside.root, &original).unwrap();
                (Some(outside.root.clone()), false)
            },
            RootSwap::Symlink => {
                std::os::unix::fs::symlink(&outside.root, &original).unwrap();
                (None, true)
            },
        };
        Self { original, saved, replacement, symlink }
    }
}
impl Drop for ReplacedRoot {
    fn drop(&mut self) {
        if self.symlink { let _ = std::fs::remove_file(&self.original); }
        else if let Some(replacement) = &self.replacement { let _ = std::fs::rename(&self.original, replacement); }
        else { let _ = std::fs::remove_dir_all(&self.original); }
        let _ = std::fs::rename(&self.saved, &self.original);
    }
}
fn assert_open_rejects_replaced_root(kind: RootSwap) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"inside\n");
    let commit = t.commit("C");
    let outside = TestRepo::new(ObjectFormat::Sha1);
    outside.write(b"a", b"outside\n");
    outside.commit("outside");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "a").file_id.clone();
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    let _swap = ReplacedRoot::new(&t, &outside, kind);
    let e = o.open_result(&graph.query_id, &details.details_id, &file).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged);
    assert_eq!(e.request_id, "open");
    assert!(e.message.contains("select it again"), "{}", e.message);
    assert!(opener.calls().is_empty(), "opener ran for a replaced repository root");
    let stale = o.open_result(&graph.query_id, &details.details_id, &file).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleSession);

    // A new legitimate selection on the same service must open normally.
    let fresh = TestRepo::new(ObjectFormat::Sha1);
    fresh.write(b"b", b"fresh\n");
    let fresh_commit = fresh.commit("fresh");
    let repo = o.service.add_and_open(&fresh.root).unwrap();
    let fresh_graph = o.service.load_graph(LoadGraphRequest::Load {
        request_id: "g2".into(), repo_id: repo.repo_id.clone(), selection: GraphSelection::All, options: graph_options(), count: 100,
    }).unwrap();
    let fresh_details = o.service.get_change_details(ChangeDetailsRequest {
        request_id: "d2".into(), repo_id: repo.repo_id.clone(), query_id: fresh_graph.query_id.clone(),
        target: ChangeTarget::Commit { oid: fresh_commit },
    }).unwrap();
    let fresh_file = find_file(&fresh_details.files, "b").file_id.clone();
    o.service.open_file(OpenFileRequest {
        request_id: "open2".into(), repo_id: repo.repo_id.clone(), query_id: fresh_graph.query_id.clone(),
        details_id: fresh_details.details_id.clone(), file_id: fresh_file,
    }).unwrap();
    assert_eq!(opener.calls(), vec![(fresh.root.join("b"), None)]);
}
#[test]
fn open_file_rejects_replaced_root() { assert_open_rejects_replaced_root(RootSwap::Directory); }
#[test]
fn open_file_rejects_symlink_root() { assert_open_rejects_replaced_root(RootSwap::Symlink); }

#[test]
fn open_file_deleted_worktree_side_uses_disk_path() {
    // A staged deletion detail keeps only the left side; recreating the same
    // path as untracked must still open the file that now exists on disk.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("C");
    let o = open(&t);
    let graph = o.load();
    t.git(&["rm", "a"]);
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "a");
    assert!(file.to.is_none());
    let file = file.file_id.clone();
    t.write(b"a", b"recreated\n");
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    assert_eq!(o.open_handle(&graph.query_id, &details.details_id, &file), OpenedResult { opened: true });
    assert_eq!(opener.calls(), vec![(t.root.join("a"), None)]);

    // The same rule applies when a deletion detail was obtained and the file
    // is later restored from the index.
    let restored = TestRepo::new(ObjectFormat::Sha1);
    restored.write(b"b", b"one\n");
    restored.commit("C");
    let o = open(&restored);
    let graph = o.load();
    std::fs::remove_file(restored.root.join("b")).unwrap();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "b");
    assert!(file.to.is_none());
    let file = file.file_id.clone();
    restored.git(&["checkout", "--", "b"]);
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    assert_eq!(o.open_handle(&graph.query_id, &details.details_id, &file), OpenedResult { opened: true });
    assert_eq!(opener.calls(), vec![(restored.root.join("b"), None)]);
}

#[test]
fn working_diff_rejects_literal_directory_children() {
    for (name, body) in [("child.bin", b"\0binary child\n".as_slice()), ("child.txt", b"unrelated text child\n")] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\nline two\n");
        let commit = t.commit("C");
        let o = open(&t);
        let graph = o.load();
        let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
        let file = find_file(&details.files, "a").file_id.clone();
        t.git(&["mv", "a", "b"]);
        let child = format!("a/{name}");
        t.write(child.as_bytes(), body);
        t.git(&["add", &child]);
        let e = o.working_result(&graph.query_id, &details.details_id, &file).unwrap_err();
        assert_eq!(e.code, ErrorCode::DiffMismatch, "{name}");
    }
}

fn base_commit(t: &TestRepo) {
    t.write(b"base.txt", b"base\n");
    t.commit("base");
}
fn untracked_target(t: &TestRepo, path: &str) -> (Opened, String, String, String) {
    let o = open(t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, path).file_id.clone();
    (o, graph.query_id, details.details_id, file)
}
fn assert_default_app_rejects(t: &TestRepo, path: &str) {
    let (o, query_id, details_id, file_id) = untracked_target(t, path);
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    let e = o.open_result(&query_id, &details_id, &file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidFile, "{path}");
    assert_eq!(e.message, "这个文件可能会被系统直接运行，已拒绝打开。可在设置里指定打开文件的应用。", "{path}");
    assert!(opener.calls().is_empty(), "opener ran for {path}");
}
fn link(t: &TestRepo, path: &[u8], target: &Path) {
    let mut p = t.root.clone();
    for part in path.split(|b| *b == b'/') { p.push(std::ffi::OsStr::from_bytes(part)); }
    std::os::unix::fs::symlink(target, p).unwrap();
}

#[test]
fn open_file_default_rejects_command_extension_without_exec_bit() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.write(b"run.command", b"echo hi\n");
    assert_default_app_rejects(&t, "run.command");
}

#[test]
fn open_file_default_rejects_executable_mode() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.executable(b"tool", b"#!/bin/sh\necho hi\n");
    assert_default_app_rejects(&t, "tool");
}

#[test]
fn open_file_default_rejects_uppercase_terminal_extension() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.write(b"X.TERMINAL", b"not really\n");
    assert_default_app_rejects(&t, "X.TERMINAL");
}

#[test]
fn open_file_default_rejects_symlink_to_executable_file() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    let tool = t.executable(b"tool", b"#!/bin/sh\necho hi\n");
    link(&t, b"innocent.txt", &tool);
    assert_default_app_rejects(&t, "innocent.txt");
}

#[test]
fn open_file_default_rejects_symlink_to_app_directory() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    std::fs::create_dir(t.root.join("Foo.app")).unwrap();
    link(&t, b"launcher", &t.root.join("Foo.app"));
    assert_default_app_rejects(&t, "launcher");
}

#[test]
fn open_file_default_rejects_symlink_to_dangerous_real_path() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.write(b"payload.command", b"echo hi\n");
    link(&t, b"harmless.txt", &t.root.join("payload.command"));
    assert_default_app_rejects(&t, "harmless.txt");
}

#[test]
fn open_file_default_rejects_dangling_symlink() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    link(&t, b"missing.txt", &t.root.join("gone.txt"));
    assert_default_app_rejects(&t, "missing.txt");
}

#[test]
fn open_file_default_opens_plain_text_once() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.write(b"readme.txt", b"hello\n");
    let (o, query_id, details_id, file_id) = untracked_target(&t, "readme.txt");
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    assert_eq!(o.open_handle(&query_id, &details_id, &file_id), OpenedResult { opened: true });
    assert_eq!(opener.calls(), vec![(t.root.join("readme.txt"), None)]);
}

#[test]
fn open_file_configured_app_skips_default_app_checks() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    base_commit(&t);
    t.write(b"run.command", b"echo hi\n");
    let (o, query_id, details_id, file_id) = untracked_target(&t, "run.command");
    o.set_open_file_app("TextEdit");
    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    assert_eq!(o.open_handle(&query_id, &details_id, &file_id), OpenedResult { opened: true });
    assert_eq!(opener.calls(), vec![(t.root.join("run.command"), Some("TextEdit".into()))]);
}

#[test]
fn open_file_paths() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let commit = t.commit("C");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: commit });
    let file = find_file(&details.files, "a.txt").file_id.clone();

    assert_eq!(o.open_result(&graph.query_id, &details.details_id, &file).unwrap_err().code, ErrorCode::NotConfigured);

    let opener = Arc::new(FakeOpener::default());
    o.service.set_opener(opener.clone());
    assert_eq!(o.open_handle(&graph.query_id, &details.details_id, &file), OpenedResult { opened: true });
    let calls = opener.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, t.root.join("a.txt"));
    assert!(calls[0].0.is_absolute());
    assert_eq!(calls[0].1, None);

    t.git(&["mv", "a.txt", "b.txt"]);
    assert_eq!(o.open_handle(&graph.query_id, &details.details_id, &file), OpenedResult { opened: true });
    let calls = opener.calls();
    assert_eq!(calls[1].0, t.root.join("b.txt"));
    assert!(calls[1].0.is_absolute());
    assert_eq!(calls[1].1, None);

    std::fs::remove_file(t.root.join("b.txt")).unwrap();
    assert_eq!(o.open_result(&graph.query_id, &details.details_id, &file).unwrap_err().code, ErrorCode::InvalidFile);

    t.write(b"a.txt", b"one\n");
    o.set_open_file_app("TextEdit");
    assert_eq!(o.open_handle(&graph.query_id, &details.details_id, &file), OpenedResult { opened: true });
    let calls = opener.calls();
    assert_eq!(calls[2].0, t.root.join("a.txt"));
    assert_eq!(calls[2].1.as_deref(), Some("TextEdit"));
}
