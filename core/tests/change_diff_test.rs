mod common;

use std::time::Instant;
use common::{git_binary, graph_options, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::types::*;

struct Opened { service: TestService, repo: RepoInfo, _home: TestRepo }
impl Opened {
    fn load(&self) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::Load {
            request_id: "g".into(), repo_id: self.repo.repo_id.clone(), selection: GraphSelection::All, options: graph_options(), count: 100,
        }).unwrap()
    }
    fn details(&self, query_id: &str, target: ChangeTarget) -> ChangeDetailsResult {
        self.details_result(query_id, target).unwrap()
    }
    fn details_result(&self, query_id: &str, target: ChangeTarget) -> Result<ChangeDetailsResult, AppError> {
        self.service.get_change_details(ChangeDetailsRequest {
            request_id: "d".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), target,
        })
    }
    fn diff(&self, query_id: &str, details_id: &str, file_id: &str) -> ChangeDiffResult {
        self.diff_result(query_id, details_id, file_id).unwrap()
    }
    fn diff_result(&self, query_id: &str, details_id: &str, file_id: &str) -> Result<ChangeDiffResult, AppError> {
        self.service.get_change_diff(ChangeDiffRequest {
            request_id: "f".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), details_id: details_id.into(), file_id: file_id.into(),
        })
    }
}
fn open(t: &TestRepo) -> Opened {
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    Opened { service, repo, _home: home }
}
fn find_file<'a>(files: &'a [ChangeFile], path: &str) -> &'a ChangeFile {
    files.iter().find(|f| f.to.as_ref().is_some_and(|s| s.display_path == path) || f.from.as_ref().is_some_and(|s| s.display_path == path))
        .unwrap_or_else(|| panic!("missing change file {path}"))
}
fn stash_node(result: &GraphResult) -> (&GraphCommit, &GraphStash) {
    let node = result.commits.iter().find(|c| c.stash.is_some()).expect("stash node");
    (node, node.stash.as_ref().unwrap())
}

#[test]
fn stash_two_part_diffs() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"mod", b"one\n"); t.write(b"keep", b"same\n"); t.commit("base");
    t.write(b"mod", b"two\n");
    t.write(b"added", b"new\n"); t.git(&["add", "added"]);
    t.write(b"loose", b"untracked\n");
    t.git(&["stash", "push", "--include-untracked", "-m", "stash"]);
    let o = open(&t);
    let graph = o.load();
    let (_, stash) = stash_node(&graph);
    let details = o.details(&graph.query_id, ChangeTarget::Stash { stash_id: stash.stash_id.clone() });
    let tracked = find_file(&details.files, "mod");
    let tracked_diff = o.diff(&graph.query_id, &details.details_id, &tracked.file_id);
    assert_eq!(tracked_diff.status, DiffStatus::Text);
    let patch = tracked_diff.patch.expect("tracked stash patch");
    assert!(patch.contains("diff --git a/mod b/mod"), "{patch}");
    assert!(patch.contains("-one") && patch.contains("+two"), "{patch}");
    let loose = find_file(&details.files, "loose");
    assert_eq!(loose.status, ChangeFileStatus::U);
    let loose_diff = o.diff(&graph.query_id, &details.details_id, &loose.file_id);
    assert_eq!(loose_diff.status, DiffStatus::Text);
    let patch = loose_diff.patch.expect("untracked stash patch");
    assert!(patch.contains("diff --git a/loose b/loose"), "{patch}");
    assert!(patch.contains("+untracked"), "{patch}");
}

#[test]
fn uncommitted_diff_statuses() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"text", b"one\n");
    t.write(b"binary", b"\0base");
    t.write(b"big", b"base\n");
    t.write(b"latin", b"ok\n");
    t.commit("base");
    t.write(b"text", b"two\n");
    t.write(b"binary", b"\0changed");
    t.write(b"big", &vec![b'x'; 3 * 1024 * 1024]);
    t.write(b"latin", b"caf\xe9\n");
    let target = t.oid("HEAD");
    t.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{target},sub")]);
    t.write(b"sub/placeholder", b"x\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let text = o.diff(&graph.query_id, &details.details_id, &find_file(&details.files, "text").file_id);
    assert_eq!(text.status, DiffStatus::Text);
    assert!(text.patch.as_deref().is_some_and(|p| p.contains("-one") && p.contains("+two")));
    let binary = o.diff(&graph.query_id, &details.details_id, &find_file(&details.files, "binary").file_id);
    assert_eq!(binary.status, DiffStatus::Binary);
    assert_eq!(binary.patch, None);
    let big = o.diff(&graph.query_id, &details.details_id, &find_file(&details.files, "big").file_id);
    assert_eq!(big.status, DiffStatus::TooLarge);
    assert_eq!(big.patch, None);
    let latin = o.diff(&graph.query_id, &details.details_id, &find_file(&details.files, "latin").file_id);
    assert_eq!(latin.status, DiffStatus::UnsupportedEncoding);
    assert_eq!(latin.patch, None);
    let sub = find_file(&details.files, "sub");
    assert_eq!(sub.to.as_ref().unwrap().object_kind, ObjectKind::Gitlink);
    let submodule = o.diff(&graph.query_id, &details.details_id, &sub.file_id);
    assert_eq!(submodule.status, DiffStatus::Submodule);
    assert_eq!(submodule.patch, None);
}

