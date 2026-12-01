mod common;

use common::{git_binary, graph_options, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::types::*;

struct Opened { service: TestService, repo: RepoInfo, _home: TestRepo, _data: TestRepo }
impl Opened {
    fn load(&self) -> GraphResult {
        self.load_selection(GraphSelection::All, graph_options(), 100)
    }
    fn load_selection(&self, selection: GraphSelection, options: GraphOptions, count: usize) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::Load {
            request_id: "g".into(), repo_id: self.repo.repo_id.clone(), selection, options, count,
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
    fn set_file_encoding(&self, value: &str) {
        let mut changes = serde_json::Map::new();
        changes.insert("fileEncoding".into(), serde_json::json!(value));
        self.service.update_settings(UpdateSettingsRequest { request_id: "settings".into(), changes, ui_state: None }).unwrap();
    }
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

struct History { t: TestRepo, a: String, b: String, d: String, main: String }
fn history() -> History {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"old.txt", b"old line 1\nold line 2\nold line 3\n");
    t.write(b"work.txt", b"work one\n");
    let a = t.commit("A");
    t.git(&["mv", "old.txt", "new.txt"]);
    t.write(b"latin.txt", b"caf\xe9\n");
    let b = t.commit("B");
    t.write(b"bin.dat", b"\0binary payload");
    t.commit("C");
    t.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{a},sub")]);
    t.git(&["commit", "-m", "D"]);
    let d = t.oid("HEAD");
    let main = t.git(&["symbolic-ref", "--short", "HEAD"]);
    History { t, a, b, d, main }
}
fn add_side_branch(t: &TestRepo, from: &str, main: &str) -> String {
    t.git(&["checkout", "-q", "-b", "side", from]);
    t.write(b"side.txt", b"side only\n");
    let side = t.commit("side");
    t.git(&["checkout", "-q", main]);
    side
}
fn compare(from: &str, to: &str) -> ChangeTarget {
    ChangeTarget::Compare {
        from: CompareEnd::Commit { oid: from.into() },
        to: CompareEnd::Commit { oid: to.into() },
    }
}
fn compare_uncommitted(from: &str) -> ChangeTarget {
    ChangeTarget::Compare { from: CompareEnd::Commit { oid: from.into() }, to: CompareEnd::Uncommitted }
}
fn find_file<'a>(files: &'a [ChangeFile], path: &str) -> &'a ChangeFile {
    files.iter().find(|f| f.to.as_ref().is_some_and(|s| s.display_path == path) || f.from.as_ref().is_some_and(|s| s.display_path == path))
        .unwrap_or_else(|| panic!("missing change file {path}"))
}

#[test]
fn compare_non_adjacent_commits() {
    let h = history();
    let o = open(&h.t);
    let graph = o.load();
    let details = o.details(&graph.query_id, compare(&h.a, &h.d));
    assert_eq!(details.target, ResolvedChangeTarget::Compare {
        from: CompareEnd::Commit { oid: h.a.clone() },
        to: CompareEnd::Commit { oid: h.d.clone() },
    });
    assert_eq!(details.commit, None);
    assert_eq!(details.code_review, None);
    let ordered = details.files.iter().map(|f| f.to.as_ref().or(f.from.as_ref()).unwrap().display_path.clone()).collect::<Vec<_>>();
    assert_eq!(ordered, vec!["bin.dat", "latin.txt", "new.txt", "sub"]);
    let renamed = find_file(&details.files, "new.txt");
    assert_eq!(renamed.status, ChangeFileStatus::R);
    assert_eq!(renamed.from.as_ref().unwrap().display_path, "old.txt");
    assert_eq!(renamed.to.as_ref().unwrap().display_path, "new.txt");
    assert_eq!(renamed.similarity, Some(100));
    let binary = find_file(&details.files, "bin.dat");
    assert_eq!(binary.status, ChangeFileStatus::A);
    assert_eq!(binary.additions, None);
    assert_eq!(binary.deletions, None);
    assert_eq!(binary.to.as_ref().unwrap().object_kind, ObjectKind::Blob);
    let submodule = find_file(&details.files, "sub");
    assert_eq!(submodule.status, ChangeFileStatus::A);
    assert_eq!(submodule.to.as_ref().unwrap().object_kind, ObjectKind::Gitlink);
    assert_eq!(submodule.to.as_ref().unwrap().mode, "160000");

    let text = o.diff(&graph.query_id, &details.details_id, &renamed.file_id);
    assert_eq!(text.status, DiffStatus::Text);
    let patch = text.patch.expect("rename patch");
    assert!(patch.starts_with("diff --git a/old.txt b/new.txt\n"), "{patch}");
    assert!(patch.contains("rename from old.txt") && patch.contains("rename to new.txt"), "{patch}");
    let binary = o.diff(&graph.query_id, &details.details_id, &binary.file_id);
    assert_eq!(binary.status, DiffStatus::Binary);
    assert_eq!(binary.patch, None);
    let submodule = o.diff(&graph.query_id, &details.details_id, &submodule.file_id);
    assert_eq!(submodule.status, DiffStatus::Submodule);
    assert_eq!(submodule.patch, None);
}

