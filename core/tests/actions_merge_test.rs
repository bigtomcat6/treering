mod common;
use common::{git_binary, ActionFixture, TestRepo};
use treering_core::{
    actions::{self, ActionCtx, ActionExtras, SquashFormat, WriteSettings},
    exec::{CancelToken, UserEnv},
    git::{discover_git, Budget, DiscoveryEnv, GitExec, Runner},
    session::{ResolvedAction, ResolvedRef, ResolvedTarget},
    types::*,
};
use std::{ffi::OsString, time::{Duration, Instant}};

fn parents(t: &TestRepo, rev: &str) -> usize {
    t.git(&["rev-list", "--parents", "-n", "1", rev]).split_whitespace().count() - 1
}

fn commit_count(t: &TestRepo) -> usize {
    t.git(&["rev-list", "--count", "HEAD"]).parse().unwrap()
}

fn merge(f: &ActionFixture, target: ActionTarget, no_fast_forward: bool, squash: bool, no_commit: bool) -> Result<ActionResult, AppError> {
    f.run(Action::Merge { target, no_fast_forward, squash, no_commit })
}

fn ref_target(f: &ActionFixture, name: &str, kind: RefType) -> ActionTarget {
    ActionTarget::Ref { ref_id: f.ref_id(name, kind) }
}

/// A root commit, a diverged `feature` (root → F), a `base` branch kept at the
/// root, and a master-only commit M.
fn diverged() -> (TestRepo, String, String) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    t.git(&["branch", "base"]);
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n"); let feature = t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n"); let master = t.commit("master");
    (t, feature, master)
}

fn commit_message(raw: &[u8]) -> &[u8] {
    let end = raw.windows(2).position(|w| w == b"\n\n").expect("commit header terminator");
    &raw[end + 2..]
}

#[test]
fn merge_fast_forward_and_no_ff() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    t.git(&["branch", "noff"]);
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n"); let feature = t.commit("feature");
    t.git(&["switch", "-q", "noff"]);
    t.write(b"n", b"noff\n"); let noff = t.commit("noff");
    t.git(&["switch", "-q", "master"]);
    let mut f = ActionFixture::open(&t);
    let fast = merge(&f, ref_target(&f, "feature", RefType::Head), false, false, false).unwrap();
    assert_eq!(fast.status, ActionStatus::Succeeded);
    assert!(fast.refresh);
    assert_eq!(fast.steps.len(), 1);
    assert_eq!(fast.steps[0].step, StepKind::Merge);
    assert_eq!(fast.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.oid("HEAD"), feature);
    assert_eq!(parents(&t, "HEAD"), 1);
    f.refresh();
    let merged = merge(&f, ref_target(&f, "noff", RefType::Head), true, false, false).unwrap();
    assert_eq!(merged.status, ActionStatus::Succeeded);
    assert!(merged.refresh);
    assert_eq!(merged.steps.len(), 1);
    assert_eq!(parents(&t, "HEAD"), 2);
    assert_eq!(t.oid("HEAD^2"), noff);
}

#[test]
fn merge_squash_default_message() {
    let (t, _feature, master) = diverged();
    let mut f = ActionFixture::open(&t);
    let before = commit_count(&t);
    let result = merge(&f, ref_target(&f, "feature", RefType::Head), false, true, false).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[0].step, StepKind::Merge);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].step, StepKind::CommitSquash);
    assert_eq!(result.steps[1].status, StepStatus::Succeeded);
    assert_eq!(t.git(&["log", "-1", "--format=%s"]), "Merge branch 'feature'");
    assert_eq!(parents(&t, "HEAD"), 1);
    assert_eq!(t.oid("HEAD^"), master);
    assert_eq!(commit_count(&t), before + 1);
    assert!(!t.git_dirs().1.join("MERGE_HEAD").exists());
    // A squash target already contained in HEAD stages nothing, so no second
    // commit is created even though squash is still requested.
    f.refresh();
    let after = commit_count(&t);
    let nothing = merge(&f, ref_target(&f, "base", RefType::Head), false, true, false).unwrap();
    assert_eq!(nothing.status, ActionStatus::Succeeded);
    assert!(nothing.refresh);
    assert_eq!(nothing.steps.len(), 1);
    assert_eq!(nothing.steps[0].step, StepKind::Merge);
    assert_eq!(commit_count(&t), after);
}

#[test]
fn merge_squash_git_msg_format() {
    let (t, _feature, _master) = diverged();
    let saved = t.root.join("squash-msg.saved");
    t.executable(b".git/hooks/pre-commit", format!("#!/bin/sh\ncp .git/SQUASH_MSG '{}'\n", saved.display()).as_bytes());
    let reads = Runner::new();
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let env = UserEnv::for_test(&home.root, &global_config, &git_binary());
    let git = discover_git(&reads, &DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }, &Budget::rpc()).unwrap();
    let repo = t.repo(&reads, &git);
    let ops = Default::default();
    let cancel = CancelToken::new();
    let target = ResolvedTarget::Ref(ResolvedRef {
        raw: b"refs/heads/feature".to_vec(), short: OsString::from("feature"), kind: RefType::Head,
        oid: t.oid("refs/heads/feature"),
        object_oid: t.oid("refs/heads/feature"),
    });
    let ctx = ActionCtx {
        reads: &reads, ops: &ops, git: &git, repo: &repo, env: &env, network_env: &env, cancel: &cancel,
        deadline: actions::deadline(),
        write: WriteSettings { merge_squash_format: SquashFormat::GitSquashMsg, ..Default::default() },
        extras: &ActionExtras::default(),
    };
    let result = actions::execute(&ctx, &ResolvedAction::Merge { target, no_fast_forward: false, squash: true, no_commit: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[1].step, StepKind::CommitSquash);
    assert_eq!(result.steps[1].status, StepStatus::Succeeded);
    let expected = std::fs::read(&saved).expect("pre-commit hook must capture SQUASH_MSG before Git removes it");
    assert!(!expected.is_empty());
    let raw = t.git_bytes(&[OsString::from("cat-file"), OsString::from("commit"), OsString::from("HEAD")]);
    let actual = commit_message(&raw);
    assert_eq!(actual, expected.as_slice());
    assert!(actual.starts_with(b"Squashed commit of the following:"));
}

