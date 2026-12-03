mod common;
use common::{ActionFixture, TestRepo};
use treering_core::types::*;

fn commit_count(t: &TestRepo) -> usize {
    t.git(&["rev-list", "--count", "HEAD"]).parse().unwrap()
}

fn parents(t: &TestRepo, rev: &str) -> usize {
    t.git(&["rev-list", "--parents", "-n", "1", rev]).split_whitespace().count() - 1
}

fn merge_fixture() -> (TestRepo, String) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    t.commit("root");
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n");
    let feature = t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n");
    t.commit("master");
    t.git(&["merge", "--no-ff", "feature", "-m", "merge feature"]);
    let merge = t.oid("HEAD");
    t.git(&["branch", "base", "HEAD^1"]);
    (t, format!("{feature}\0{merge}"))
}

#[test]
fn checkout_commit_detaches() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    t.commit("second");
    let f = ActionFixture::open(&t);
    let result = f.run(Action::CheckoutCommit { oid: root.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Checkout);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.try_git(&["symbolic-ref", "-q", "HEAD"]).0, 1, "HEAD must be detached");
    assert_eq!(t.oid("HEAD"), root);
}

#[test]
fn commit_deleted_after_snapshot_is_repository_changed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    t.commit("second");
    let f = ActionFixture::open(&t);
    t.remove_loose_object(&root);
    let err = f.run(Action::CheckoutCommit { oid: root }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("HEAD"), t.oid("refs/heads/master"));
}

#[test]
fn cherry_pick_record_origin_and_no_commit() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    t.commit("root");
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n");
    let feature = t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n");
    t.commit("master");
    let f = ActionFixture::open(&t);

    let picked = f.run(Action::CherryPick {
        oid: feature.clone(), parent_index: None, record_origin: true, no_commit: false,
    }).unwrap();
    assert_eq!(picked.status, ActionStatus::Succeeded);
    assert!(picked.refresh);
    assert_eq!(picked.steps[0].step, StepKind::CherryPick);
    assert_eq!(picked.steps[0].status, StepStatus::Succeeded);
    let message = t.git(&["log", "-1", "--format=%B"]);
    assert!(message.contains(&format!("(cherry picked from commit {feature})")), "{message}");

    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    t.commit("root");
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n");
    let feature = t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n");
    let master = t.commit("master");
    let f = ActionFixture::open(&t);
    let before = commit_count(&t);
    let staged = f.run(Action::CherryPick {
        oid: feature, parent_index: None, record_origin: false, no_commit: true,
    }).unwrap();
    assert_eq!(staged.status, ActionStatus::Succeeded);
    assert!(staged.refresh);
    assert_eq!(staged.steps[0].step, StepKind::CherryPick);
    assert_eq!(staged.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.oid("HEAD"), master);
    assert_eq!(commit_count(&t), before);
    assert_eq!(staged.notices.len(), 1);
    assert_eq!(staged.notices[0].message, "改动已应用到工作区和暂存区，请提交");
    assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 1, "noCommit must leave staged changes");
}

