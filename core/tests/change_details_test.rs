mod common;

use common::{git_binary, graph_options, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::types::*;

struct Opened { service: TestService, repo: RepoInfo, _home: TestRepo }
impl Opened {
    fn load(&self, options: GraphOptions) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::Load {
            request_id: "g".into(), repo_id: self.repo.repo_id.clone(), selection: GraphSelection::All, options, count: 100,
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
fn raw_commit(t: &TestRepo, tree: &str, parents: &[&str], author: (&str, &str, i64), committer: (&str, &str, i64), body: &str) -> String {
    let mut bytes = format!("tree {tree}\n").into_bytes();
    for parent in parents { bytes.extend_from_slice(format!("parent {parent}\n").as_bytes()); }
    bytes.extend_from_slice(format!("author {} <{}> {} +0000\ncommitter {} <{}> {} +0000\n\n{body}", author.0, author.1, author.2, committer.0, committer.1, committer.2).as_bytes());
    let oid = t.plumbing(&["hash-object", "-w", "-t", "commit", "--stdin"], &bytes);
    t.git(&["update-ref", "HEAD", &oid]);
    oid
}
fn find_file<'a>(files: &'a [ChangeFile], path: &str) -> &'a ChangeFile {
    files.iter().find(|f| f.to.as_ref().is_some_and(|s| s.display_path == path) || f.from.as_ref().is_some_and(|s| s.display_path == path))
        .unwrap_or_else(|| panic!("missing change file {path}: {:?}", files.iter().map(|f| (&f.status, f.from.as_ref().map(|s| &s.display_path), f.to.as_ref().map(|s| &s.display_path))).collect::<Vec<_>>()))
}
fn stash_node(result: &GraphResult) -> (&GraphCommit, &GraphStash) {
    let node = result.commits.iter().find(|c| c.stash.is_some()).expect("stash node");
    (node, node.stash.as_ref().unwrap())
}

#[test]
fn commit_details_include_committer_fields() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let root = t.commit("base");
    let tree = t.oid("HEAD^{tree}");
    let oid = raw_commit(&t, &tree, &[&root], ("Author A", "author@example.invalid", 1_700_000_000), ("Committer C", "committer@example.invalid", 1_700_000_001), "subject\n\nbody paragraph\n");
    let o = open(&t);
    let graph = o.load(graph_options());
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: oid.clone() });
    assert_eq!(details.details_id.starts_with("details2_"), true);
    assert_eq!(details.target, ResolvedChangeTarget::Commit { oid: oid.clone() });
    let commit = details.commit.expect("commit info");
    assert_eq!(commit.hash, oid);
    assert_eq!(commit.parents, vec![root]);
    assert_eq!(commit.author, "Author A");
    assert_eq!(commit.author_email, "author@example.invalid");
    assert_eq!(commit.author_date, 1_700_000_000);
    assert_eq!(commit.committer, "Committer C");
    assert_eq!(commit.committer_email, "committer@example.invalid");
    assert_eq!(commit.committer_date, 1_700_000_001);
    assert_eq!(commit.body, "subject\n\nbody paragraph\n");
    assert_eq!(commit.signature, None);
    assert_eq!(details.code_review, None);
}

#[test]
fn commit_details_mailmap_override() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let root = t.commit("base");
    let tree = t.oid("HEAD^{tree}");
    raw_commit(&t, &tree, &[&root], ("Author A", "author@example.invalid", 10), ("Committer C", "committer@example.invalid", 20), "subject\n");
    t.write(b".mailmap", b"Mapped Author <mapped-author@example.invalid> <author@example.invalid>\nMapped Committer <mapped-committer@example.invalid> <committer@example.invalid>\n");
    let o = open(&t);
    let mut options = graph_options(); options.use_mailmap = true;
    let graph = o.load(options);
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: t.oid("HEAD") });
    let commit = details.commit.expect("commit info");
    assert_eq!(commit.author, "Mapped Author");
    assert_eq!(commit.author_email, "mapped-author@example.invalid");
    assert_eq!(commit.committer, "Mapped Committer");
    assert_eq!(commit.committer_email, "mapped-committer@example.invalid");
    assert_eq!(commit.author_date, 10);
    assert_eq!(commit.committer_date, 20);
}