#[test]
fn merge_squash_no_commit_skips_commit() {
    let (t, _feature, master) = diverged();
    let f = ActionFixture::open(&t);
    let before = commit_count(&t);
    let result = merge(&f, ref_target(&f, "feature", RefType::Head), false, true, true).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Merge);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.oid("HEAD"), master);
    assert_eq!(commit_count(&t), before);
    assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 1, "squash must leave staged changes");
}

#[test]
fn merge_squash_staged_check_timeout_is_cancelled() {
    let (t, _feature, master) = diverged();
    let marker = t.root.join("diff-started");
    // Delegate every Git command except the post-squash staged check, which
    // blocks long enough for the action budget to expire.
    let wrapper = t.executable(
        b"slow-diff-git",
        format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = \"diff\" ]; then\n    : > '{}'\n    exec /bin/sleep 30\n  fi\ndone\nexec '{}' \"$@\"\n",
            marker.display(),
            git_binary().display()
        ).as_bytes(),
    );
    let reads = Runner::new();
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let env = UserEnv::for_test(&home.root, &global_config, &git_binary());
    let real = discover_git(&reads, &DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }, &Budget::rpc()).unwrap();
    let repo = t.repo(&reads, &real);
    let git = GitExec { path: wrapper, version: "fixture".into() };
    let ops = Default::default();
    let cancel = CancelToken::new();
    let target = ResolvedTarget::Ref(ResolvedRef {
        raw: b"refs/heads/feature".to_vec(), short: OsString::from("feature"), kind: RefType::Head,
        oid: t.oid("refs/heads/feature"),
        object_oid: t.oid("refs/heads/feature"),
    });
    let ctx = ActionCtx {
        reads: &reads, ops: &ops, git: &git, repo: &repo, env: &env, network_env: &env, cancel: &cancel,
        deadline: Instant::now() + Duration::from_secs(2),
        write: WriteSettings::default(),
        extras: &ActionExtras::default(),
    };
    let before = commit_count(&t);
    let result = actions::execute(&ctx, &ResolvedAction::Merge { target, no_fast_forward: false, squash: true, no_commit: false }).unwrap();
    assert!(marker.exists(), "the staged-change probe must have started");
    assert_eq!(result.status, ActionStatus::Cancelled);
    assert!(result.refresh, "the successful squash merge must still be reported for refresh");
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[0].step, StepKind::Merge);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].step, StepKind::CommitSquash);
    assert_eq!(result.steps[1].status, StepStatus::Cancelled);
    assert_eq!(result.steps[1].message.as_deref(), Some("已超时"));
    assert_eq!(t.oid("HEAD"), master, "a timed-out staged check must not add a commit");
    assert_eq!(commit_count(&t), before);
    assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 1, "the squash changes must remain staged");
}

#[test]
fn merge_conflict_failed_with_refresh() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"conflict", b"root\n"); t.commit("root");
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"conflict", b"feature\n"); t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"conflict", b"master\n"); t.commit("master");
    let f = ActionFixture::open(&t);
    let result = merge(&f, ref_target(&f, "feature", RefType::Head), false, false, false).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Merge);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().is_some_and(|m| !m.is_empty()));
    assert!(t.git_dirs().1.join("MERGE_HEAD").exists(), "conflict must stop the repository, not auto-abort");
}

#[test]
fn merge_uses_full_ref_when_branch_and_tag_share_name() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    t.git(&["branch", "v1"]);
    t.git(&["checkout", "-q", "v1"]);
    t.write(b"v", b"branch\n"); let branch = t.commit("branch v1");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n"); t.commit("master");
    t.git(&["tag", "v1", "HEAD"]);
    let tag = t.oid("refs/tags/v1");
    assert_ne!(branch, tag);
    let f = ActionFixture::open(&t);
    let result = merge(&f, ref_target(&f, "v1", RefType::Head), true, false, false).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(parents(&t, "HEAD"), 2);
    assert_eq!(t.oid("HEAD^2"), branch);
}

#[test]
fn rebase_and_ignore_date() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n");
    t.git(&["add", "--all"]);
    t.git(&["commit", "--date", "2001-01-01T00:00:00 +0000", "-m", "feature"]);
    let original = t.oid("HEAD");
    let old_author = t.git(&["show", "-s", "--format=%at", "HEAD"]);
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n"); let master = t.commit("master");
    t.git(&["switch", "-q", "feature"]);
    let f = ActionFixture::open(&t);
    let result = f.run(Action::Rebase { target: ref_target(&f, "master", RefType::Head), ignore_date: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Rebase);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_ne!(t.oid("HEAD"), original);
    assert_eq!(parents(&t, "HEAD"), 1);
    assert_eq!(t.oid("HEAD^"), master);
    t.git(&["merge-base", "--is-ancestor", master.as_str(), "HEAD"]);
    let times = t.git(&["log", "-1", "--format=%at %ct"]);
    let fields: Vec<&str> = times.split_whitespace().collect();
    assert_eq!(fields.len(), 2);
    assert_ne!(fields[0], old_author.as_str(), "--ignore-date must replace the author date");
    assert_eq!(fields[0], fields[1], "author and committer time must match after --ignore-date");
}