#[test]
fn cherry_pick_parent_index_rules() {
    let (t, ids) = merge_fixture();
    let mut parts = ids.split('\0');
    let feature = parts.next().unwrap().to_owned();
    let merge = parts.next().unwrap().to_owned();
    let master = format!("{merge}^1");
    assert_eq!(parents(&t, &merge), 2);
    assert_eq!(parents(&t, &master), 1);
    let f = ActionFixture::open(&t);

    let missing = f.run(Action::CherryPick {
        oid: merge.clone(), parent_index: None, record_origin: false, no_commit: false,
    }).unwrap_err();
    assert_eq!(missing.code, ErrorCode::InvalidRequest);
    assert!(missing.message.contains("parentIndex"), "{}", missing.message);

    let ordinary = f.run(Action::CherryPick {
        oid: t.oid(&master), parent_index: Some(1), record_origin: false, no_commit: false,
    }).unwrap_err();
    assert_eq!(ordinary.code, ErrorCode::InvalidRequest);
    assert!(ordinary.message.contains("parentIndex"), "{}", ordinary.message);

    let out_of_range = f.run(Action::CherryPick {
        oid: merge.clone(), parent_index: Some(3), record_origin: false, no_commit: false,
    }).unwrap_err();
    assert_eq!(out_of_range.code, ErrorCode::InvalidRequest);
    assert!(out_of_range.message.contains("parentIndex"), "{}", out_of_range.message);

    t.git(&["switch", "-q", "base"]);
    let picked = f.run(Action::CherryPick {
        oid: merge, parent_index: Some(1), record_origin: false, no_commit: false,
    }).unwrap();
    assert_eq!(picked.status, ActionStatus::Succeeded);
    assert_eq!(picked.steps[0].status, StepStatus::Succeeded);
    assert_eq!(parents(&t, "HEAD"), 1);
    assert!(t.root.join("f").exists(), "mainline 1 must apply the other parent's change");
    assert!(t.git(&["rev-list", "--count", "HEAD"]).parse::<usize>().unwrap() >= 2);
    let _ = feature;
}

#[test]
fn revert_merge_commit_with_mainline() {
    let (t, ids) = merge_fixture();
    let merge = ids.split('\0').nth(1).unwrap().to_owned();
    let f = ActionFixture::open(&t);
    let result = f.run(Action::Revert { oid: merge.clone(), parent_index: Some(1) }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Revert);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_ne!(t.oid("HEAD"), merge);
    assert_eq!(t.oid("HEAD^"), merge);
    assert!(!t.root.join("f").exists(), "reverting feature side must remove its file");
}

#[test]
fn drop_commit_rules() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"x", b"side\n");
    t.git(&["checkout", "-b", "side"]);
    t.write(b"x", b"side\n");
    let side = t.commit("side");
    t.git(&["switch", "-q", "master"]);
    t.write(b"b", b"b\n");
    let a = t.commit("A");
    // A merge commit on another branch is displayed but has two parents.
    t.git(&["checkout", "-b", "merged"]);
    t.git(&["merge", "--no-ff", "side", "-m", "merge side"]);
    let merge = t.oid("HEAD");
    t.git(&["switch", "-q", "master"]);
    t.write(b"c", b"c\n");
    t.commit("B");
    t.write(b"d", b"d\n");
    t.commit("C");
    let f = ActionFixture::open(&t);

    for (oid, expected) in [(&root, "根提交"), (&merge, "合并提交"), (&side, "祖先")] {
        let err = f.run(Action::DropCommit { oid: oid.clone() }).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest);
        assert!(err.message.contains(expected), "{}", err.message);
    }

    let result = f.run(Action::DropCommit { oid: a.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::DropCommit);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    let history = t.git(&["rev-list", "HEAD"]);
    assert!(!history.lines().any(|line| line == a), "dropped commit remains reachable");
    let subjects = t.git(&["log", "--format=%s", "HEAD"]);
    assert!(subjects.lines().any(|line| line == "B"));
    assert!(subjects.lines().any(|line| line == "C"));
    assert!(subjects.lines().any(|line| line == "root"));
}

#[test]
fn drop_commit_replays_the_original_objects_even_if_head_has_a_replacement() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"base\n");
    let base = t.commit("base");
    t.write(b"drop", b"drop\n");
    let drop = t.commit("drop");
    t.write(b"keep", b"keep\n");
    let head = t.commit("keep");
    let f = ActionFixture::open(&t);

    // Same tree, but the replacement pretends HEAD has no selected ancestor.
    // `rebase` must use the same original graph as the preflight checks.
    let replacement = t.git(&["commit-tree", &t.oid("HEAD^{tree}"), "-p", &base, "-m", "replacement"]);
    t.git(&["replace", &head, &replacement]);
    assert_eq!(t.git(&["log", "-1", "--format=%s"]), "replacement");
    let result = f.run(Action::DropCommit { oid: drop }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded, "{:?}", result.steps);
    assert_eq!(t.git(&["log", "--format=%s"]), "keep\nbase");
    assert_eq!(std::fs::read(t.root.join("keep")).unwrap(), b"keep\n");
    assert!(!t.root.join("drop").exists());
    assert_eq!(t.oid(&format!("refs/replace/{head}")), replacement);
}