#[test]
fn empty_user_email_commit_with_mailmap_details() {
    use std::process::{Command, Stdio};
    let t = TestRepo::new(ObjectFormat::Sha1);
    let mut cmd = Command::new(git_binary());
    cmd.current_dir(&t.root);
    for (key, _) in std::env::vars_os() { if key.as_encoded_bytes().starts_with(b"GIT_") { cmd.env_remove(key); } }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1").env("GIT_TERMINAL_PROMPT", "0").env("LC_ALL", "C");
    let output = cmd.args(["-c", "user.name=Empty", "-c", "user.email=", "commit", "--allow-empty", "-m", "Empty email commit"])
        .stdin(Stdio::null()).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(t.try_git(&["fsck", "--strict"]).0, 0);
    let oid = t.oid("HEAD");
    let o = open(&t);
    let mut options = graph_options(); options.use_mailmap = true;
    let graph = o.load(options);
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: oid.clone() });
    let commit = details.commit.expect("commit info");
    assert_eq!(commit.hash, oid);
    assert_eq!(commit.author, "Empty");
    assert_eq!(commit.author_email, "");
    assert_eq!(commit.committer, "Empty");
    assert_eq!(commit.committer_email, "");
}

#[test]
fn stash_details_tracked_and_untracked() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"mod", b"one\n"); t.write(b"keep", b"same\n"); t.commit("base");
    t.write(b"mod", b"two\n");
    t.write(b"added", b"new file\n"); t.git(&["add", "added"]);
    t.write(b"untracked", b"loose\n");
    t.git(&["stash", "push", "--include-untracked", "-m", "stash one"]);
    let stash_oid = t.oid("refs/stash");
    let base_oid = t.oid("refs/stash^1");
    let untracked_oid = t.oid("refs/stash^3");
    let o = open(&t);
    let graph = o.load(graph_options());
    let (_, stash) = stash_node(&graph);
    let details = o.details(&graph.query_id, ChangeTarget::Stash { stash_id: stash.stash_id.clone() });
    match &details.target {
        ResolvedChangeTarget::Stash { selector, oid, base_oid: base, untracked_oid: untracked, .. } => {
            assert_eq!(selector, "refs/stash@{0}");
            assert_eq!(oid, &stash_oid);
            assert_eq!(base, &base_oid);
            assert_eq!(untracked.as_deref(), Some(untracked_oid.as_str()));
        },
        other => panic!("unexpected target {other:?}"),
    }
    assert_eq!(details.commit.as_ref().unwrap().hash, stash_oid);
    assert_eq!(find_file(&details.files, "mod").status, ChangeFileStatus::M);
    assert_eq!(find_file(&details.files, "added").status, ChangeFileStatus::A);
    let loose = find_file(&details.files, "untracked");
    assert_eq!(loose.status, ChangeFileStatus::U);
    assert_eq!(loose.from, None);
}

#[test]
fn stash_details_use_snapshot_oid_after_external_stash() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"old", b"base\n"); t.write(b"keep", b"base\n"); t.commit("base");
    t.write(b"old", b"stashed A\n");
    t.git(&["stash", "push", "-m", "A"]);
    let original_oid = t.oid("refs/stash");
    let o = open(&t);
    let graph = o.load(graph_options());
    let (_, stash) = stash_node(&graph);
    t.write(b"keep", b"stashed B\n");
    t.git(&["stash", "push", "-m", "B"]);
    assert_ne!(t.oid("refs/stash"), original_oid);
    let details = o.details(&graph.query_id, ChangeTarget::Stash { stash_id: stash.stash_id.clone() });
    match &details.target {
        ResolvedChangeTarget::Stash { oid, .. } => assert_eq!(oid, &original_oid),
        other => panic!("unexpected target {other:?}"),
    }
    assert_eq!(details.files.len(), 1);
    assert_eq!(find_file(&details.files, "old").status, ChangeFileStatus::M);
    assert!(details.files.iter().all(|f| f.to.as_ref().is_none_or(|s| s.display_path != "keep")));
}

