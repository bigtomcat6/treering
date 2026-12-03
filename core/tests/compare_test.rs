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
fn compare_from_worktree(to: &str) -> ChangeTarget {
    ChangeTarget::Compare { from: CompareEnd::Uncommitted, to: CompareEnd::Commit { oid: to.into() } }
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
fn mixed_compare_swaps_patches_and_rebinds_files() {
    use std::os::unix::fs::PermissionsExt;

    let t = TestRepo::new(ObjectFormat::Sha1);
    let old = b"long first line shared by both names\nlong second line shared by both names\n";
    t.write(b"old.txt", old);
    t.write(b"removed.txt", b"restore me\n");
    let base = t.commit("base");
    let blob = t.oid("HEAD:old.txt");
    t.git(&["mv", "old.txt", "renamed.txt"]);
    let work = [old.as_slice(), b"extra\n"].concat();
    t.write(b"renamed.txt", &work);
    std::fs::set_permissions(t.root.join("renamed.txt"), std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::remove_file(t.root.join("removed.txt")).unwrap();
    t.write(b"staged.txt", b"staged contents\n");
    t.git(&["add", "staged.txt"]);
    t.write(b"loose.txt", b"loose without newline");
    t.write(b"loose.bin", b"\0binary");

    let o = open(&t);
    let query = o.load().query_id;
    let details = |target| o.service.get_change_details_cancellable(ChangeDetailsRequest {
        request_id: "swap".into(), repo_id: o.repo.repo_id.clone(), query_id: query.clone(), target,
    }, Default::default()).unwrap();
    let diff = |d: &ChangeDetailsResult, f: &ChangeFile| o.service.get_change_diff_cancellable(ChangeDiffRequest {
        request_id: "diff".into(), repo_id: o.repo.repo_id.clone(), query_id: query.clone(),
        details_id: d.details_id.clone(), file_id: f.file_id.clone(),
    }, Default::default()).unwrap();
    let content = |d: &ChangeDetailsResult, f: &ChangeFile, side| o.service.get_file_content(FileContentRequest {
        request_id: "content".into(), repo_id: o.repo.repo_id.clone(), query_id: query.clone(),
        details_id: d.details_id.clone(), file_id: f.file_id.clone(), side,
    });

    let forward = details(compare_uncommitted(&base));
    let rename = find_file(&forward.files, "renamed.txt");
    assert_eq!((rename.status, rename.additions, rename.deletions), (ChangeFileStatus::R, Some(1), Some(0)));
    assert_eq!(rename.to.as_ref().unwrap().object_oid, None);
    let loose = find_file(&forward.files, "loose.txt");
    assert_eq!(loose.status, ChangeFileStatus::U);
    let patch = diff(&forward, loose).patch.unwrap();
    assert!(patch.contains("\n+loose without newline\n\\ No newline at end of file\n"), "{patch}");

    let reverse = details(compare_from_worktree(&base));
    assert_eq!(reverse.target, ResolvedChangeTarget::Compare {
        from: CompareEnd::Uncommitted, to: CompareEnd::Commit { oid: base.clone() },
    });
    assert_ne!(reverse.details_id, forward.details_id);
    assert_eq!(o.diff_result(&query, &forward.details_id, &rename.file_id).unwrap_err().code, ErrorCode::StaleSession);
    assert_eq!(o.diff_result(&query, &reverse.details_id, &rename.file_id).unwrap_err().code, ErrorCode::InvalidFile);

    let reversed_rename = find_file(&reverse.files, "renamed.txt");
    assert_eq!((reversed_rename.status, reversed_rename.additions, reversed_rename.deletions), (ChangeFileStatus::R, Some(0), Some(1)));
    let left = reversed_rename.from.as_ref().unwrap();
    assert_eq!((&*left.display_path, &*left.mode, left.object_oid.as_deref()), ("renamed.txt", "100755", None));
    let right = reversed_rename.to.as_ref().unwrap();
    assert_eq!((&*right.display_path, &*right.mode, right.object_oid.as_deref()), ("old.txt", "100644", Some(blob.as_str())));
    let rename_diff = diff(&reverse, reversed_rename);
    assert_eq!(rename_diff.from, reversed_rename.from);
    assert_eq!(rename_diff.to, reversed_rename.to);
    let patch = rename_diff.patch.unwrap();
    assert!(patch.contains("old mode 100755\nnew mode 100644\n") && patch.contains("rename from renamed.txt\nrename to old.txt\n") && patch.contains("\n-extra\n"), "{patch}");
    let left = content(&reverse, reversed_rename, FileSideKind::From).unwrap();
    assert_eq!((left.display_path.as_str(), left.content.as_deref(), left.object_oid), ("renamed.txt", std::str::from_utf8(&work).ok(), None));
    let right = content(&reverse, reversed_rename, FileSideKind::To).unwrap();
    assert_eq!((right.display_path.as_str(), right.content.as_deref(), right.object_oid), ("old.txt", std::str::from_utf8(old).ok(), Some(blob)));

    let added = find_file(&reverse.files, "removed.txt");
    assert_eq!((added.status, added.additions, added.deletions), (ChangeFileStatus::A, Some(1), Some(0)));
    assert_eq!(added.from, None);
    assert!(diff(&reverse, added).patch.unwrap().contains("\n+restore me\n"));
    let deleted = find_file(&reverse.files, "staged.txt");
    assert_eq!((deleted.status, deleted.additions, deleted.deletions), (ChangeFileStatus::D, Some(0), Some(1)));
    assert_eq!(deleted.to, None);
    assert!(diff(&reverse, deleted).patch.unwrap().contains("\n-staged contents\n"));

    let loose = find_file(&reverse.files, "loose.txt");
    assert_eq!(loose.status, ChangeFileStatus::D);
    assert_eq!(loose.from.as_ref().unwrap().object_oid, None);
    assert_eq!(loose.to, None);
    let result = diff(&reverse, loose);
    assert_eq!(result.from, loose.from);
    assert_eq!(result.to, None);
    let patch = result.patch.unwrap();
    assert!(patch.contains("deleted file mode 100644\n--- a/loose.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-loose without newline\n\\ No newline at end of file\n"), "{patch}");
    assert_eq!(content(&reverse, loose, FileSideKind::From).unwrap().content.as_deref(), Some("loose without newline"));
    assert_eq!(content(&reverse, loose, FileSideKind::To).unwrap_err().code, ErrorCode::InvalidRequest);
    let binary = diff(&reverse, find_file(&reverse.files, "loose.bin"));
    assert_eq!((binary.status, binary.patch), (DiffStatus::Binary, None));
    let dir = o.service.open_dir_diff(OpenDirDiffRequest {
        request_id: "directory".into(), repo_id: o.repo.repo_id.clone(), query_id: query.clone(), details_id: reverse.details_id.clone(),
    }).unwrap_err();
    assert_eq!(dir.code, ErrorCode::InvalidRequest);

    let again = details(compare_uncommitted(&base));
    assert_ne!(again.details_id, forward.details_id);
    assert_eq!(o.diff_result(&query, &reverse.details_id, &loose.file_id).unwrap_err().code, ErrorCode::StaleSession);
    let restored = find_file(&again.files, "renamed.txt");
    assert_ne!(restored.file_id, rename.file_id);
    assert!(diff(&again, restored).patch.unwrap().contains("\n+extra\n"));
    assert_eq!(find_file(&again.files, "loose.txt").status, ChangeFileStatus::U);

    let mut options = graph_options();
    options.show_untracked = false;
    let hidden = o.load_selection(GraphSelection::All, options, 100);
    let reverse = o.details(&hidden.query_id, compare_from_worktree(&base));
    assert_eq!(reverse.files.len(), 3, "tracked changes only: {:?}", reverse.files);
}

#[test]
fn mixed_compare_reconciles_an_untracked_path_present_in_the_base() {
    for format in [ObjectFormat::Sha1, ObjectFormat::Sha256] {
        check_mixed_recreation(format);
    }
}

fn check_mixed_recreation(format: ObjectFormat) {
    let t = TestRepo::new(format);
    t.write(b"a.txt", b"before\n");
    t.write(b"same.txt", b"same\n");
    let base = t.commit("base");
    let blob = t.oid("HEAD:a.txt");
    t.git(&["rm", "a.txt", "same.txt"]);
    t.git(&["commit", "-m", "remove files"]);
    t.write(b"a.txt", b"after one\nafter two\n");
    t.write(b"same.txt", b"same\n");
    t.write(b"loose.txt", b"unrelated untracked file\n");
    let o = open(&t);
    let query = o.load().query_id;
    let snapshot = common::RepoSnapshot::capture(&t);

    let forward = o.details(&query, compare_uncommitted(&base));
    assert_eq!(forward.files.len(), 2, "one modification and one untracked file: {:?}", forward.files);
    assert_eq!(find_file(&forward.files, "loose.txt").status, ChangeFileStatus::U);
    let f = find_file(&forward.files, "a.txt");
    assert_eq!((f.status, f.additions, f.deletions), (ChangeFileStatus::M, Some(2), Some(1)));
    assert_eq!(f.from.as_ref().unwrap().object_oid.as_deref(), Some(blob.as_str()));
    assert_eq!(f.to.as_ref().unwrap().object_oid, None);
    let diff = o.diff(&query, &forward.details_id, &f.file_id);
    assert_eq!((&diff.from, &diff.to), (&f.from, &f.to));
    let patch = diff.patch.unwrap();
    assert!(patch.starts_with("diff --git a/a.txt b/a.txt\n"), "{patch}");
    assert!(patch.contains("\n-before\n+after one\n+after two\n"), "{patch}");

    let reverse = o.details(&query, compare_from_worktree(&base));
    assert_eq!(reverse.files.len(), 2, "{:?}", reverse.files);
    assert_eq!(find_file(&reverse.files, "loose.txt").status, ChangeFileStatus::D);
    let r = find_file(&reverse.files, "a.txt");
    assert_eq!((r.status, r.additions, r.deletions), (ChangeFileStatus::M, Some(1), Some(2)));
    assert_eq!((&r.from, &r.to), (&f.to, &f.from));
    assert_ne!(r.file_id, f.file_id);
    assert_eq!(o.diff_result(&query, &forward.details_id, &f.file_id).unwrap_err().code, ErrorCode::StaleSession);
    assert_eq!(o.diff_result(&query, &reverse.details_id, &f.file_id).unwrap_err().code, ErrorCode::InvalidFile);
    let diff = o.diff(&query, &reverse.details_id, &r.file_id);
    assert_eq!((&diff.from, &diff.to), (&r.from, &r.to));
    let patch = diff.patch.unwrap();
    assert!(patch.starts_with("diff --git a/a.txt b/a.txt\n"), "{patch}");
    assert!(patch.contains("\n-after one\n-after two\n+before\n"), "{patch}");
    assert_eq!(common::RepoSnapshot::capture(&t), snapshot);
    let content = o.service.get_file_content(FileContentRequest {
        request_id: "replacement-content".into(), repo_id: o.repo.repo_id.clone(), query_id: query.clone(),
        details_id: reverse.details_id.clone(), file_id: r.file_id.clone(), side: FileSideKind::From,
    }).unwrap();
    assert_eq!(content.content.as_deref(), Some("after one\nafter two\n"));
    assert_eq!(content.object_oid, None);
    t.write(b"a.txt", b"updated one\nupdated two\n");
    assert_eq!(o.diff_result(&query, &reverse.details_id, &r.file_id).unwrap_err().code, ErrorCode::DiffMismatch);

    let mut options = graph_options();
    options.show_untracked = false;
    let query = o.load_selection(GraphSelection::All, options, 100).query_id;
    let hidden = o.details(&query, compare_uncommitted(&base));
    assert_eq!(hidden.files.len(), 2);
    assert_eq!(find_file(&hidden.files, "a.txt").status, ChangeFileStatus::D);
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
    let both_uncommitted = o.details_result(&graph.query_id, ChangeTarget::Compare {
        from: CompareEnd::Uncommitted,
        to: CompareEnd::Uncommitted,
    }).unwrap_err();
    assert_eq!(both_uncommitted.code, ErrorCode::InvalidRequest);
    let reverse_undisplayed = o.details_result(&graph.query_id, compare_from_worktree(&side)).unwrap_err();
    assert_eq!(reverse_undisplayed.code, ErrorCode::InvalidOid);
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
fn non_utf8_committed_file_is_unsupported_by_default() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base.txt", b"base\n");
    t.commit("A");
    t.write(b"latin.txt", b"caf\xe9\n");
    let b = t.commit("B");
    let a = t.oid("HEAD~1");
    let o = open(&t);
    let graph = o.load();
    let single = o.details(&graph.query_id, ChangeTarget::Commit { oid: b.clone() });
    let latin = find_file(&single.files, "latin.txt");
    let diff = o.diff(&graph.query_id, &single.details_id, &latin.file_id);
    assert_eq!(diff.status, DiffStatus::UnsupportedEncoding);
    assert_eq!(diff.patch, None);
    let comparison = o.details(&graph.query_id, compare(&a, &b));
    let latin = find_file(&comparison.files, "latin.txt");
    let diff = o.diff(&graph.query_id, &comparison.details_id, &latin.file_id);
    assert_eq!(diff.status, DiffStatus::UnsupportedEncoding);
    assert_eq!(diff.patch, None);
}

#[test]
fn root_commit_tree_fallback_uses_compare_diff() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"root-utf8.txt", "café\n".as_bytes());
    let root = t.commit("root");
    let o = open(&t);
    let graph = o.load();
    let details = o.details(&graph.query_id, ChangeTarget::Commit { oid: root });
    let utf8 = find_file(&details.files, "root-utf8.txt");
    let diff = o.diff(&graph.query_id, &details.details_id, &utf8.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    let patch = diff.patch.expect("root utf8 patch");
    assert!(patch.starts_with("diff --git a/root-utf8.txt b/root-utf8.txt\n"), "{patch}");
    assert!(patch.contains("+café"), "{patch}");
}