#[test]
fn uncommitted_changed_after_details_is_mismatch() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"f", b"one\n"); t.commit("base");
    t.write(b"f", b"two\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "f");
    t.write(b"f", b"two\nthree\n");
    assert_eq!(o.diff_result(&graph.query_id, &details.details_id, &file.file_id).unwrap_err().code, ErrorCode::DiffMismatch);
}

#[test]
fn untracked_patch_exact_bytes() {
    use std::os::unix::fs::symlink;
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    t.write(b"n", b"a\nb");
    t.write(b"empty", b"");
    t.executable(b"exec", b"#!/bin/sh\n");
    symlink("target", t.root.join("link")).unwrap();
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let d = |path: &str| {
        let file = find_file(&details.files, path);
        let result = o.diff(&graph.query_id, &details.details_id, &file.file_id);
        assert_eq!(result.status, DiffStatus::Text, "{path}");
        result.patch.unwrap()
    };
    assert_eq!(d("n"), "diff --git a/n b/n\nnew file mode 100644\n--- /dev/null\n+++ b/n\n@@ -0,0 +1,2 @@\n+a\n+b\n\\ No newline at end of file\n");
    assert_eq!(d("empty"), "diff --git a/empty b/empty\nnew file mode 100644\n--- /dev/null\n+++ b/empty\n");
    assert_eq!(d("exec"), "diff --git a/exec b/exec\nnew file mode 100755\n--- /dev/null\n+++ b/exec\n@@ -0,0 +1,1 @@\n+#!/bin/sh\n");
    assert_eq!(d("link"), "diff --git a/link b/link\nnew file mode 120000\n--- /dev/null\n+++ b/link\n@@ -0,0 +1,1 @@\n+target\n\\ No newline at end of file\n");
}