#[test]
fn uncommitted_details_full_matrix() {
    use std::os::unix::fs::symlink;
    let t = TestRepo::new(ObjectFormat::Sha1);
    for (path, body) in [(b"staged".as_slice(), b"base\n".as_slice()), (b"unstaged".as_slice(), b"base\n".as_slice()), (b"deleted".as_slice(), b"gone\n".as_slice()), (b"oldname".as_slice(), b"renamed content\n".as_slice())] { t.write(path, body); }
    t.commit("base");
    t.write(b"staged", b"staged change\n"); t.git(&["add", "staged"]);
    t.write(b"unstaged", b"unstaged change\n");
    std::fs::remove_file(t.root.join("deleted")).unwrap();
    t.git(&["mv", "oldname", "newname"]);
    t.write(b"untracked", b"loose\n");
    t.executable(b"untracked-exe", b"#!/bin/sh\n");
    symlink("target", t.root.join("untracked-link")).unwrap();
    let o = open(&t);
    let graph = o.load(graph_options());
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    match &details.target {
        ResolvedChangeTarget::Uncommitted { head_oid } => assert_eq!(head_oid, &t.oid("HEAD")),
        other => panic!("unexpected target {other:?}"),
    }
    assert_eq!(details.commit, None);
    assert_eq!(details.files.len(), 7);
    assert_eq!(find_file(&details.files, "staged").status, ChangeFileStatus::M);
    assert_eq!(find_file(&details.files, "unstaged").status, ChangeFileStatus::M);
    let deleted = find_file(&details.files, "deleted");
    assert_eq!(deleted.status, ChangeFileStatus::D);
    assert_eq!(deleted.to, None);
    let renamed = find_file(&details.files, "newname");
    assert_eq!(renamed.status, ChangeFileStatus::R);
    assert_eq!(renamed.from.as_ref().unwrap().display_path, "oldname");
    for (path, mode) in [("untracked", "100644"), ("untracked-exe", "100755"), ("untracked-link", "120000")] {
        let file = find_file(&details.files, path);
        assert_eq!(file.status, ChangeFileStatus::U);
        assert_eq!(file.from, None);
        assert_eq!(file.to.as_ref().unwrap().mode, mode);
    }
    for file in &details.files {
        if let Some(to) = &file.to { assert_eq!(to.object_oid, None, "worktree side must not expose an object ID for {}", to.display_path); }
    }
}

#[test]
fn uncommitted_without_untracked_option() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.commit("base");
    t.write(b"tracked", b"two\n");
    t.write(b"untracked", b"loose\n");
    let o = open(&t);
    let mut options = graph_options(); options.show_untracked = false;
    let graph = o.load(options);
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    assert_eq!(details.files.len(), 1);
    assert_eq!(find_file(&details.files, "tracked").status, ChangeFileStatus::M);
    assert!(details.files.iter().all(|f| f.status != ChangeFileStatus::U));
}

#[test]
fn uncommitted_unborn_rejected() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"staged", b"one\n"); t.git(&["add", "staged"]);
    let o = open(&t);
    let graph = o.load(graph_options());
    let e = o.details_result(&graph.query_id, ChangeTarget::Uncommitted).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
}

#[test]
fn uncommitted_untracked_truncated() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n"); t.commit("base");
    for i in 0..10_001 { t.write(format!("u{i:05}").as_bytes(), b"x"); }
    let o = open(&t);
    let graph = o.load(graph_options());
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    assert_eq!(details.files.len(), 10_000);
    assert!(details.files.iter().all(|f| f.status == ChangeFileStatus::U));
    assert!(details.warnings.iter().any(|w| w.code == "filesTruncated"), "{:?}", details.warnings);
}

#[test]
fn uncommitted_during_merge_conflict() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"f", b"one\ntwo\n"); t.commit("base");
    let main = t.git(&["symbolic-ref", "--short", "HEAD"]);
    t.git(&["checkout", "-b", "other"]);
    t.write(b"f", b"one\nOTHER\n"); t.commit("other");
    t.git(&["checkout", &main]);
    t.write(b"f", b"one\nMAIN\n"); t.commit("main");
    let (status, _) = t.try_git(&["merge", "other"]);
    assert_ne!(status, 0, "merge must leave a conflict");
    let o = open(&t);
    let graph = o.load(graph_options());
    let details = o.details(&graph.query_id, ChangeTarget::Uncommitted);
    let conflicts = details.files.iter().filter(|f| f.from.as_ref().is_some_and(|s| s.display_path == "f") || f.to.as_ref().is_some_and(|s| s.display_path == "f")).collect::<Vec<_>>();
    assert_eq!(conflicts.len(), 1, "{:?}", details.files);
    assert_eq!(conflicts[0].status, ChangeFileStatus::M);
    assert_eq!(conflicts[0].to.as_ref().unwrap().display_path, "f");
}

#[test]
fn change_target_rules() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n"); let base = t.commit("base");
    let o = open(&t);
    let graph = o.load(graph_options());
    let tree = t.oid("HEAD^{tree}");
    let ghost = t.commit_object(&tree, &[&base]);
    let e = o.details_result(&graph.query_id, ChangeTarget::Commit { oid: ghost }).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidOid);
    let e = o.details_result(&graph.query_id, ChangeTarget::Stash { stash_id: "stash_999".into() }).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
    let history = o.service.history(LoadHistoryRequest::Initial {
        request_id: "h".into(), repo_id: o.repo.repo_id.clone(), filter_ref_id: None, show_remote_branches: true,
    }).unwrap();
    let e = o.details_result(&history.query_id, ChangeTarget::Commit { oid: base }).unwrap_err();
    assert_eq!(e.code, ErrorCode::StaleSession);
}