#[test]
fn compare_reverse_order() {
    let h = history();
    let o = open(&h.t);
    let graph = o.load();
    let details = o.details(&graph.query_id, compare(&h.d, &h.a));
    assert_eq!(details.target, ResolvedChangeTarget::Compare {
        from: CompareEnd::Commit { oid: h.d.clone() },
        to: CompareEnd::Commit { oid: h.a.clone() },
    });
    let ordered = details.files.iter().map(|f| f.to.as_ref().or(f.from.as_ref()).unwrap().display_path.clone()).collect::<Vec<_>>();
    assert_eq!(ordered, vec!["bin.dat", "latin.txt", "old.txt", "sub"]);
    let renamed = find_file(&details.files, "old.txt");
    assert_eq!(renamed.status, ChangeFileStatus::R);
    assert_eq!(renamed.from.as_ref().unwrap().display_path, "new.txt");
    assert_eq!(renamed.to.as_ref().unwrap().display_path, "old.txt");
    assert_eq!(renamed.similarity, Some(100));
    let binary = find_file(&details.files, "bin.dat");
    assert_eq!(binary.status, ChangeFileStatus::D);
    assert_eq!(binary.to, None);
    let submodule = find_file(&details.files, "sub");
    assert_eq!(submodule.status, ChangeFileStatus::D);
    assert_eq!(submodule.from.as_ref().unwrap().object_kind, ObjectKind::Gitlink);
    assert_eq!(submodule.to, None);
}

#[test]
fn compare_to_uncommitted() {
    let h = history();
    h.t.write(b"work.txt", b"work changed\n");
    h.t.write(b"untracked.txt", b"untracked\n");
    let o = open(&h.t);
    let graph = o.load();
    let details = o.details(&graph.query_id, compare_uncommitted(&h.b));
    assert_eq!(details.target, ResolvedChangeTarget::Compare {
        from: CompareEnd::Commit { oid: h.b.clone() },
        to: CompareEnd::Uncommitted,
    });
    assert_eq!(details.commit, None);
    let ordered = details.files.iter().map(|f| f.to.as_ref().or(f.from.as_ref()).unwrap().display_path.clone()).collect::<Vec<_>>();
    assert_eq!(ordered, vec!["bin.dat", "untracked.txt", "work.txt"]);
    let modified = find_file(&details.files, "work.txt");
    assert_eq!(modified.status, ChangeFileStatus::M);
    let added = find_file(&details.files, "bin.dat");
    assert_eq!(added.status, ChangeFileStatus::A);
    let untracked = find_file(&details.files, "untracked.txt");
    assert_eq!(untracked.status, ChangeFileStatus::U);
    assert_eq!(untracked.from, None);
    for file in &details.files {
        if let Some(to) = &file.to {
            assert_eq!(to.object_oid, None, "worktree side must not expose an object ID for {}", to.display_path);
        }
    }
    let tracked_diff = o.diff(&graph.query_id, &details.details_id, &modified.file_id);
    assert_eq!(tracked_diff.status, DiffStatus::Text);
    assert!(tracked_diff.patch.as_deref().is_some_and(|p| p.contains("-work one") && p.contains("+work changed")));

    let mut options = graph_options();
    options.show_untracked = false;
    let graph = o.load_selection(GraphSelection::All, options, 100);
    let details = o.details(&graph.query_id, compare_uncommitted(&h.b));
    assert!(details.files.iter().all(|f| f.status != ChangeFileStatus::U), "{:?}", details.files);
    assert_eq!(find_file(&details.files, "work.txt").status, ChangeFileStatus::M);
}