#[test]
fn reset_modes() {
    fn fixture() -> (TestRepo, ActionFixture, String) {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"tracked", b"one\n");
        t.commit("root");
        t.write(b"tracked", b"two\n");
        let target = t.commit("target");
        t.write(b"tracked", b"three\n");
        t.commit("head");
        let f = ActionFixture::open(&t);
        (t, f, target)
    }

    for mode in [ResetMode::Soft, ResetMode::Mixed, ResetMode::Hard] {
        let (t, f, target) = fixture();
        t.write(b"tracked", b"dirty\n");
        t.git(&["add", "tracked"]);
        let result = f.run(Action::ResetBranch { oid: target.clone(), mode }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded, "{mode:?}");
        assert!(result.refresh);
        assert_eq!(result.steps[0].step, StepKind::Reset);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded);
        assert_eq!(t.oid("HEAD"), target);
        match mode {
            ResetMode::Soft => {
                assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 1, "soft must keep the index");
                assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"dirty\n");
            }
            ResetMode::Mixed => {
                assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 0, "mixed must reset the index");
                assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"dirty\n");
            }
            ResetMode::Hard => {
                assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 0, "hard must reset the index");
                let status = t.git(&["status", "--porcelain"]);
                assert!(status.is_empty(), "hard must clean the worktree: {status}");
                assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"two\n");
            }
        }
    }
}

#[test]
fn reset_rejects_head_changed_since_snapshot() {
    fn fixture() -> (TestRepo, ActionFixture, String, String) {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"tracked", b"one\n");
        t.commit("root");
        t.write(b"tracked", b"two\n");
        let target = t.commit("target");
        t.write(b"tracked", b"three\n");
        let head = t.commit("head");
        t.git(&["branch", "other"]);
        let f = ActionFixture::open(&t);
        (t, f, target, head)
    }

    // Another branch at the same commit is a different HEAD identity; resetting
    // by live OID alone would move the branch the user never acted on.
    let (t, f, target, head) = fixture();
    t.git(&["switch", "-q", "other"]);
    let err = f.run(Action::ResetBranch { oid: target.clone(), mode: ResetMode::Mixed }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("HEAD"), head);
    assert_eq!(t.oid("refs/heads/other"), head);
    assert_eq!(t.oid("refs/heads/master"), head);
    assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"three\n");

    // A detached HEAD at the same commit is also a different identity.
    t.git(&["switch", "-q", "--detach", &head]);
    let err = f.run(Action::ResetBranch { oid: target.clone(), mode: ResetMode::Soft }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("HEAD"), head);
    assert_eq!(t.oid("refs/heads/master"), head);
    assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"three\n");

    // The same branch moved externally is also a different snapshot head, even
    // though its identity still matches.
    t.git(&["switch", "-q", "master"]);
    t.write(b"tracked", b"external\n");
    let external = t.commit("external");
    let err = f.run(Action::ResetBranch { oid: target, mode: ResetMode::Hard }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("HEAD"), external);
    assert_eq!(t.oid("refs/heads/master"), external);
    assert_eq!(std::fs::read(t.root.join("tracked")).unwrap(), b"external\n");
}