#[test]
fn untracked_patch_quotes_paths_like_git() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    t.write(b"caf\xc3\xa9 \"q\".txt", b"x\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = details.files.iter().find(|f| f.status == ChangeFileStatus::U).expect("untracked");
    let diff = o.diff(&graph.query_id, &details.details_id, &file.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    let patch = diff.patch.unwrap();
    let mut lines = patch.lines();
    assert_eq!(lines.next(), Some(r#"diff --git "a/caf\303\251 \"q\".txt" "b/caf\303\251 \"q\".txt""#));
    assert_eq!(lines.next(), Some("new file mode 100644"));
    assert_eq!(lines.next(), Some("--- /dev/null"));
    assert_eq!(lines.next(), Some(r#"+++ "b/caf\303\251 \"q\".txt""#));
    assert!(patch.contains("+x"));
}

#[test]
fn untracked_huge_sparse_file_is_too_large() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    let huge = std::fs::File::create(t.root.join("huge")).unwrap();
    huge.set_len(1 << 30).unwrap();
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "huge");
    let started = Instant::now();
    let diff = o.diff(&graph.query_id, &details.details_id, &file.file_id);
    assert_eq!(diff.status, DiffStatus::TooLarge);
    assert_eq!(diff.patch, None);
    assert!(started.elapsed().as_secs() < 2, "sparse file was read instead of rejected by metadata size");
}

#[test]
fn untracked_changed_is_mismatch() {
    use std::os::unix::fs::symlink;
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    t.write(b"added", b"content\n");
    t.write(b"swapped", b"content\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let added = find_file(&details.files, "added");
    t.git(&["add", "added"]);
    assert_eq!(o.diff_result(&graph.query_id, &details.details_id, &added.file_id).unwrap_err().code, ErrorCode::DiffMismatch);
    let swapped = find_file(&details.files, "swapped");
    std::fs::remove_file(t.root.join("swapped")).unwrap();
    symlink("elsewhere", t.root.join("swapped")).unwrap();
    assert_eq!(o.diff_result(&graph.query_id, &details.details_id, &swapped.file_id).unwrap_err().code, ErrorCode::DiffMismatch);
}

#[test]
fn untracked_parent_symlink_escape_rejected() {
    use std::os::unix::fs::symlink;
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    t.write(b"dir/file", b"inside\n");
    let outside = TestRepo::empty();
    outside.write(b"file", b"outside\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "dir/file");
    std::fs::rename(t.root.join("dir"), t.root.join("dir-saved")).unwrap();
    symlink(&outside.root, t.root.join("dir")).unwrap();
    assert_eq!(o.diff_result(&graph.query_id, &details.details_id, &file.file_id).unwrap_err().code, ErrorCode::InvalidFile);
}

#[test]
fn worktree_core_worktree_redirect_is_rejected_and_revoked() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.commit("base");
    t.write(b"tracked", b"two\n");
    let outside = TestRepo::empty();
    outside.write(b"tracked", b"SECRET_OUTSIDE_ROOT\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "tracked");
    t.git(&["config", "core.worktree", outside.root.to_str().unwrap()]);
    let e = o.diff_result(&graph.query_id, &details.details_id, &file.file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged);
    assert_eq!(e.request_id, "f");
    assert!(e.message.contains("select it again"), "{}", e.message);
    assert!(!e.message.contains("SECRET_OUTSIDE_ROOT"), "{}", e.message);
    let e = o.details_result(&graph.query_id, ChangeTarget::Uncommitted).unwrap_err();
    assert_eq!(e.code, ErrorCode::StaleSession);
}

#[test]
fn metadata_replacement_rejects_worktree_diff_and_revokes() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.commit("base");
    t.write(b"tracked", b"two\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "tracked");
    t.replace_metadata_directory();
    let e = o.diff_result(&graph.query_id, &details.details_id, &file.file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged);
    assert_eq!(e.request_id, "f");
    assert!(e.message.contains("select it again"), "{}", e.message);
    let e = o.details_result(&graph.query_id, ChangeTarget::Uncommitted).unwrap_err();
    assert_eq!(e.code, ErrorCode::StaleSession);
}

#[test]
fn metadata_replacement_rejects_untracked_diff_and_revokes() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n"); t.commit("base");
    t.write(b"loose", b"loose\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let file = find_file(&details.files, "loose");
    t.replace_metadata_directory();
    let e = o.diff_result(&graph.query_id, &details.details_id, &file.file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged);
    assert_eq!(e.request_id, "f");
    assert!(e.message.contains("select it again"), "{}", e.message);
    let e = o.details_result(&graph.query_id, ChangeTarget::Uncommitted).unwrap_err();
    assert_eq!(e.code, ErrorCode::StaleSession);
}

#[test]
fn ordinary_diff_mismatch_keeps_authorization() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.write(b"other", b"base\n"); t.commit("base");
    t.write(b"tracked", b"two\n"); t.write(b"other", b"changed\n"); t.write(b"loose", b"loose\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let tracked = find_file(&details.files, "tracked");
    let other = find_file(&details.files, "other");
    let loose = find_file(&details.files, "loose");
    t.write(b"tracked", b"two\nthree\n");
    let e = o.diff_result(&graph.query_id, &details.details_id, &tracked.file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::DiffMismatch);
    assert_eq!(e.request_id, "f");
    assert_eq!(o.diff(&graph.query_id, &details.details_id, &other.file_id).status, DiffStatus::Text);
    assert_eq!(o.diff(&graph.query_id, &details.details_id, &loose.file_id).status, DiffStatus::Text);
    let refreshed = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    assert_ne!(refreshed.details_id, details.details_id);
}

#[test]
fn ordinary_git_failure_keeps_authorization() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.write(b"other", b"base\n"); t.commit("base");
    t.write(b"tracked", b"two\n"); t.write(b"other", b"changed\n");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let tracked = find_file(&details.files, "tracked");
    let other = find_file(&details.files, "other");
    let index = t.root.join(".git/index");
    let saved = std::fs::read(&index).unwrap();
    std::fs::remove_file(&index).unwrap();
    std::fs::create_dir(&index).unwrap();
    let e = o.diff_result(&graph.query_id, &details.details_id, &tracked.file_id).unwrap_err();
    assert_eq!(e.code, ErrorCode::GitFailed);
    assert_eq!(e.request_id, "f");
    std::fs::remove_dir(&index).unwrap();
    std::fs::write(&index, saved).unwrap();
    assert_eq!(o.diff(&graph.query_id, &details.details_id, &other.file_id).status, DiffStatus::Text);
}