#[test]
fn compare_rejections() {
    let h = history();
    let side = add_side_branch(&h.t, &h.a, &h.main);
    let o = open(&h.t);
    let graph = o.load_selection(
        GraphSelection::Branches { ref_ids: vec![], names: vec![h.main.clone()], globs: vec![] },
        graph_options(), 100,
    );
    let from_uncommitted = o.details_result(&graph.query_id, ChangeTarget::Compare {
        from: CompareEnd::Uncommitted,
        to: CompareEnd::Commit { oid: h.d.clone() },
    }).unwrap_err();
    assert_eq!(from_uncommitted.code, ErrorCode::InvalidRequest);
    let equal = o.details_result(&graph.query_id, compare(&h.a, &h.a)).unwrap_err();
    assert_eq!(equal.code, ErrorCode::InvalidRequest);
    let to_undisplayed = o.details_result(&graph.query_id, compare(&h.a, &side)).unwrap_err();
    assert_eq!(to_undisplayed.code, ErrorCode::InvalidOid);
    let from_undisplayed = o.details_result(&graph.query_id, compare(&side, &h.d)).unwrap_err();
    assert_eq!(from_undisplayed.code, ErrorCode::InvalidOid);
    let valid = o.details(&graph.query_id, compare(&h.a, &h.d));
    assert_eq!(valid.target, ResolvedChangeTarget::Compare {
        from: CompareEnd::Commit { oid: h.a.clone() },
        to: CompareEnd::Commit { oid: h.d.clone() },
    });
}

#[test]
fn compare_patch_mismatch() {
    let h = history();
    h.t.write(b"work.txt", b"work changed\n");
    let o = open(&h.t);
    let graph = o.load();
    let details = o.details(&graph.query_id, compare_uncommitted(&h.b));
    let modified = find_file(&details.files, "work.txt");
    assert_eq!(modified.status, ChangeFileStatus::M);
    assert_eq!(o.diff(&graph.query_id, &details.details_id, &modified.file_id).status, DiffStatus::Text);
    std::fs::remove_file(h.t.root.join("work.txt")).unwrap();
    let mismatch = o.diff_result(&graph.query_id, &details.details_id, &modified.file_id).unwrap_err();
    assert_eq!(mismatch.code, ErrorCode::DiffMismatch);
    let fresh = o.details(&graph.query_id, compare_uncommitted(&h.b));
    assert_eq!(find_file(&fresh.files, "work.txt").status, ChangeFileStatus::D);
    let stale = o.diff_result(&graph.query_id, &details.details_id, &modified.file_id).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleSession);
}

#[test]
fn compare_patch_too_large() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"big.txt", &vec![b'a'; 3 * 1024 * 1024]);
    let a = t.commit("A");
    t.write(b"big.txt", &vec![b'b'; 3 * 1024 * 1024]);
    let b = t.commit("B");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, compare(&a, &b));
    let big = find_file(&details.files, "big.txt");
    assert_eq!(big.status, ChangeFileStatus::M);
    let diff = o.diff(&graph.query_id, &details.details_id, &big.file_id);
    assert_eq!(diff.status, DiffStatus::TooLarge);
    assert_eq!(diff.patch, None);
}

#[test]
fn latin1_committed_file_decoded_with_setting() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base.txt", b"base\n");
    t.commit("A");
    t.write(b"latin.txt", b"caf\xe9\n");
    let b = t.commit("B");
    let a = t.oid("HEAD~1");
    let o = open(&t);
    o.set_file_encoding("latin1");
    let graph = o.load();
    let single = o.details(&graph.query_id, ChangeTarget::Commit { oid: b.clone() });
    let latin = find_file(&single.files, "latin.txt");
    let diff = o.diff(&graph.query_id, &single.details_id, &latin.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    assert!(diff.patch.as_deref().is_some_and(|p| p.contains("+café")), "{:?}", diff.patch);
    let comparison = o.details(&graph.query_id, compare(&a, &b));
    let latin = find_file(&comparison.files, "latin.txt");
    let diff = o.diff(&graph.query_id, &comparison.details_id, &latin.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    assert!(diff.patch.as_deref().is_some_and(|p| p.contains("+café")), "{:?}", diff.patch);
}

#[test]
fn root_commit_tree_fallback_uses_compare_diff() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"root-latin.txt", b"caf\xe9\n");
    let root = t.commit("root");
    let o = open(&t);
    o.set_file_encoding("latin1");
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: root });
    let latin = find_file(&details.files, "root-latin.txt");
    let diff = o.diff(&graph.query_id, &details.details_id, &latin.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    let patch = diff.patch.expect("root latin patch");
    assert!(patch.starts_with("diff --git a/root-latin.txt b/root-latin.txt\n"), "{patch}");
    assert!(patch.contains("+café"), "{patch}");
}