#[test]
fn reset_rejects_head_that_only_matches_when_reads_are_mixed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let target = t.commit("root");
    t.write(b"b", b"b\n");
    let expected = t.commit("head");
    t.git(&["branch", "other"]);

    let control = TestRepo::empty();
    let git = common::git_binary();
    // The old split read sees `other`'s OID, then `master`'s name. Neither
    // branch has the snapshot's combination once `master` has advanced.
    let script = format!("#!/bin/sh\nfor arg in \"$@\"; do\n  if [ \"$arg\" = 'HEAD^{{commit}}' ] && [ -e '{control}/armed' ]; then\n    oid=$('{git}' \"$@\") || exit $?\n    '{git}' symbolic-ref HEAD refs/heads/master || exit $?\n    printf '%s\\n' \"$oid\"\n    exit 0\n  fi\ndone\nexec '{git}' \"$@\"\n", git = git.display(), control = control.root.display());
    let wrapper = control.executable(b"bin/git", script.as_bytes());
    let f = ActionFixture::open_with_discovery(&t, treering_core::git::DiscoveryEnv {
        path: Some(wrapper.parent().unwrap().as_os_str().to_owned()),
        excluded: vec!["/opt/homebrew/bin".into(), "/usr/local/bin".into(), "/usr/bin".into()],
    });
    t.git(&["commit", "--allow-empty", "-m", "external"]);
    let external = t.oid("HEAD");
    t.git(&["switch", "-q", "other"]);
    control.write(b"armed", b"");

    let err = f.run(Action::ResetBranch { oid: target, mode: ResetMode::Soft }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/heads/master"), external);
    assert_eq!(t.oid("refs/heads/other"), expected);
}

#[test]
fn drop_commit_refuses_when_a_later_commit_in_range_is_a_merge() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    t.commit("root");
    t.git(&["branch", "side"]);
    t.git(&["switch", "-q", "side"]);
    t.write(b"s", b"side\n");
    let side = t.commit("side");
    t.git(&["switch", "-q", "master"]);
    t.write(b"b", b"b\n");
    let drop_me = t.commit("drop me");
    t.write(b"c", b"c\n");
    t.commit("after");
    // A merge later in the replay range carries merge-only content; a plain
    // rebase would flatten it and silently drop what only the merge introduced.
    t.git(&["merge", "--no-ff", "side", "-m", "merge side"]);
    assert_eq!(parents(&t, "HEAD"), 2);
    t.write(b"d", b"d\n");
    t.commit("tip");
    let f = ActionFixture::open(&t);
    let before = t.oid("HEAD");
    let error = f.run(Action::DropCommit { oid: drop_me.clone() }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    assert!(error.message.contains("合并提交"), "{}", error.message);
    assert_eq!(t.oid("HEAD"), before, "a refused drop must not rewrite history");
    // The side commit is also before the merge, so its replay range still
    // contains that merge and is refused for the same reason.
    let error = f.run(Action::DropCommit { oid: side }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest, "{}", error.message);
    assert!(error.message.contains("合并提交"), "{}", error.message);
}

#[test]
fn unborn_head_rejects_reset_and_drop() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.git(&["checkout", "-b", "other"]);
    t.write(b"o", b"other\n");
    let other = t.commit("other");
    t.git(&["switch", "-q", "master"]);
    let mut f = ActionFixture::open(&t);
    t.git(&["switch", "-q", "--orphan", "empty"]);
    f.refresh();
    assert_eq!(f.history.head.kind, HeadKind::Unborn);

    let reset = f.run(Action::ResetBranch { oid: root.clone(), mode: ResetMode::Mixed }).unwrap_err();
    assert_eq!(reset.code, ErrorCode::InvalidRequest);
    assert!(reset.message.contains("HEAD 无提交"), "{}", reset.message);
    let drop = f.run(Action::DropCommit { oid: root }).unwrap_err();
    assert_eq!(drop.code, ErrorCode::InvalidRequest);
    assert!(drop.message.contains("HEAD 无提交"), "{}", drop.message);

    let created = f.run(Action::CreateBranch {
        name: "rescued".into(), target_oid: other.clone(), checkout: false, force: false,
    }).unwrap();
    assert_eq!(created.status, ActionStatus::Succeeded);
    assert!(created.refresh);
    assert_eq!(t.oid("refs/heads/rescued"), other);
}
