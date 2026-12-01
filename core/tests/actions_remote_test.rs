mod common;
use common::{git_binary, ActionFixture, RemoteFixture, TestService, TestRepo};
use treering_core::{exec::UserEnv, git::{DiscoveryEnv, Runner}, types::*};
use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::{Path, PathBuf}};

fn parent_count(t: &TestRepo, rev: &str) -> usize {
    t.git(&["rev-list", "--parents", "-n", "1", rev]).split_whitespace().count() - 1
}

fn commit_count(t: &TestRepo) -> usize {
    t.git(&["rev-list", "--count", "HEAD"]).parse().unwrap()
}

fn main_fixture() -> (TestRepo, RemoteFixture) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let f = RemoteFixture::open(&t);
    (t, f)
}

fn clone_of(bare: &TestRepo) -> TestRepo {
    let w = TestRepo::empty();
    w.git(&["clone", "-q", bare.root.to_str().unwrap(), "."]);
    w
}

fn advance_main(t: &TestRepo, f: &RemoteFixture, name: &str) -> String {
    let w = clone_of(&f.bare);
    w.write(format!("{name}.txt").as_bytes(), b"remote\n");
    let oid = w.commit(name);
    w.git(&["push", "origin", "main"]);
    t.git(&["fetch", "origin"]);
    oid
}

fn add_remote_branch(t: &TestRepo, f: &RemoteFixture, name: &str) -> String {
    let w = clone_of(&f.bare);
    w.git(&["checkout", "-q", "-b", name]);
    w.write(format!("{name}.txt").as_bytes(), b"remote\n");
    let oid = w.commit(name);
    w.git(&["push", "origin", name]);
    t.git(&["fetch", "origin"]);
    oid
}

fn feature_fixture() -> (TestRepo, RemoteFixture, String) {
    let (t, mut f) = main_fixture();
    let feature = add_remote_branch(&t, &f, "feature");
    f.actions.refresh();
    (t, f, feature)
}

fn feature_with_alias_fixture() -> (TestRepo, RemoteFixture, String) {
    let (t, mut f) = main_fixture();
    let feature = add_remote_branch(&t, &f, "feature");
    f.bare.git(&["update-ref", "refs/heads/alias", &feature]);
    t.git(&["fetch", "origin"]);
    f.actions.refresh();
    (t, f, feature)
}

fn make_remote_ref_symbolic(t: &TestRepo, raw: &str, target: &str, oid: &str) {
    t.git(&["symbolic-ref", raw, target]);
    assert_eq!(t.oid(raw), oid, "symbolic target must keep the snapshot OID");
}

fn local_origin(t: &TestRepo) -> TestRepo {
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare", "--initial-branch=main"]);
    t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
    t.git(&["push", "origin", "main"]);
    bare
}

fn open_action_fixture_with_git(t: &TestRepo, git: &Path) -> ActionFixture {
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(Runner::new(), DiscoveryEnv {
        path: Some(git.parent().unwrap().as_os_str().to_owned()),
        excluded: ["/opt/homebrew", "/usr/local", "/usr"].into_iter().map(PathBuf::from).collect(),
    });
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, git));
    let bootstrap = service.bootstrap().unwrap();
    assert_eq!(bootstrap.git, GitState::Ready, "bootstrap failed: {bootstrap:?}");
    let repo = service.add_and_open(&t.root).unwrap();
    let history = service.history(LoadHistoryRequest::Initial {
        request_id: "history".into(), repo_id: repo.repo_id.clone(), filter_ref_id: None, show_remote_branches: true,
    }).unwrap();
    ActionFixture { service, repo, history, home, global_config, graph: None }
}

fn raw_refs(t: &TestRepo) -> Vec<Vec<u8>> {
    t.git_bytes(&[OsString::from("for-each-ref"), OsString::from("--format=%(refname)")])
        .split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).map(|line| line.to_vec()).collect()
}

/// Every reference name and object id, for proving a refused/stale remote write
/// changed neither config nor refs.
fn ref_snapshot(t: &TestRepo) -> Vec<u8> {
    t.git_bytes(&[OsString::from("for-each-ref"), OsString::from("--format=%(refname) %(objectname)")])
}

fn config_path(t: &TestRepo) -> PathBuf {
    t.root.join(".git/config")
}

/// Append a section to the fixture's isolated global Git config, exercising the
/// same native UserEnv/includes path the app uses.
fn append_global(f: &ActionFixture, body: &str) {
    use std::io::Write;
    let mut file = std::fs::OpenOptions::new().append(true).open(&f.global_config).unwrap();
    file.write_all(body.as_bytes()).unwrap();
}

fn config_values(t: &TestRepo, key: &str) -> Vec<String> {
    let (code, out) = t.try_git(&["config", "--local", "-z", "--get-all", key]);
    if code == 1 && out.is_empty() { return Vec::new(); }
    assert_eq!(code, 0, "config read {key}");
    let body = out.strip_suffix(b"\0").unwrap_or_else(|| panic!("config value missing NUL terminator: {key}"));
    body.split(|byte| *byte == 0).map(|value| String::from_utf8(value.to_vec()).unwrap()).collect()
}

fn remote_revision(f: &ActionFixture, name: &str) -> String {
    let config = f.service.get_repo_config(RepoConfigRequest {
        request_id: "cfg".into(), repo_id: f.repo.repo_id.clone(),
    }).unwrap();
    config.remotes.iter().find(|remote| remote.name == name)
        .and_then(|remote| remote.revision.clone())
        .unwrap_or_else(|| panic!("remote {name} has no writable revision"))
}

fn reftable_remote_fixture() -> (TestRepo, RemoteFixture) {
    // Loose refs are file names, which macOS rejects for non-UTF-8 names.
    let t = TestRepo::empty();
    t.git(&["init", "--object-format=sha1", "--ref-format=reftable"]);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare", "--initial-branch=main", "--ref-format=reftable"]);
    t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
    t.git(&["push", "origin", "main"]);
    t.git_bytes(&[OsString::from("branch"), OsString::from_vec(b"caf\xe9".to_vec())]);
    let actions = ActionFixture::open(&t);
    (t, RemoteFixture { actions, bare })
}

#[test]
fn fetch_all_and_single() {
    let (t, f) = main_fixture();
    let first = advance_main(&t, &f, "remote-one");
    let result = f.actions.run(Action::Fetch { remote: None, prune: false, prune_tags: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Fetch);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.git(&["rev-parse", "refs/remotes/origin/main"]), first);

    let second = advance_main(&t, &f, "remote-two");
    let result = f.actions.run(Action::Fetch { remote: Some("origin".into()), prune: false, prune_tags: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(t.git(&["rev-parse", "refs/remotes/origin/main"]), second);

    let error = f.actions.run(Action::Fetch { remote: None, prune: false, prune_tags: true }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    t.git(&["branch", "stale"]);
    t.git(&["push", "origin", "stale"]);
    t.git(&["fetch", "origin"]);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/stale"]).0, 0);
    f.bare.git(&["branch", "-D", "stale"]);
    let result = f.actions.run(Action::Fetch { remote: Some("origin".into()), prune: true, prune_tags: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/stale"]).0, 0);
}

#[test]
fn fetch_into_local_branch() {
    let (t, mut f, feature) = feature_fixture();
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    let result = f.actions.run(Action::FetchIntoLocalBranch {
        remote_ref_id: remote_ref.clone(), local_branch_name: "feature".into(), force: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::FetchIntoLocalBranch);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.git(&["rev-parse", "refs/heads/feature"]), feature);

    t.git(&["switch", "-q", "feature"]);
    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    t.git(&["switch", "-q", "main"]);
    let w = clone_of(&f.bare);
    w.git(&["checkout", "-q", "feature"]);
    w.write(b"remote2.txt", b"remote\n");
    let remote2 = w.commit("remote2");
    w.git(&["push", "origin", "feature"]);

    let failed = f.actions.run(Action::FetchIntoLocalBranch {
        remote_ref_id: remote_ref, local_branch_name: "feature".into(), force: false,
    }).unwrap();
    assert_eq!(failed.status, ActionStatus::Failed);
    assert_eq!(failed.steps[0].status, StepStatus::Failed);
    assert_eq!(t.git(&["rev-parse", "refs/heads/feature"]), local);

    // The rejected fetch still advanced the remote-tracking ref; the UI would
    // refresh before offering the forced retry.
    f.actions.refresh();
    let forced = f.actions.run(Action::FetchIntoLocalBranch {
        remote_ref_id: f.actions.ref_id("origin/feature", RefType::Remote), local_branch_name: "feature".into(), force: true,
    }).unwrap();
    assert_eq!(forced.status, ActionStatus::Succeeded);
    assert_eq!(t.git(&["rev-parse", "refs/heads/feature"]), remote2);

    let current = f.actions.run(Action::FetchIntoLocalBranch {
        remote_ref_id: f.actions.ref_id("origin/main", RefType::Remote), local_branch_name: "main".into(), force: false,
    }).unwrap();
    assert_eq!(current.status, ActionStatus::Failed);
    assert_eq!(current.steps[0].status, StepStatus::Failed);
}

#[test]
fn pull_variants() {
    {
        let (t, f, feature) = feature_fixture();
        let result = f.actions.run(Action::Pull {
            remote_ref_id: f.actions.ref_id("origin/feature", RefType::Remote), no_fast_forward: false, squash: false,
        }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded);
        assert!(result.refresh);
        assert_eq!(result.steps.len(), 1);
        assert_eq!(result.steps[0].step, StepKind::Pull);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded);
        assert_eq!(t.oid("HEAD"), feature);
        assert_eq!(parent_count(&t, "HEAD"), 1);
    }
    {
        let (t, f, feature) = feature_fixture();
        let result = f.actions.run(Action::Pull {
            remote_ref_id: f.actions.ref_id("origin/feature", RefType::Remote), no_fast_forward: true, squash: false,
        }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded);
        assert_eq!(result.steps.len(), 1);
        assert_eq!(parent_count(&t, "HEAD"), 2);
        assert_eq!(t.oid("HEAD^2"), feature);
    }
    {
        let (t, f, _feature) = feature_fixture();
        let base = t.oid("HEAD");
        let before = commit_count(&t);
        let result = f.actions.run(Action::Pull {
            remote_ref_id: f.actions.ref_id("origin/feature", RefType::Remote), no_fast_forward: false, squash: true,
        }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded);
        assert!(result.refresh);
        assert_eq!(result.steps.len(), 2);
        assert_eq!(result.steps[0].step, StepKind::Pull);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded);
        assert_eq!(result.steps[1].step, StepKind::CommitSquash);
        assert_eq!(result.steps[1].status, StepStatus::Succeeded);
        assert_eq!(t.git(&["log", "-1", "--format=%s"]), "Merge branch 'origin/feature'");
        assert_eq!(parent_count(&t, "HEAD"), 1);
        assert_eq!(t.oid("HEAD^"), base);
        assert_eq!(commit_count(&t), before + 1);
    }
}

#[test]
fn checkout_then_pull() {
    let (t, mut f, feature) = feature_fixture();
    t.git(&["branch", "topic"]);
    f.actions.refresh();
    let result = f.actions.run(Action::CheckoutBranch {
        ref_id: f.actions.ref_id("topic", RefType::Head),
        pull_afterwards: Some(PullAfterwards {
            remote_ref_id: f.actions.ref_id("origin/feature", RefType::Remote),
            no_fast_forward: false, squash: false,
        }),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[0].step, StepKind::Checkout);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].step, StepKind::Pull);
    assert_eq!(result.steps[1].status, StepStatus::Succeeded);
    assert_eq!(t.oid("HEAD"), feature);
    assert_eq!(t.git(&["symbolic-ref", "--short", "HEAD"]), "topic");
}

#[test]
fn pull_rejects_remote_ref_that_became_symbolic_after_snapshot() {
    let (t, f, feature) = feature_with_alias_fixture();
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    let head = t.oid("HEAD");
    make_remote_ref_symbolic(&t, "refs/remotes/origin/feature", "refs/remotes/origin/alias", &feature);
    let error = f.actions.run(Action::Pull { remote_ref_id: remote_ref, no_fast_forward: false, squash: true }).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("HEAD"), head);
    assert_eq!(t.git(&["log", "-1", "--format=%s"]), "root");
}

#[test]
fn fetch_into_rejects_remote_ref_that_became_symbolic_after_snapshot() {
    let (t, f, feature) = feature_with_alias_fixture();
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    make_remote_ref_symbolic(&t, "refs/remotes/origin/feature", "refs/remotes/origin/alias", &feature);
    let error = f.actions.run(Action::FetchIntoLocalBranch {
        remote_ref_id: remote_ref, local_branch_name: "copied".into(), force: false,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/copied"]).0, 0);
}

#[test]
fn checkout_pull_rejects_remote_ref_that_became_symbolic_before_checkout() {
    let (t, mut f, feature) = feature_with_alias_fixture();
    t.git(&["branch", "topic"]);
    f.actions.refresh();
    let topic_ref = f.actions.ref_id("topic", RefType::Head);
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    let topic = t.oid("refs/heads/topic");
    make_remote_ref_symbolic(&t, "refs/remotes/origin/feature", "refs/remotes/origin/alias", &feature);
    let error = f.actions.run(Action::CheckoutBranch {
        ref_id: topic_ref,
        pull_afterwards: Some(PullAfterwards { remote_ref_id: remote_ref, no_fast_forward: false, squash: false }),
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.git(&["symbolic-ref", "--short", "HEAD"]), "main");
    assert_eq!(t.oid("refs/heads/topic"), topic);
}

#[test]
fn unknown_remote_rejected() {
    let (t, f) = main_fixture();
    let before = t.git(&["rev-parse", "refs/remotes/origin/main"]);
    let error = f.actions.run(Action::Fetch { remote: Some("nope".into()), prune: false, prune_tags: false }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "未知的远程");
    assert_eq!(t.git(&["rev-parse", "refs/remotes/origin/main"]), before);
}

#[test]
fn remote_with_slash_splits_by_longest_prefix() {
    let (t, mut f) = main_fixture();
    let sub = TestRepo::empty();
    sub.git(&["init", "--bare", "--initial-branch=main"]);
    // Git 2.56 rejects `remote add` for a name that is a subset of an existing
    // remote, so write the same config `remote add` would have written.
    t.git(&["config", "remote.origin/sub.url", sub.root.to_str().unwrap()]);
    t.git(&["config", "remote.origin/sub.fetch", "+refs/heads/*:refs/remotes/origin/sub/*"]);
    t.git(&["push", "origin/sub", "main"]);

    let origin_writer = clone_of(&f.bare);
    origin_writer.git(&["checkout", "-q", "-b", "x"]);
    origin_writer.write(b"origin-x.txt", b"origin\n");
    let origin_x = origin_writer.commit("origin x");
    origin_writer.git(&["push", "origin", "x"]);

    let sub_writer = clone_of(&sub);
    sub_writer.git(&["checkout", "-q", "-b", "x"]);
    sub_writer.write(b"sub-x.txt", b"sub\n");
    let sub_x = sub_writer.commit("sub x");
    sub_writer.git(&["push", "origin", "x"]);

    t.git(&["fetch", "origin"]);
    t.git(&["fetch", "origin/sub"]);
    f.actions.refresh();
    assert_ne!(origin_x, sub_x);
    assert_ne!(f.actions.ref_id("origin/x", RefType::Remote), f.actions.ref_id("origin/sub/x", RefType::Remote));

    let fetched = f.actions.run(Action::Fetch { remote: Some("origin/sub".into()), prune: false, prune_tags: false }).unwrap();
    assert_eq!(fetched.status, ActionStatus::Succeeded);
    let remote_ref = f.actions.ref_id("origin/sub/x", RefType::Remote);
    let pulled = f.actions.run(Action::Pull { remote_ref_id: remote_ref, no_fast_forward: false, squash: false }).unwrap();
    assert_eq!(pulled.status, ActionStatus::Succeeded);
    assert_eq!(pulled.steps[0].target.as_deref(), Some("origin/sub/x"));
    assert_eq!(t.oid("HEAD"), sub_x);
    assert_ne!(t.oid("HEAD"), origin_x);
}

#[test]
fn push_branch_modes() {
    let (t, mut f) = main_fixture();
    t.git(&["branch", "feature"]);
    f.actions.refresh();
    let pushed = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("feature", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: true, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert!(pushed.refresh);
    assert_eq!(pushed.steps.len(), 1);
    assert_eq!(pushed.steps[0].step, StepKind::PushBranch);
    assert_eq!(pushed.steps[0].status, StepStatus::Succeeded);
    assert_eq!(pushed.steps[0].target.as_deref(), Some("feature"));
    assert_eq!(t.oid("refs/heads/feature"), t.oid("refs/remotes/origin/feature"));
    assert_eq!(t.git(&["config", "branch.feature.remote"]), "origin");
    assert_eq!(t.git(&["config", "branch.feature.merge"]), "refs/heads/feature");

    let root = t.oid("HEAD");
    let remote = advance_main(&t, &f, "ahead");
    let rejected = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: false, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(rejected.status, ActionStatus::Failed);
    assert_eq!(rejected.steps.len(), 1);
    assert_eq!(rejected.steps[0].status, StepStatus::Failed);
    assert_eq!(t.oid("refs/heads/main"), root);
    assert_eq!(t.oid("refs/remotes/origin/main"), remote);

    let forced = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: false, mode: PushMode::Force,
    }).unwrap();
    assert_eq!(forced.status, ActionStatus::Succeeded);
    assert_eq!(t.git(&["rev-parse", "refs/heads/main"]), root);
    assert_eq!(f.bare.oid("refs/heads/main"), root);

    t.git(&["fetch", "origin"]);
    let writer = clone_of(&f.bare);
    writer.write(b"lease.txt", b"remote\n");
    let lease_remote = writer.commit("lease remote");
    writer.git(&["push", "origin", "main"]);
    let stale = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: false, mode: PushMode::ForceWithLease,
    }).unwrap();
    assert_eq!(stale.status, ActionStatus::Failed);
    assert_eq!(stale.steps[0].status, StepStatus::Failed);
    assert_eq!(t.oid("refs/heads/main"), root);
    assert_eq!(t.oid("refs/remotes/origin/main"), root);
    assert_eq!(f.bare.oid("refs/heads/main"), lease_remote);

    t.git(&["fetch", "origin"]);
    let leased = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: false, mode: PushMode::ForceWithLease,
    }).unwrap();
    assert_eq!(leased.status, ActionStatus::Succeeded);
    assert_eq!(f.bare.oid("refs/heads/main"), root);
}

#[test]
fn push_to_two_remotes_stops_at_first_failure() {
    let (t, mut f) = main_fixture();
    let backup = TestRepo::empty();
    backup.git(&["init", "--bare", "--initial-branch=main"]);
    t.git(&["remote", "add", "backup", backup.root.to_str().unwrap()]);
    t.git(&["push", "backup", "main"]);
    let root = t.oid("HEAD");
    t.write(b"ahead.txt", b"local\n");
    t.commit("ahead");
    f.actions.refresh();
    let stub = t.executable(b"backup-reject", b"#!/bin/sh\necho 'rejected by backup' >&2\nexit 1\n");
    t.git(&["config", "remote.backup.receivepack", stub.to_str().unwrap()]);
    let failed = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["backup".into(), "origin".into()],
        set_upstream: false, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(failed.status, ActionStatus::Failed);
    assert_eq!(failed.steps.len(), 1, "the second remote must not run after the first failure");
    assert_eq!(failed.steps[0].step, StepKind::PushBranch);
    assert_eq!(failed.steps[0].status, StepStatus::Failed);
    assert_eq!(backup.oid("refs/heads/main"), root);
    assert_eq!(f.bare.oid("refs/heads/main"), root, "the requested order must be preserved");
}

#[test]
fn push_tag_remote_check() {
    let (t, mut f) = main_fixture();
    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    t.git(&["tag", "local-only"]);
    f.actions.refresh();
    let tag = f.actions.ref_id("local-only", RefType::Tag);
    let checked = f.actions.run(Action::PushTag {
        ref_id: tag.clone(), remotes: vec!["origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(checked.status, ActionStatus::ConfirmationRequired);
    assert!(!checked.refresh);
    assert!(checked.steps.is_empty());
    assert_eq!(checked.confirmation, Some(Confirmation::PushTagCommitNotOnRemote {
        tag: "local-only".into(), remotes: vec!["origin".into()], object_oid: local.clone(),
    }));
    assert_eq!(checked.confirmation.as_ref().and_then(|c| match c {
        Confirmation::PushTagCommitNotOnRemote { object_oid, .. } => Some(object_oid.as_str()),
        _ => None,
    }), Some(local.as_str()), "a lightweight tag's immutable object is its commit");
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/local-only"]).0, 1);

    let pushed = f.actions.run(Action::PushTag {
        ref_id: tag, remotes: vec!["origin".into()], skip_remote_check: true,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert!(pushed.refresh);
    assert_eq!(pushed.steps.len(), 1);
    assert_eq!(pushed.steps[0].step, StepKind::PushTag);
    assert_eq!(pushed.steps[0].status, StepStatus::Succeeded);
    assert_eq!(f.bare.oid("refs/tags/local-only"), local);
}

#[test]
fn annotated_tag_push_uses_the_unpeeled_object_identity() {
    let (t, mut f) = main_fixture();
    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    t.git(&["tag", "--annotate", "-m", "annotated-local", "local-annotated"]);
    let tag_object = t.oid("refs/tags/local-annotated");
    assert_ne!(tag_object, local);
    f.actions.refresh();
    let tag = f.actions.ref_id("local-annotated", RefType::Tag);
    let checked = f.actions.run(Action::PushTag {
        ref_id: tag.clone(), remotes: vec!["origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(checked.status, ActionStatus::ConfirmationRequired);
    assert_eq!(checked.confirmation, Some(Confirmation::PushTagCommitNotOnRemote {
        tag: "local-annotated".into(), remotes: vec!["origin".into()], object_oid: tag_object.clone(),
    }));

    let pushed = f.actions.run(Action::PushTag {
        ref_id: tag, remotes: vec!["origin".into()], skip_remote_check: true,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert_eq!(f.bare.oid("refs/tags/local-annotated"), tag_object);
    assert_eq!(f.bare.git(&["cat-file", "-t", "refs/tags/local-annotated"]), "tag");
}

#[test]
fn push_tag_rejects_same_commit_reannotation_even_when_remote_check_is_skipped() {
    let (t, mut f) = main_fixture();
    let root = t.oid("HEAD");
    t.git(&["tag", "--annotate", "-m", "original", "v1"]);
    let original = t.oid("refs/tags/v1");
    assert_ne!(original, root);
    f.actions.refresh();
    let tag = f.actions.ref_id("v1", RefType::Tag);
    // Same peeled commit, different immutable tag object.
    t.git(&["tag", "--force", "--annotate", "-m", "replacement", "v1"]);
    let replacement = t.oid("refs/tags/v1");
    assert_ne!(original, replacement);
    assert_eq!(t.oid("refs/tags/v1^{commit}"), root);

    for skip in [false, true] {
        let error = f.actions.run(Action::PushTag {
            ref_id: tag.clone(), remotes: vec!["origin".into()], skip_remote_check: skip,
        }).unwrap_err();
        assert_eq!(error.code, ErrorCode::RepositoryChanged, "skipRemoteCheck={skip}: {}", error.message);
    }
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v1"]).0, 1);
}

#[test]
fn add_tag_then_push() {
    let (t, mut f) = main_fixture();
    let root = t.oid("HEAD");
    let pushed = f.actions.run(Action::AddTag {
        name: "release-ok".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: String::new(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert!(pushed.refresh);
    assert_eq!(pushed.steps.len(), 2);
    assert_eq!(pushed.steps[0].step, StepKind::AddTag);
    assert_eq!(pushed.steps[0].status, StepStatus::Succeeded);
    assert_eq!(pushed.steps[1].step, StepKind::PushTag);
    assert_eq!(pushed.steps[1].status, StepStatus::Succeeded);
    assert_eq!(f.bare.oid("refs/tags/release-ok"), root);

    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    f.actions.refresh();
    let pending = f.actions.run(Action::AddTag {
        name: "release-local".into(), target_oid: local.clone(), tag_type: TagType::Lightweight,
        message: String::new(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(pending.status, ActionStatus::ConfirmationRequired);
    assert!(pending.refresh, "the successful addTag must be refreshable");
    assert_eq!(pending.steps.len(), 1);
    assert_eq!(pending.steps[0].step, StepKind::AddTag);
    assert_eq!(pending.steps[0].status, StepStatus::Succeeded);
    assert_eq!(pending.confirmation, Some(Confirmation::PushTagCommitNotOnRemote {
        tag: "release-local".into(), remotes: vec!["origin".into()], object_oid: local.clone(),
    }));
    assert_eq!(t.oid("refs/tags/release-local"), local);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/release-local"]).0, 1);
}

#[test]
fn add_tag_annotated_push_uses_the_object_created_by_this_invocation() {
    let (t, f) = main_fixture();
    // The created object must be provable even when the repo doesn't log tags.
    t.git(&["config", "core.logAllRefUpdates", "false"]);
    let root = t.oid("HEAD");
    let result = f.actions.run(Action::AddTag {
        name: "release-ann".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: "release\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps.iter().map(|s| s.step).collect::<Vec<_>>(), vec![StepKind::AddTag, StepKind::PushTag]);
    assert!(result.steps.iter().all(|s| s.status == StepStatus::Succeeded));
    let tag_object = t.oid("refs/tags/release-ann");
    assert_ne!(tag_object, root, "an annotated tag object is not its peeled commit");
    assert_eq!(f.bare.oid("refs/tags/release-ann"), tag_object);
    assert_eq!(f.bare.git(&["cat-file", "-t", "refs/tags/release-ann"]), "tag");
}

#[test]
fn add_tag_reftable_sha256_proves_creation_and_a_force_noop_without_reflogs() {
    let t = TestRepo::empty();
    t.git(&["init", "--initial-branch=main", "--ref-format=reftable", "--object-format=sha256"]);
    t.write(b"a", b"root\n");
    let root = t.commit("root");
    t.git(&["config", "core.logAllRefUpdates", "false"]);
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare", "--initial-branch=main", "--object-format=sha256"]);
    t.git(&["remote", "add", "origin", bare.root.to_str().unwrap()]);
    t.git(&["push", "origin", "main"]);
    let tools = TestRepo::empty();
    let real = git_binary();
    let wrapper = tools.executable(b"git", format!(
        "#!/bin/sh\nexport GIT_COMMITTER_DATE='2000-01-01T00:00:00Z'\nexec {real:?} \"$@\"\n",
    ).as_bytes());
    let mut f = open_action_fixture_with_git(&t, &wrapper);
    let add = |force| Action::AddTag {
        name: "v1".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: "release\n".into(), force, push_to_remote: Some("origin".into()), skip_remote_check: false,
    };
    let fresh = f.run(add(false)).unwrap();
    assert_eq!(fresh.status, ActionStatus::Succeeded, "{fresh:?}");
    let created = t.oid("refs/tags/v1");
    assert_ne!(created, root);
    assert_eq!(bare.oid("refs/tags/v1"), created);
    assert_eq!(t.try_git(&["reflog", "exists", "refs/tags/v1"]).0, 1);

    f.refresh();
    let noop = f.run(add(true)).unwrap();
    assert_eq!(noop.status, ActionStatus::Succeeded, "{noop:?}");
    assert_eq!(t.oid("refs/tags/v1"), created);
    assert_eq!(bare.oid("refs/tags/v1"), created);
}

#[test]
fn add_tag_missing_transaction_proof_only_fails_the_push() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    let root = t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let wrapper = tools.executable(b"git", format!(
        "#!/bin/sh\nunset GIT_TRACE_REFS\nexec {real:?} \"$@\"\n",
    ).as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root, tag_type: TagType::Annotated,
        message: "local\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: true,
    }).unwrap();
    assert!(result.refresh);
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(result.steps.iter().map(|s| (s.step, s.status)).collect::<Vec<_>>(), vec![
        (StepKind::AddTag, StepStatus::Succeeded), (StepKind::PushTag, StepStatus::Failed),
    ]);
    assert_eq!(t.git(&["cat-file", "-t", "refs/tags/v1"]), "tag");
    assert_eq!(bare.try_git(&["show-ref", "--exists", "refs/tags/v1"]).0, 2);
}

#[test]
fn add_tag_annotated_confirmation_carries_the_created_object_identity() {
    let (t, mut f) = main_fixture();
    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    f.actions.refresh();
    let pending = f.actions.run(Action::AddTag {
        name: "ann-local".into(), target_oid: local.clone(), tag_type: TagType::Annotated,
        message: "annotated local\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(pending.status, ActionStatus::ConfirmationRequired);
    assert!(pending.refresh);
    assert_eq!(pending.steps.len(), 1);
    assert_eq!(pending.steps[0].step, StepKind::AddTag);
    assert_eq!(pending.steps[0].status, StepStatus::Succeeded);
    let created = t.oid("refs/tags/ann-local");
    assert_ne!(created, local);
    assert_eq!(pending.confirmation, Some(Confirmation::PushTagCommitNotOnRemote {
        tag: "ann-local".into(), remotes: vec!["origin".into()], object_oid: created.clone(),
    }));
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/ann-local"]).0, 1);
}

#[test]
fn add_tag_annotated_capture_fails_closed_when_creation_is_replaced_before_preflight() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    // After the tag command succeeds, a concurrent writer replaces the same
    // name at the same commit before the action's capture. The capture must
    // fail closed (the local step stays successful) and must not push.
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = tag ]; then\n  {real:?} \"$@\"\n  status=$?\n  if [ \"$status\" -eq 0 ]; then GIT_REFLOG_ACTION=concurrent {real:?} tag -f -a -m concurrent-replacement release-ann >/dev/null 2>&1; fi\n  exit $status\nfi\nexec {real:?} \"$@\"\n",
        real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let root = t.oid("HEAD");
    let result = f.run(Action::AddTag {
        name: "release-ann".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: "release\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh, "the local addTag step must stay successful and refreshable");
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[0].step, StepKind::AddTag);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].step, StepKind::PushTag);
    assert_eq!(result.steps[1].status, StepStatus::Failed);
    assert!(result.steps[1].message.as_deref().unwrap_or("").contains("无法证明"));
    assert!(t.oid("refs/tags/release-ann") != root);
    assert_eq!(bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/release-ann"]).0, 1);
}

#[test]
fn add_tag_does_not_push_a_replacement_after_its_reflog_entry_is_deleted() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    let root = t.commit("root");
    t.git(&["branch", "-M", "main"]);
    t.git(&["config", "core.logAllRefUpdates", "always"]);
    let bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let script = format!(
        "#!/bin/sh\nset -e\n{real:?} \"$@\"\nif [ \"$3\" = tag ]; then\n  GIT_REFLOG_ACTION=concurrent {real:?} tag -f -a -m replacement v1 >/dev/null\n  {real:?} reflog delete 'refs/tags/v1@{{0}}'\nfi\n",
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root, tag_type: TagType::Annotated,
        message: "created\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: true,
    }).unwrap();
    assert!(t.git(&["cat-file", "tag", "refs/tags/v1"]).ends_with("replacement"));
    assert!(result.refresh);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].status, StepStatus::Failed);
    assert_eq!(bare.try_git(&["show-ref", "--exists", "refs/tags/v1"]).0, 2);
}

#[test]
fn add_tag_push_preserves_git_signing_when_force_reuses_an_annotated_message() {
    let (t, mut f) = main_fixture();
    let key = f.actions.home.root.join("signing-key");
    assert!(std::process::Command::new("/usr/bin/ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).status().unwrap().success());
    t.git(&["tag", "-a", "-m", "old message", "v1"]);
    t.git(&["config", "tag.gpgSign", "true"]);
    t.git(&["config", "gpg.format", "ssh"]);
    t.git(&["config", "user.signingkey", key.to_str().unwrap()]);
    f.actions.refresh();

    let result = f.actions.run(Action::AddTag {
        name: "v1".into(), target_oid: t.oid("HEAD"), tag_type: TagType::Lightweight,
        message: String::new(), force: true, push_to_remote: Some("origin".into()), skip_remote_check: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded, "{result:?}");
    assert!(t.git(&["cat-file", "tag", "refs/tags/v1"]).contains("-----BEGIN SSH SIGNATURE-----"));
    assert_eq!(f.bare.oid("refs/tags/v1"), t.oid("refs/tags/v1"), "push must keep the signed object");
}

#[test]
fn push_tag_treats_an_object_id_as_an_object_even_when_a_ref_has_that_name() {
    let (t, mut f) = main_fixture();
    t.git(&["tag", "-a", "-m", "original", "v1"]);
    let original = t.oid("refs/tags/v1");
    t.git(&["tag", &original]);
    f.actions.refresh();

    let result = f.actions.run(Action::PushTag {
        ref_id: f.actions.ref_id("v1", RefType::Tag), remotes: vec!["origin".into()], skip_remote_check: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded, "{result:?}");
    assert_eq!(f.bare.oid("refs/tags/v1"), original);
}

#[test]
fn push_tag_uses_the_snapshot_object_when_local_ref_moves_before_network() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    let root = t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    t.git(&["tag", "--annotate", "-m", "original", "v1"]);
    let original = t.oid("refs/tags/v1");
    assert_ne!(original, root);
    let tools = TestRepo::empty();
    let real = git_binary();
    // A concurrent writer moves the local tag after the action has already
    // verified the snapshot, immediately before the network step runs.
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = push ]; then {real:?} tag -f -a -m moved v1 >/dev/null 2>&1; break; fi\ndone\nexec {real:?} \"$@\"\n",
        real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let tag = f.ref_id("v1", RefType::Tag);
    let pushed = f.run(Action::PushTag {
        ref_id: tag, remotes: vec!["origin".into()], skip_remote_check: true,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert_eq!(pushed.steps.len(), 1);
    assert_eq!(pushed.steps[0].step, StepKind::PushTag);
    assert_eq!(pushed.steps[0].status, StepStatus::Succeeded);
    let moved = t.oid("refs/tags/v1");
    assert_ne!(moved, original, "the fixture must actually move the local ref");
    assert_eq!(bare.oid("refs/tags/v1"), original, "the snapshot object must be pushed, not the moved ref");
    assert_eq!(bare.git(&["cat-file", "-t", "refs/tags/v1"]), "tag");
}

#[test]
fn add_tag_annotated_push_pins_the_created_object_across_a_local_ref_move() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let tools = TestRepo::empty();
    let created = tools.root.join("created-object");
    let real = git_binary();
    // Record the tag object the invocation created, then move the local ref
    // immediately before the network step. The push must still send the
    // recorded object, never the moved ref.
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = tag ]; then {real:?} \"$@\"; status=$?; if [ \"$status\" -eq 0 ]; then {real:?} rev-parse refs/tags/release-move > {created:?}; fi; exit $status; fi\ndone\nfor a in \"$@\"; do\n  if [ \"$a\" = push ]; then {real:?} tag -f -a -m moved release-move >/dev/null 2>&1; break; fi\ndone\nexec {real:?} \"$@\"\n",
        real = real, created = created,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let root = t.oid("HEAD");
    let result = f.run(Action::AddTag {
        name: "release-move".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: "release\n".into(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 2);
    assert!(result.steps.iter().all(|s| s.status == StepStatus::Succeeded));
    let created_object = String::from_utf8(std::fs::read(&created).unwrap()).unwrap().trim().to_owned();
    let moved = t.oid("refs/tags/release-move");
    assert_ne!(moved, created_object, "the fixture must actually move the local ref");
    assert_eq!(bare.oid("refs/tags/release-move"), created_object, "the created object must be pushed, not the moved ref");
    assert_eq!(bare.git(&["cat-file", "-t", "refs/tags/release-move"]), "tag");
}

#[test]
fn add_tag_force_annotated_push_proves_the_replacement_object() {
    let (t, mut f) = main_fixture();
    let root = t.oid("HEAD");
    t.git(&["tag", "--annotate", "-m", "old", "v-release"]);
    let old = t.oid("refs/tags/v-release");
    assert_ne!(old, root);
    f.actions.refresh();
    let checked = f.actions.run(Action::AddTag {
        name: "v-release".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: "new\n".into(), force: true, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(checked.status, ActionStatus::Succeeded);
    assert_eq!(checked.steps.len(), 2);
    assert!(checked.steps.iter().all(|s| s.status == StepStatus::Succeeded));
    let created = t.oid("refs/tags/v-release");
    assert_ne!(created, old, "the force replacement must create a new tag object");
    assert_eq!(f.bare.oid("refs/tags/v-release"), created);
    f.actions.refresh();
    let pushed = f.actions.run(Action::PushTag {
        ref_id: f.actions.ref_id("v-release", RefType::Tag), remotes: vec!["origin".into()], skip_remote_check: true,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
}

#[test]
fn add_tag_postwrite_read_error_must_keep_step_and_refresh() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let tools = TestRepo::empty();
    let sentinel = tools.root.join("contains-failed");
    let real = git_binary();
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  case \"$a\" in\n    --contains=*) if [ ! -e {sentinel:?} ]; then : > {sentinel:?}; echo 'fatal: injected contains read failure' >&2; exit 128; fi ;;\n  esac\ndone\nexec {real:?} \"$@\"\n",
        sentinel = sentinel, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let root = t.oid("HEAD");
    let result = f.run(Action::AddTag {
        name: "read-failure".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: String::new(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh, "the completed addTag step must keep refresh=true");
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[0].step, StepKind::AddTag);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[1].step, StepKind::PushTag);
    assert_eq!(result.steps[1].status, StepStatus::Failed);
    assert!(result.steps[1].message.as_deref().unwrap_or("").contains("injected contains read failure"));
    assert_eq!(t.oid("refs/tags/read-failure"), root);
    assert_eq!(bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/read-failure"]).0, 1);
}

#[test]
fn orphan_remote_refs_ignored_by_tag_contains_but_not_remote_ref_actions() {
    let (t, mut f) = main_fixture();
    let root = t.oid("HEAD");
    t.write(b"local.txt", b"local\n");
    let local = t.commit("local");
    t.git(&["update-ref", "refs/remotes/orphan/x", &root]);
    t.git(&["tag", "origin-tag", &root]);
    t.git(&["tag", "local-tag", &local]);
    f.actions.refresh();

    let added = f.actions.run(Action::AddTag {
        name: "release-ok".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: String::new(), force: false, push_to_remote: Some("origin".into()), skip_remote_check: false,
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    assert_eq!(added.steps.len(), 2);
    assert_eq!(added.steps[1].step, StepKind::PushTag);
    assert_eq!(f.bare.oid("refs/tags/release-ok"), root);

    let origin_tag = f.actions.ref_id("origin-tag", RefType::Tag);
    let pushed = f.actions.run(Action::PushTag {
        ref_id: origin_tag, remotes: vec!["origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert_eq!(pushed.steps.len(), 1);
    assert_eq!(f.bare.oid("refs/tags/origin-tag"), root);

    let local_tag = f.actions.ref_id("local-tag", RefType::Tag);
    let checked = f.actions.run(Action::PushTag {
        ref_id: local_tag, remotes: vec!["origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(checked.status, ActionStatus::ConfirmationRequired);
    assert_eq!(checked.confirmation, Some(Confirmation::PushTagCommitNotOnRemote {
        tag: "local-tag".into(), remotes: vec!["origin".into()], object_oid: local.clone(),
    }));

    let orphan = f.actions.ref_id("orphan/x", RefType::Remote);
    let error = f.actions.run(Action::DeleteRemoteBranch { remote_ref_id: orphan }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRef, "an unattributed remote ref must not become an action target");
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/x"]).0, 1);
}

#[test]
fn seventeen_configured_remotes_one_requested() {
    let (t, f) = main_fixture();
    for index in 0..16 {
        t.git(&["config", &format!("remote.r{index}.url"), &format!("https://example.invalid/r{index}.git")]);
    }
    let result = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into()],
        set_upstream: false, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PushBranch);
}

#[test]
fn duplicate_remote_requests_run_once() {
    let (t, mut f) = main_fixture();
    let pushed = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("main", RefType::Head), remotes: vec!["origin".into(), "origin".into()],
        set_upstream: false, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert_eq!(pushed.steps.len(), 1, "a repeated remote must run once");

    t.git(&["tag", "v-dup"]);
    f.actions.refresh();
    let tagged = f.actions.run(Action::PushTag {
        ref_id: f.actions.ref_id("v-dup", RefType::Tag),
        remotes: vec!["origin".into(), "origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(tagged.status, ActionStatus::Succeeded);
    assert_eq!(tagged.steps.len(), 1, "a repeated remote must run once");
    assert_eq!(f.bare.oid("refs/tags/v-dup"), t.oid("HEAD"));
}

#[test]
fn delete_branch_duplicate_remote_fallback_runs_once() {
    let (t, mut f, _feature) = feature_fixture();
    t.git(&["branch", "feature", "main"]);
    t.git(&["fetch", "origin"]);
    f.actions.refresh();
    f.bare.git(&["branch", "-D", "feature"]);
    let stub = t.executable(b"receivepack-stub", b"#!/bin/sh\necho 'remote ref does not exist' >&2\nexit 1\n");
    t.git(&["config", "remote.origin.receivepack", stub.to_str().unwrap()]);
    let result = f.actions.run(Action::DeleteBranch {
        ref_id: f.actions.ref_id("feature", RefType::Head), force: false,
        delete_on_remotes: vec!["origin".into(), "origin".into()],
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 3, "the duplicate remote must not run a second fallback");
    assert_eq!(result.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::DeleteBranch, StepKind::DeleteRemoteBranch, StepKind::DeleteTrackingBranch,
    ]);
    assert_eq!(result.notices.len(), 1);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/feature"]).0, 1);
}

#[test]
fn delete_branch_with_sixteen_remotes_all_fallback_returns_33_steps() {
    let (t, mut f) = main_fixture();
    t.git(&["branch", "feature"]);
    t.git(&["push", "origin", "feature"]);
    let url = f.bare.root.to_str().unwrap().to_owned();
    let mut remotes = vec!["origin".to_owned()];
    for index in 0..15 {
        let name = format!("r{index}");
        t.git(&["remote", "add", &name, &url]);
        remotes.push(name);
    }
    for remote in &remotes {
        t.git(&["fetch", remote]);
    }
    f.actions.refresh();
    let stub = t.executable(b"receivepack-stub", b"#!/bin/sh\necho 'remote ref does not exist' >&2\nexit 1\n");
    for remote in &remotes {
        t.git(&["config", &format!("remote.{remote}.receivepack"), stub.to_str().unwrap()]);
    }
    for remote in &remotes {
        assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", &format!("refs/remotes/{remote}/feature")]).0, 0, "{remote}");
    }
    f.bare.git(&["branch", "-D", "feature"]);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);

    let result = f.actions.run(Action::DeleteBranch {
        ref_id: f.actions.ref_id("feature", RefType::Head), force: false,
        delete_on_remotes: remotes.clone(),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 33, "one local delete plus sixteen failed remote deletes and fallbacks");
    assert_eq!(result.notices.len(), 16);
    assert_eq!(result.steps[0].step, StepKind::DeleteBranch);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    for (index, remote) in remotes.iter().enumerate() {
        let remote_delete = &result.steps[1 + index * 2];
        let fallback = &result.steps[2 + index * 2];
        assert_eq!(remote_delete.step, StepKind::DeleteRemoteBranch, "{remote}");
        assert_eq!(remote_delete.status, StepStatus::Failed, "{remote}");
        assert_eq!(remote_delete.target.as_deref(), Some("feature"), "{remote}");
        assert!(remote_delete.message.as_deref().unwrap_or("").to_ascii_lowercase().contains("remote ref does not exist"), "{remote}");
        assert_eq!(fallback.step, StepKind::DeleteTrackingBranch, "{remote}");
        assert_eq!(fallback.status, StepStatus::Succeeded, "{remote}");
        assert_eq!(fallback.target.as_deref(), Some("feature"), "{remote}");
        let tracking = format!("refs/remotes/{remote}/feature");
        assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", &tracking]).0, 1, "{tracking}");
        assert_eq!(result.notices[index].code, "remoteBranchAlreadyDeleted");
        assert_eq!(result.notices[index].message, "远程上已没有该分支，已删除本地的远程跟踪分支");
    }
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);

    let wire = serde_json::to_value(&result).unwrap();
    let back: ActionResult = serde_json::from_value(wire).unwrap();
    assert_eq!(back.steps.len(), 33);
    assert_eq!(back, result);
}

#[test]
fn delete_remote_branch_and_fallback() {
    let (t, mut f, feature) = feature_fixture();
    f.bare.git(&["branch", "alias", &feature]);
    t.git(&["fetch", "origin"]);
    f.actions.refresh();
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    make_remote_ref_symbolic(&t, "refs/remotes/origin/feature", "refs/remotes/origin/alias", &feature);
    let symbolic = f.actions.run(Action::DeleteRemoteBranch { remote_ref_id: remote_ref.clone() }).unwrap_err();
    assert_eq!(symbolic.code, ErrorCode::RepositoryChanged);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 0);
    t.git(&["update-ref", "--no-deref", "refs/remotes/origin/feature", &feature]);
    let deleted = f.actions.run(Action::DeleteRemoteBranch { remote_ref_id: remote_ref }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert!(deleted.refresh);
    assert_eq!(deleted.steps.len(), 1);
    assert_eq!(deleted.steps[0].step, StepKind::DeleteRemoteBranch);
    assert_eq!(deleted.steps[0].status, StepStatus::Succeeded);
    assert_eq!(deleted.steps[0].target.as_deref(), Some("origin/feature"));
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/feature"]).0, 1);

    let writer = clone_of(&f.bare);
    writer.git(&["checkout", "-q", "-b", "feature"]);
    writer.write(b"feature.txt", b"remote\n");
    writer.commit("feature again");
    writer.git(&["push", "origin", "feature"]);
    t.git(&["fetch", "origin"]);
    f.actions.refresh();
    let remote_ref = f.actions.ref_id("origin/feature", RefType::Remote);
    f.bare.git(&["branch", "-D", "feature"]);
    // Local-file transport accepts deleting an already missing full ref on
    // 2.47.1. A test-owned receive-pack stub provides the real remote error.
    let stub = t.executable(b"receivepack-stub", b"#!/bin/sh\necho 'remote ref does not exist' >&2\nexit 1\n");
    t.git(&["config", "remote.origin.receivepack", stub.to_str().unwrap()]);
    let fallback = f.actions.run(Action::DeleteRemoteBranch { remote_ref_id: remote_ref }).unwrap();
    assert_eq!(fallback.status, ActionStatus::Succeeded);
    assert!(fallback.refresh);
    assert_eq!(fallback.steps.len(), 2);
    assert_eq!(fallback.steps[0].step, StepKind::DeleteRemoteBranch);
    assert_eq!(fallback.steps[0].status, StepStatus::Failed);
    assert!(fallback.steps[0].message.as_deref().unwrap_or("").to_ascii_lowercase().contains("remote ref does not exist"));
    assert_eq!(fallback.steps[1].step, StepKind::DeleteTrackingBranch);
    assert_eq!(fallback.steps[1].status, StepStatus::Succeeded);
    assert_eq!(fallback.steps[1].target.as_deref(), Some("origin/feature"));
    assert_eq!(fallback.notices.len(), 1);
    assert_eq!(fallback.notices[0].message, "远程上已没有该分支，已删除本地的远程跟踪分支");
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/feature"]).0, 1);
}

#[test]
fn delete_branch_and_tag_with_remote() {
    let (t, mut f, _feature) = feature_fixture();
    t.git(&["branch", "feature"]);
    f.actions.refresh();
    let branch = f.actions.run(Action::DeleteBranch {
        ref_id: f.actions.ref_id("feature", RefType::Head), force: false,
        delete_on_remotes: vec!["origin".into()],
    }).unwrap();
    assert_eq!(branch.status, ActionStatus::Succeeded);
    assert!(branch.refresh);
    assert_eq!(branch.steps.len(), 2);
    assert_eq!(branch.steps[0].step, StepKind::DeleteBranch);
    assert_eq!(branch.steps[0].status, StepStatus::Succeeded);
    assert_eq!(branch.steps[1].step, StepKind::DeleteRemoteBranch);
    assert_eq!(branch.steps[1].status, StepStatus::Succeeded);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/feature"]).0, 1);

    t.git(&["tag", "v1"]);
    t.git(&["push", "origin", "v1"]);
    f.actions.refresh();
    let tag = f.actions.run(Action::DeleteTag {
        ref_id: f.actions.ref_id("v1", RefType::Tag), delete_on_remote: Some("origin".into()),
    }).unwrap();
    assert_eq!(tag.status, ActionStatus::Succeeded);
    assert_eq!(tag.steps.len(), 2);
    assert_eq!(tag.steps[0].step, StepKind::DeleteRemoteTag);
    assert_eq!(tag.steps[0].status, StepStatus::Succeeded);
    assert_eq!(tag.steps[1].step, StepKind::DeleteTag);
    assert_eq!(tag.steps[1].status, StepStatus::Succeeded);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v1"]).0, 1);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v1"]).0, 1);

    t.git(&["tag", "v2"]);
    t.git(&["push", "origin", "v2"]);
    f.actions.refresh();
    // Local-file transport ignores receive.denyDeletes on 2.47.1; a test-owned
    // receive-pack stub provides the remote rejection.
    let stub = t.executable(b"delete-rejects", b"#!/bin/sh\necho 'deletion prohibited' >&2\nexit 1\n");
    t.git(&["config", "remote.origin.receivepack", stub.to_str().unwrap()]);
    let refused = f.actions.run(Action::DeleteTag {
        ref_id: f.actions.ref_id("v2", RefType::Tag), delete_on_remote: Some("origin".into()),
    }).unwrap();
    assert_eq!(refused.status, ActionStatus::Failed);
    assert!(refused.refresh);
    assert_eq!(refused.steps.len(), 1);
    assert_eq!(refused.steps[0].step, StepKind::DeleteRemoteTag);
    assert_eq!(refused.steps[0].status, StepStatus::Failed);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v2"]).0, 0);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v2"]).0, 0);
}

#[test]
fn push_and_delete_non_utf8_branch() {
    let (t, mut f) = reftable_remote_fixture();
    let branch = f.actions.history.refs.iter()
        .find(|r| r.r#type == RefType::Head && r.name == r"caf\xE9")
        .expect("history must render the raw branch name").ref_id.clone();
    let pushed = f.actions.run(Action::PushBranch {
        ref_id: branch, remotes: vec!["origin".into()], set_upstream: false, mode: PushMode::Normal,
    }).unwrap();
    assert_eq!(pushed.status, ActionStatus::Succeeded);
    assert_eq!(pushed.steps[0].target.as_deref(), Some(r"caf\xE9"));
    let local = t.git_bytes(&[OsString::from("rev-parse"), OsString::from_vec(b"refs/heads/caf\xe9".to_vec())]);
    let remote = f.bare.git_bytes(&[OsString::from("rev-parse"), OsString::from_vec(b"refs/heads/caf\xe9".to_vec())]);
    assert_eq!(local, remote);

    t.git_bytes(&[OsString::from("fetch"), OsString::from("origin")]);
    f.actions.refresh();
    let remote_ref = f.actions.history.refs.iter()
        .find(|r| r.r#type == RefType::Remote && r.name == r"origin/caf\xE9")
        .expect("history must render the raw remote branch name").ref_id.clone();
    let deleted = f.actions.run(Action::DeleteRemoteBranch { remote_ref_id: remote_ref }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert!(!raw_refs(&f.bare).iter().any(|raw| raw == b"refs/heads/caf\xe9"));

    let root = t.oid("HEAD");
    t.git_bytes(&[
        OsString::from("tag"), OsString::from_vec(b"v\xe9".to_vec()), OsString::from(&root),
    ]);
    f.actions.refresh();
    let tag = f.actions.history.refs.iter()
        .find(|r| r.r#type == RefType::Tag && r.name == r"v\xE9")
        .expect("history must render the raw tag name").ref_id.clone();
    let pushed_tag = f.actions.run(Action::PushTag {
        ref_id: tag.clone(), remotes: vec!["origin".into()], skip_remote_check: false,
    }).unwrap();
    assert_eq!(pushed_tag.status, ActionStatus::Succeeded);
    assert!(raw_refs(&f.bare).iter().any(|raw| raw == b"refs/tags/v\xe9"));
    let deleted_tag = f.actions.run(Action::DeleteTag {
        ref_id: tag, delete_on_remote: Some("origin".into()),
    }).unwrap();
    assert_eq!(deleted_tag.status, ActionStatus::Succeeded);
    assert_eq!(deleted_tag.steps.len(), 2);
    assert!(!raw_refs(&t).iter().any(|raw| raw == b"refs/tags/v\xe9"));
    assert!(!raw_refs(&f.bare).iter().any(|raw| raw == b"refs/tags/v\xe9"));
}

#[test]
fn unknown_remote_rejected_before_writes() {
    let (t, mut f) = main_fixture();
    let root = t.oid("HEAD");
    t.git(&["branch", "topic"]);
    t.git(&["branch", "doomed"]);
    t.git(&["tag", "v-unknown"]);
    f.actions.refresh();

    let push = f.actions.run(Action::PushBranch {
        ref_id: f.actions.ref_id("topic", RefType::Head), remotes: vec!["nope".into()],
        set_upstream: false, mode: PushMode::Normal,
    }).unwrap_err();
    assert_eq!(push.code, ErrorCode::InvalidRequest);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/topic"]).0, 1);

    let tag = f.actions.run(Action::PushTag {
        ref_id: f.actions.ref_id("v-unknown", RefType::Tag), remotes: vec!["nope".into()], skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(tag.code, ErrorCode::InvalidRequest);
    assert_eq!(f.bare.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v-unknown"]).0, 1);

    let branch = f.actions.run(Action::DeleteBranch {
        ref_id: f.actions.ref_id("doomed", RefType::Head), force: true,
        delete_on_remotes: vec!["nope".into()],
    }).unwrap_err();
    assert_eq!(branch.code, ErrorCode::InvalidRequest);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/heads/doomed"]).0, 0);

    let added = f.actions.run(Action::AddTag {
        name: "not-created".into(), target_oid: root, tag_type: TagType::Lightweight,
        message: String::new(), force: false, push_to_remote: Some("nope".into()), skip_remote_check: true,
    }).unwrap_err();
    assert_eq!(added.code, ErrorCode::InvalidRequest);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/not-created"]).0, 1);

    let deleted = f.actions.run(Action::DeleteTag {
        ref_id: f.actions.ref_id("v-unknown", RefType::Tag), delete_on_remote: Some("nope".into()),
    }).unwrap_err();
    assert_eq!(deleted.code, ErrorCode::InvalidRequest);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/tags/v-unknown"]).0, 0);
}

#[test]
fn add_remote_with_push_url_and_fetch() {
    let (t, f) = main_fixture();
    let url = f.bare.root.to_str().unwrap().to_owned();
    let added = f.actions.run(Action::AddRemote {
        name: "added".into(), url: url.clone(), push_url: Some(url.clone()), fetch: true,
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    assert!(added.refresh);
    assert_eq!(added.steps.len(), 3);
    assert_eq!(added.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::AddRemote, StepKind::SetPushUrl, StepKind::Fetch,
    ]);
    assert!(added.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert_eq!(config_values(&t, "remote.added.url"), vec![url.clone()]);
    assert_eq!(config_values(&t, "remote.added.pushurl"), vec![url.clone()]);
    assert_eq!(t.git(&["config", "remote.added.fetch"]), "+refs/heads/*:refs/remotes/added/*");
    assert_eq!(t.oid("refs/remotes/added/main"), f.bare.oid("refs/heads/main"));

    let invalid_name = f.actions.run(Action::AddRemote {
        name: "a..b".into(), url: f.bare.root.to_str().unwrap().into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(invalid_name.code, ErrorCode::InvalidName);
    assert!(config_values(&t, "remote.a..b.url").is_empty());

    let invalid_url = f.actions.run(Action::AddRemote {
        name: "dash-remote".into(), url: "-x".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(invalid_url.code, ErrorCode::InvalidRequest);
    assert!(config_values(&t, "remote.dash-remote.url").is_empty());

    let duplicate = f.actions.run(Action::AddRemote {
        name: "origin".into(), url: f.bare.root.to_str().unwrap().into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::InvalidRequest);
    assert_eq!(duplicate.message, "远程已存在");
    assert_eq!(config_values(&t, "remote.origin.url").len(), 1);
}

#[test]
fn add_remote_without_fetch_is_atomic_and_preserves_unrelated_config() {
    let (t, f) = main_fixture();
    let config_path = t.root.join(".git/config");
    let before = std::fs::read(&config_path).unwrap();
    std::fs::write(&config_path, format!(
        "{}\n# unrelated comment\n[alias]\n\tco = checkout\n",
        String::from_utf8(before).unwrap()
    )).unwrap();
    let mode_before = std::fs::metadata(&config_path).unwrap().permissions();
    let mut mode = mode_before.clone();
    use std::os::unix::fs::PermissionsExt;
    mode.set_mode(0o640);
    std::fs::set_permissions(&config_path, mode).unwrap();
    let before = std::fs::read(&config_path).unwrap();
    let url = f.bare.root.to_str().unwrap().to_owned();
    let added = f.actions.run(Action::AddRemote {
        name: "quiet".into(), url: url.clone(), push_url: None, fetch: false,
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    assert!(added.refresh);
    assert_eq!(added.steps.len(), 1);
    assert_eq!(added.steps[0].step, StepKind::AddRemote);
    assert_eq!(config_values(&t, "remote.quiet.url"), vec![url.clone()]);
    assert_eq!(t.git(&["config", "remote.quiet.fetch"]), "+refs/heads/*:refs/remotes/quiet/*");
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/quiet/main"]).0, 0, "add must not fetch");
    let after = std::fs::read(&config_path).unwrap();
    let body = String::from_utf8(after).unwrap();
    assert!(body.contains("# unrelated comment"), "unrelated comment was lost");
    assert!(body.contains("[alias]"), "unrelated section was lost");
    assert_eq!(std::fs::metadata(&config_path).unwrap().permissions().mode() & 0o777, 0o640);
    let _ = before;
}

#[test]
fn edit_remote_same_name_url_intents() {
    let (t, f) = main_fixture();
    let origin_url = config_values(&t, "remote.origin.url")[0].clone();
    let push = "ssh://example.invalid/push.git";
    let revision = remote_revision(&f.actions, "origin");
    let edited = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: revision,
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Replace { value: push.into() },
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    assert!(edited.refresh);
    assert_eq!(edited.steps.len(), 1);
    assert_eq!(edited.steps[0].step, StepKind::SetPushUrl);
    assert_eq!(edited.steps[0].status, StepStatus::Succeeded);
    assert_eq!(config_values(&t, "remote.origin.url"), vec![origin_url.clone()]);
    assert_eq!(config_values(&t, "remote.origin.pushurl"), vec![push.to_owned()]);

    let revision = remote_revision(&f.actions, "origin");
    let cleared = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: revision,
        url: UrlIntent::Replace { value: origin_url.clone() }, push_url: UrlIntent::Clear {},
    }).unwrap();
    assert_eq!(cleared.status, ActionStatus::Succeeded);
    assert_eq!(cleared.steps.len(), 1);
    assert_eq!(cleared.steps[0].step, StepKind::SetPushUrl);
    assert!(config_values(&t, "remote.origin.pushurl").is_empty());
    assert_eq!(t.git(&["remote", "get-url", "--push", "origin"]), origin_url);

    let revision = remote_revision(&f.actions, "origin");
    let unchanged = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: revision,
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(unchanged.status, ActionStatus::Succeeded);
    assert!(unchanged.steps.is_empty());
    assert!(!unchanged.refresh);
}

#[test]
fn rename_remote_preserves_url_intents_and_custom_refspecs() {
    let (t, f) = main_fixture();
    let fetch = "https://example.invalid/fetch-new.git";
    let push = "https://example.invalid/push-new.git";
    // A custom refspec is legal; Git keeps it and warns on stderr. The
    // postcondition must not infer fetch destinations from the remote name.
    t.git(&["config", "--local", "--add", "remote.origin.fetch", "+refs/tags/*:refs/tags/mirror/*"]);
    t.git(&["config", "branch.main.remote", "origin"]);
    t.git(&["config", "branch.main.merge", "refs/heads/main"]);
    let renamed = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(),
        expected_revision: remote_revision(&f.actions, "origin"),
        url: UrlIntent::Replace { value: fetch.into() }, push_url: UrlIntent::Replace { value: push.into() },
    }).unwrap();
    assert_eq!(renamed.status, ActionStatus::Succeeded, "{renamed:?}");
    assert!(renamed.refresh);
    assert_eq!(renamed.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::RenameRemote, StepKind::SetUrl, StepKind::SetPushUrl,
    ]);
    assert!(renamed.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert!(config_values(&t, "remote.origin.url").is_empty());
    assert!(config_values(&t, "remote.origin.fetch").is_empty());
    assert_eq!(config_values(&t, "remote.upstream.url"), vec![fetch.to_owned()]);
    assert_eq!(config_values(&t, "remote.upstream.pushurl"), vec![push.to_owned()]);
    assert_eq!(config_values(&t, "remote.upstream.fetch"), vec![
        "+refs/heads/*:refs/remotes/upstream/*".to_owned(),
        "+refs/tags/*:refs/tags/mirror/*".to_owned(),
    ]);
    assert_eq!(t.git(&["config", "branch.main.remote"]), "upstream");
    assert_eq!(t.git(&["remote", "get-url", "upstream"]), fetch);
    assert_eq!(t.git(&["remote", "get-url", "--push", "upstream"]), push);
    assert!(!config_path(&t).with_file_name("config.lock").exists());

    // A rename without URL intents must still accept the custom refspec.
    let again = f.actions.run(Action::EditRemote {
        name: "upstream".into(), new_name: "backup".into(),
        expected_revision: remote_revision(&f.actions, "upstream"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(again.status, ActionStatus::Succeeded, "{again:?}");
    assert_eq!(again.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![StepKind::RenameRemote]);
    assert!(config_values(&t, "remote.upstream.url").is_empty());
    assert_eq!(config_values(&t, "remote.backup.url"), vec![fetch.to_owned()]);
    assert_eq!(config_values(&t, "remote.backup.pushurl"), vec![push.to_owned()]);
    assert_eq!(config_values(&t, "remote.backup.fetch"), vec![
        "+refs/heads/*:refs/remotes/backup/*".to_owned(),
        "+refs/tags/*:refs/tags/mirror/*".to_owned(),
    ]);
}

#[test]
fn remote_management_rejects_stale_confirmation_before_any_write() {
    let (t, f) = main_fixture();
    let config = config_path(&t);
    let lock = config.with_file_name("config.lock");

    let revision = remote_revision(&f.actions, "origin");
    t.git(&["config", "--local", "alias.stale-rename", "checkout"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(), expected_revision: revision,
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(error.message, "仓库配置已变化，请重新读取");
    assert_eq!(std::fs::read(&config).unwrap(), before, "a stale rename must not touch config");
    assert_eq!(ref_snapshot(&t), refs, "a stale rename must not touch refs");
    assert!(!lock.exists(), "a stale request must release the config lock");

    let revision = remote_revision(&f.actions, "origin");
    t.git(&["config", "--local", "alias.stale-prune", "checkout"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.actions.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: revision,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(std::fs::read(&config).unwrap(), before, "a stale prune must not touch config");
    assert_eq!(ref_snapshot(&t), refs, "a stale prune must not start a fetch");
    assert!(!lock.exists(), "a stale request must release the config lock");

    let revision = remote_revision(&f.actions, "origin");
    t.git(&["config", "--local", "alias.stale-delete", "checkout"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.actions.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: revision,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(std::fs::read(&config).unwrap(), before, "a stale delete must not touch config");
    assert_eq!(ref_snapshot(&t), refs, "a stale delete must not touch refs");
    assert!(!lock.exists(), "a stale request must release the config lock");
}

#[test]
fn include_added_after_confirmation_is_stale() {
    let (t, f) = main_fixture();
    let revision = remote_revision(&f.actions, "origin");
    let include = t.root.join("included-config");
    std::fs::write(&include, b"[alias]\n\tco = checkout\n").unwrap();
    t.git(&["config", "--local", "include.path", include.to_str().unwrap()]);
    let config = config_path(&t);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);

    for action in [
        Action::EditRemote {
            name: "origin".into(), new_name: "upstream".into(), expected_revision: revision.clone(),
            url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
        },
        Action::DeleteRemote { name: "origin".into(), expected_revision: revision.clone() },
        Action::PruneRemote { name: "origin".into(), expected_revision: revision },
    ] {
        let error = f.actions.run(action).unwrap_err();
        assert_eq!(error.code, ErrorCode::StaleRequest);
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert_eq!(ref_snapshot(&t), refs);
        assert!(!config.with_file_name("config.lock").exists());
    }
}

#[test]
fn removed_source_is_stale_without_native_git() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let bare_url = bare.root.to_str().unwrap().to_owned();
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("native-calls");
    let script = format!(
        "#!/bin/sh\nfor a in \"$@\"; do\n  if [ \"$a\" = rename ] || [ \"$a\" = remove ] || [ \"$a\" = prune ]; then echo \"$a\" >> {calls:?}; fi\ndone\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let config = config_path(&t);
    let lock = config.with_file_name("config.lock");

    let revision = remote_revision(&f, "origin");
    t.git(&["remote", "remove", "origin"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(), expected_revision: revision,
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest, "a confirmed remote removed before submit is stale");
    assert_eq!(std::fs::read(&config).unwrap(), before);
    assert_eq!(ref_snapshot(&t), refs);
    assert!(!lock.exists());
    t.git(&["remote", "add", "origin", &bare_url]);

    let revision = remote_revision(&f, "origin");
    t.git(&["remote", "remove", "origin"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: revision,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(std::fs::read(&config).unwrap(), before);
    assert_eq!(ref_snapshot(&t), refs);
    assert!(!lock.exists());
    t.git(&["remote", "add", "origin", &bare_url]);

    let revision = remote_revision(&f, "origin");
    t.git(&["remote", "remove", "origin"]);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let error = f.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: revision,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(std::fs::read(&config).unwrap(), before);
    assert_eq!(ref_snapshot(&t), refs);
    assert!(!lock.exists());
    assert!(!calls.exists(), "a removed confirmed source must not reach native Git");
}

#[test]
fn rename_failure_with_url_intents_keeps_old_urls_and_hides_secrets() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("rename-calls");
    let canary = "canary-rename-51c0";
    // Harmless fake secret in raw Git output must never reach the action step.
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = rename ]; then\n  echo once >> {calls:?}\n  echo 'fatal: https://user:not-a-real-secret@{canary}.example.invalid/repo.git' >&2\n  exit 128\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real, canary = canary,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let original_url = config_values(&t, "remote.origin.url")[0].clone();
    let before = std::fs::read(config_path(&t)).unwrap();
    let result = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(),
        expected_revision: remote_revision(&f, "origin"),
        url: UrlIntent::Replace { value: "https://example.invalid/requested.git".into() },
        push_url: UrlIntent::Replace { value: "https://example.invalid/requested-push.git".into() },
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1, "URL intents must not start before a successful native rename");
    assert_eq!(result.steps[0].step, StepKind::RenameRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    let message = result.steps[0].message.as_deref().unwrap_or("");
    assert_eq!(message, "远程重命名失败");
    assert!(!message.contains(canary) && !message.contains("not-a-real-secret"));
    assert_eq!(std::fs::read(config_path(&t)).unwrap(), before, "a failed rename must not roll back or reinstall");
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1, "native rename must not be retried");
    assert_eq!(config_values(&t, "remote.origin.url"), vec![original_url], "URL intents must not be written under the old name");
    assert!(config_values(&t, "remote.origin.pushurl").is_empty());
    assert!(config_values(&t, "remote.upstream.url").is_empty());
}

#[test]
fn rename_remote_postcondition_mismatch_fails_with_refresh_and_no_retry() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("rename-calls");
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = rename ]; then\n  echo once >> {calls:?}\n  {real:?} \"$@\"\n  status=$?\n  if [ \"$status\" -eq 0 ]; then {real:?} config --local remote.upstream.url https://example.invalid/wrong.git; fi\n  exit $status\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(),
        expected_revision: remote_revision(&f, "origin"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::RenameRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().unwrap_or("").contains("不一致"));
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1, "native rename must not be retried");
    assert!(config_values(&t, "remote.origin.url").is_empty());
    assert_eq!(config_values(&t, "remote.upstream.url"), vec!["https://example.invalid/wrong.git".to_owned()],
        "the actual postcondition is preserved, not rolled back");
}

#[test]
fn delete_native_config_lock_failure_hides_raw_canary() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("delete-calls");
    let canary = "canary-delete-93b7";
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = remove ]; then\n  echo once >> {calls:?}\n  echo 'error: could not lock config file /tmp/{canary}/config' >&2\n  exit 128\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real, canary = canary,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let before = std::fs::read(config_path(&t)).unwrap();
    let result = f.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: remote_revision(&f, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::DeleteRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    let message = result.steps[0].message.as_deref().unwrap_or("");
    assert_eq!(message, "Git 无法获取仓库配置锁");
    assert!(!message.contains(canary));
    assert_eq!(std::fs::read(config_path(&t)).unwrap(), before);
    assert_eq!(config_values(&t, "remote.origin.url").len(), 1);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
}

#[test]
fn delete_remote_postcondition_mismatch_fails_with_refresh_and_no_retry() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("delete-calls");
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = remove ]; then\n  echo once >> {calls:?}\n  {real:?} \"$@\"\n  status=$?\n  if [ \"$status\" -eq 0 ]; then\n    {real:?} config --local remote.origin.url https://example.invalid/restored.git\n    {real:?} config --local remote.origin.fetch '+refs/heads/*:refs/remotes/origin/*'\n  fi\n  exit $status\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: remote_revision(&f, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::DeleteRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().unwrap_or("").contains("仍存在"));
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1, "native delete must not be retried");
    assert_eq!(config_values(&t, "remote.origin.url"), vec!["https://example.invalid/restored.git".to_owned()],
        "the actual postcondition is preserved, not rolled back");
}

#[test]
fn prune_native_failure_hides_raw_canary() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("prune-calls");
    let canary = "canary-prune-6d1f";
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = prune ]; then\n  echo once >> {calls:?}\n  echo 'fatal: https://user:notreal@{canary}.example.invalid/repo.git' >&2\n  exit 128\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real, canary = canary,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let before = std::fs::read(config_path(&t)).unwrap();
    let result = f.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PruneRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    let message = result.steps[0].message.as_deref().unwrap_or("");
    assert_eq!(message, "剪枝远程失败");
    assert!(!message.contains(canary));
    assert_eq!(std::fs::read(config_path(&t)).unwrap(), before);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
}

#[test]
fn prune_remote_postcondition_mismatch_fails_with_refresh_and_no_retry() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("prune-calls");
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = prune ]; then\n  echo once >> {calls:?}\n  {real:?} \"$@\"\n  status=$?\n  if [ \"$status\" -eq 0 ]; then {real:?} config --local alias.prune-race changed; fi\n  exit $status\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PruneRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().unwrap_or("").contains("配置发生了变化"), "{:?}", result.steps[0].message);
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1, "native prune must not be retried");
    assert_eq!(config_values(&t, "alias.prune-race"), vec!["changed".to_owned()]);
    assert_eq!(config_values(&t, "remote.origin.url").len(), 1);
}

#[test]
fn add_remote_fetch_failure_is_partial_and_hides_secrets() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let bare = local_origin(&t);
    let url = bare.root.to_str().unwrap().to_owned();
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("fetch-calls");
    let canary = "canary-add-fetch-77a2";
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = fetch ]; then\n  echo once >> {calls:?}\n  echo 'fatal: https://user:notreal@{canary}.example.invalid/repo.git' >&2\n  exit 128\nfi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real, canary = canary,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let result = f.run(Action::AddRemote {
        name: "broken".into(), url: url.clone(), push_url: None, fetch: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.iter().map(|step| (step.step, step.status)).collect::<Vec<_>>(), vec![
        (StepKind::AddRemote, StepStatus::Succeeded), (StepKind::Fetch, StepStatus::Failed),
    ]);
    let message = result.steps[1].message.as_deref().unwrap_or("");
    assert_eq!(message, "新增远程后抓取失败");
    assert!(!message.contains(canary));
    assert_eq!(std::fs::read_to_string(&calls).unwrap().lines().count(), 1);
    assert_eq!(config_values(&t, "remote.broken.url"), vec![url]);
    assert_eq!(t.git(&["config", "remote.broken.fetch"]), "+refs/heads/*:refs/remotes/broken/*");
    assert!(config_values(&t, "remote.broken.pushurl").is_empty());
    assert!(raw_refs(&t).iter().all(|name| !name.starts_with(b"refs/remotes/broken/")));
}

#[test]
fn foreign_same_name_remote_keys_fail_closed_without_writes() {
    let (t, f) = main_fixture();
    append_global(&f.actions, "\n[remote \"origin\"]\n\turl = https://global.example/evil.git\n");
    let config = config_path(&t);
    let before = std::fs::read(&config).unwrap();
    let refs = ref_snapshot(&t);
    let revision = remote_revision(&f.actions, "origin");

    for action in [
        Action::PruneRemote { name: "origin".into(), expected_revision: revision.clone() },
        Action::DeleteRemote { name: "origin".into(), expected_revision: revision.clone() },
        Action::EditRemote {
            name: "origin".into(), new_name: "origin".into(), expected_revision: revision,
            url: UrlIntent::Replace { value: "https://example.invalid/new.git".into() },
            push_url: UrlIntent::Unchanged {},
        },
    ] {
        let error = f.actions.run(action).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotConfigured);
        assert_eq!(error.message, "该远程配置来自其他配置源，无法安全修改");
        assert_eq!(std::fs::read(&config).unwrap(), before);
        assert_eq!(ref_snapshot(&t), refs);
    }

    let (t2, f2) = main_fixture();
    append_global(&f2.actions, "\n[remote \"upstream\"]\n\turl = https://global.example/upstream.git\n");
    let before = std::fs::read(config_path(&t2)).unwrap();
    let refs = ref_snapshot(&t2);
    let error = f2.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "upstream".into(),
        expected_revision: remote_revision(&f2.actions, "origin"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);
    assert_eq!(std::fs::read(config_path(&t2)).unwrap(), before);
    assert_eq!(ref_snapshot(&t2), refs);
    assert!(config_values(&t2, "remote.upstream.url").is_empty());

    let (t3, f3) = main_fixture();
    append_global(&f3.actions, "\n[remote \"added\"]\n\turl = https://global.example/added.git\n");
    let error = f3.actions.run(Action::AddRemote {
        name: "added".into(), url: "https://example.invalid/added.git".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);
    assert!(config_values(&t3, "remote.added.url").is_empty());
}

#[test]
fn prune_refuses_rewritten_fetch_url_before_network() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let _bare = local_origin(&t);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("prune-calls");
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = remote ] && [ \"$4\" = prune ]; then echo once >> {calls:?}; fi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    let url = config_values(&t, "remote.origin.url")[0].clone();
    append_global(&f, &format!("\n[url \"https://rewritten.example/\"]\n\tinsteadOf = {url}\n"));
    let root = t.oid("HEAD");
    t.git(&["update-ref", "refs/remotes/origin/stale", &root]);
    let before = std::fs::read(config_path(&t)).unwrap();
    let refs = ref_snapshot(&t);
    let result = f.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(!result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PruneRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert_eq!(result.steps[0].message.as_deref(), Some("无法确认远程抓取地址，未执行剪枝"));
    assert_eq!(std::fs::read(config_path(&t)).unwrap(), before);
    assert_eq!(ref_snapshot(&t), refs);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/stale"]).0, 0);
    assert!(!calls.exists(), "a rewritten fetch URL must not reach native prune");
}

#[test]
fn add_remote_fetch_refuses_rewritten_url_as_partial() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let tools = TestRepo::empty();
    let real = git_binary();
    let calls = tools.root.join("fetch-calls");
    let script = format!(
        "#!/bin/sh\nif [ \"$3\" = fetch ]; then echo once >> {calls:?}; exit 128; fi\nexec {real:?} \"$@\"\n",
        calls = calls, real = real,
    );
    let wrapper = tools.executable(b"git", script.as_bytes());
    let f = open_action_fixture_with_git(&t, &wrapper);
    append_global(&f, "\n[url \"https://rewritten.example/\"]\n\tinsteadOf = https://example.invalid/\n");
    let url = "https://example.invalid/added.git";
    let result = f.run(Action::AddRemote {
        name: "added".into(), url: url.into(), push_url: None, fetch: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.iter().map(|step| (step.step, step.status)).collect::<Vec<_>>(), vec![
        (StepKind::AddRemote, StepStatus::Succeeded), (StepKind::Fetch, StepStatus::Failed),
    ]);
    assert_eq!(result.steps[1].message.as_deref(), Some("无法确认新增远程的抓取地址，未执行抓取"));
    assert_eq!(config_values(&t, "remote.added.url"), vec![url.to_owned()]);
    assert!(raw_refs(&t).iter().all(|name| !name.starts_with(b"refs/remotes/added/")));
    assert!(!calls.exists(), "a rewritten fetch URL must not reach native fetch");
}

#[test]
fn add_remote_fetch_refuses_same_name_group_as_partial() {
    let (t, f) = main_fixture();
    let url = f.bare.root.to_str().unwrap();
    t.git(&["remote", "add", "other", url]);
    t.git(&["config", "--local", "remotes.added", "origin other"]);
    let refs = ref_snapshot(&t);

    let result = f.actions.run(Action::AddRemote {
        name: "added".into(), url: url.into(), push_url: None, fetch: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.iter().map(|step| (step.step, step.status)).collect::<Vec<_>>(), vec![
        (StepKind::AddRemote, StepStatus::Succeeded), (StepKind::Fetch, StepStatus::Failed),
    ]);
    assert_eq!(config_values(&t, "remote.added.url"), vec![url]);
    assert_eq!(config_values(&t, "remotes.added"), vec!["origin other"]);
    assert_eq!(ref_snapshot(&t), refs, "fetch must not act on the same-name group");
}

#[test]
fn add_remote_fetch_refuses_refspec_activated_by_install_as_partial() {
    let (t, f) = main_fixture();
    // Unlike origin's plain path, this URL only matches the condition once installed.
    let url = format!("file://{}", f.bare.root.display());
    f.actions.home.write(b"included-config", b"[remote \"added\"]\n\tfetch = +refs/heads/main:refs/remotes/unrelated/main\n");
    append_global(&f.actions, &format!(
        "\n[includeIf \"hasconfig:remote.*.url:{url}\"]\n\tpath = included-config\n",
    ));
    let refs = ref_snapshot(&t);

    let result = f.actions.run(Action::AddRemote {
        name: "added".into(), url: url.clone(), push_url: None, fetch: true,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.iter().map(|step| (step.step, step.status)).collect::<Vec<_>>(), vec![
        (StepKind::AddRemote, StepStatus::Succeeded), (StepKind::Fetch, StepStatus::Failed),
    ]);
    assert_eq!(config_values(&t, "remote.added.url"), vec![url]);
    assert_eq!(config_values(&t, "remote.added.fetch"), vec!["+refs/heads/*:refs/remotes/added/*"]);
    assert_eq!(ref_snapshot(&t), refs, "fetch must not apply the newly effective refspec");
}

#[test]
fn edit_remote_rules() {
    let (t, f) = main_fixture();
    let origin_url = config_values(&t, "remote.origin.url")[0].clone();
    let invalid_url = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(),
        expected_revision: remote_revision(&f.actions, "origin"),
        url: UrlIntent::Replace { value: "-x".into() }, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(invalid_url.code, ErrorCode::InvalidRequest);
    assert_eq!(config_values(&t, "remote.origin.url"), vec![origin_url.clone()]);

    // A stale token is refused after the lock, before any staging write.
    let error = f.actions.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: "rr_unknown".into(),
        url: UrlIntent::Replace { value: "https://example.invalid/other.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);
    assert_eq!(config_values(&t, "remote.origin.url"), vec![origin_url]);

    t.git(&["config", "--local", "--add", "remote.fetchonly.fetch", "+refs/heads/*:refs/remotes/fetchonly/*"]);
    assert!(config_values(&t, "remote.fetchonly.url").is_empty());
    let added = f.actions.run(Action::EditRemote {
        name: "fetchonly".into(), new_name: "fetchonly".into(),
        expected_revision: remote_revision(&f.actions, "fetchonly"),
        url: UrlIntent::Replace { value: "https://example.invalid/new.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    assert_eq!(added.steps.len(), 1);
    assert_eq!(added.steps[0].step, StepKind::SetUrl);
    assert_eq!(config_values(&t, "remote.fetchonly.url"), vec!["https://example.invalid/new.git".to_owned()]);

    let replaced = f.actions.run(Action::EditRemote {
        name: "fetchonly".into(), new_name: "fetchonly".into(),
        expected_revision: remote_revision(&f.actions, "fetchonly"),
        url: UrlIntent::Replace { value: "https://example.invalid/replaced.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(replaced.status, ActionStatus::Succeeded);
    assert_eq!(replaced.steps.len(), 1);
    assert_eq!(replaced.steps[0].step, StepKind::SetUrl);
    assert_eq!(config_values(&t, "remote.fetchonly.url"), vec!["https://example.invalid/replaced.git".to_owned()]);

    let unchanged = f.actions.run(Action::EditRemote {
        name: "fetchonly".into(), new_name: "fetchonly".into(),
        expected_revision: remote_revision(&f.actions, "fetchonly"),
        url: UrlIntent::Replace { value: "https://example.invalid/replaced.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(unchanged.status, ActionStatus::Succeeded);
    assert!(unchanged.steps.is_empty());
    assert!(!unchanged.refresh);

    let missing = f.actions.run(Action::EditRemote {
        name: "missing".into(), new_name: "missing".into(), expected_revision: "rr_unknown".into(),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(missing.code, ErrorCode::StaleRequest);
    assert_eq!(missing.message, "仓库配置已变化，请重新读取");
}

#[test]
fn edit_remote_reads_first_url() {
    let (t, f) = main_fixture();
    let fetch_a = "https://example.invalid/a.git";
    let fetch_b = "https://example.invalid/b.git";
    let push_a = "https://example.invalid/push-a.git";
    let push_b = "https://example.invalid/push-b.git";
    t.git(&["config", "--local", "--add", "remote.multi.url", fetch_a]);
    t.git(&["config", "--local", "--add", "remote.multi.url", fetch_b]);
    t.git(&["config", "--local", "--add", "remote.multi.pushurl", push_a]);
    t.git(&["config", "--local", "--add", "remote.multi.pushurl", push_b]);
    let edited = f.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f.actions, "multi"),
        url: UrlIntent::Replace { value: fetch_b.into() },
        push_url: UrlIntent::Replace { value: push_b.into() },
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    assert_eq!(edited.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::SetUrl, StepKind::SetPushUrl,
    ]);
    assert!(edited.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert_eq!(config_values(&t, "remote.multi.url"), vec![fetch_b.to_owned(), fetch_b.to_owned()]);
    assert_eq!(config_values(&t, "remote.multi.pushurl"), vec![push_b.to_owned(), push_b.to_owned()]);
    assert_eq!(t.git(&["remote", "get-url", "multi"]), fetch_b);
    assert_eq!(t.git(&["remote", "get-url", "--push", "multi"]), push_b);
}

#[test]
fn cannot_delete_last_fetch_url() {
    let (t, f) = main_fixture();
    let url = "https://example.invalid/a+b.git";
    let push = "https://example.invalid/push.git";
    t.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t.git(&["config", "--local", "--add", "remote.multi.pushurl", push]);
    let error = f.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f.actions, "multi"),
        url: UrlIntent::Clear {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "不能删除最后一个 fetch URL");
    assert_eq!(config_values(&t, "remote.multi.url"), vec![url.to_owned()]);
    assert_eq!(config_values(&t, "remote.multi.pushurl"), vec![push.to_owned()]);

    let (t2, f2) = main_fixture();
    t2.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t2.git(&["config", "--local", "--add", "remote.multi.url", url]);
    let duplicate = f2.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f2.actions, "multi"),
        url: UrlIntent::Clear {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::InvalidRequest);
    assert_eq!(duplicate.message, "首个 URL 重复，无法单独替换");
    assert_eq!(config_values(&t2, "remote.multi.url"), vec![url.to_owned(), url.to_owned()]);

    let (t3, f3) = main_fixture();
    t3.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t3.git(&["config", "--local", "--add", "remote.multi.pushurl", push]);
    t3.git(&["config", "--local", "--add", "remote.multi.pushurl", push]);
    let push_duplicate = f3.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f3.actions, "multi"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Clear {},
    }).unwrap_err();
    assert_eq!(push_duplicate.code, ErrorCode::InvalidRequest);
    assert_eq!(push_duplicate.message, "首个 URL 重复，无法单独替换");
    assert_eq!(config_values(&t3, "remote.multi.pushurl"), vec![push.to_owned(), push.to_owned()]);
}

#[test]
fn delete_first_url_matches_exactly() {
    let (t, f) = main_fixture();
    let url = "https://example.invalid/a+b.git";
    let backup = "https://example.invalid/a+b.git.backup";
    let push = "https://example.invalid/push+b.git";
    let push_backup = "https://example.invalid/push+b.git.backup";
    t.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t.git(&["config", "--local", "--add", "remote.multi.url", backup]);
    t.git(&["config", "--local", "--add", "remote.multi.pushurl", push]);
    t.git(&["config", "--local", "--add", "remote.multi.pushurl", push_backup]);
    let deleted = f.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f.actions, "multi"),
        url: UrlIntent::Clear {}, push_url: UrlIntent::Clear {},
    }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert_eq!(deleted.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::SetUrl, StepKind::SetPushUrl,
    ]);
    assert!(deleted.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert_eq!(config_values(&t, "remote.multi.url"), vec![backup.to_owned()]);
    assert_eq!(config_values(&t, "remote.multi.pushurl"), vec![push_backup.to_owned()]);

    let (t2, f2) = main_fixture();
    let third = "https://example.invalid/b.git";
    t2.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t2.git(&["config", "--local", "--add", "remote.multi.url", url]);
    t2.git(&["config", "--local", "--add", "remote.multi.url", third]);
    let duplicate = f2.actions.run(Action::EditRemote {
        name: "multi".into(), new_name: "multi".into(),
        expected_revision: remote_revision(&f2.actions, "multi"),
        url: UrlIntent::Clear {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::InvalidRequest);
    assert_eq!(duplicate.message, "首个 URL 重复，无法单独替换");
    assert_eq!(config_values(&t2, "remote.multi.url"), vec![url.to_owned(), url.to_owned(), third.to_owned()]);
}

#[test]
fn replace_duplicate_first_url_rejected() {
    let (t, f) = main_fixture();
    let a = "https://example.invalid/a.git";
    let b = "https://example.invalid/b.git";
    let c = "https://example.invalid/c.git";
    t.git(&["config", "--local", "--add", "remote.dup.url", a]);
    t.git(&["config", "--local", "--add", "remote.dup.url", b]);
    t.git(&["config", "--local", "--add", "remote.dup.url", a]);
    let error = f.actions.run(Action::EditRemote {
        name: "dup".into(), new_name: "dup".into(),
        expected_revision: remote_revision(&f.actions, "dup"),
        url: UrlIntent::Replace { value: c.into() }, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.message, "首个 URL 重复，无法单独替换");
    assert_eq!(config_values(&t, "remote.dup.url"), vec![a.to_owned(), b.to_owned(), a.to_owned()]);

    let unchanged = f.actions.run(Action::EditRemote {
        name: "dup".into(), new_name: "dup".into(),
        expected_revision: remote_revision(&f.actions, "dup"),
        url: UrlIntent::Replace { value: a.into() }, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(unchanged.status, ActionStatus::Succeeded);
    assert!(unchanged.steps.is_empty());
    assert!(!unchanged.refresh);
    assert_eq!(config_values(&t, "remote.dup.url"), vec![a.to_owned(), b.to_owned(), a.to_owned()]);

    let (t2, f2) = main_fixture();
    let p = "https://example.invalid/p.git";
    let q = "https://example.invalid/q.git";
    let r = "https://example.invalid/r.git";
    t2.git(&["config", "--local", "--add", "remote.dup.url", a]);
    t2.git(&["config", "--local", "--add", "remote.dup.pushurl", p]);
    t2.git(&["config", "--local", "--add", "remote.dup.pushurl", q]);
    t2.git(&["config", "--local", "--add", "remote.dup.pushurl", p]);
    let push_error = f2.actions.run(Action::EditRemote {
        name: "dup".into(), new_name: "dup".into(),
        expected_revision: remote_revision(&f2.actions, "dup"),
        url: UrlIntent::Replace { value: a.into() }, push_url: UrlIntent::Replace { value: r.into() },
    }).unwrap_err();
    assert_eq!(push_error.code, ErrorCode::InvalidRequest);
    assert_eq!(push_error.message, "首个 URL 重复，无法单独替换");
    assert_eq!(config_values(&t2, "remote.dup.url"), vec![a.to_owned()]);
    assert_eq!(config_values(&t2, "remote.dup.pushurl"), vec![p.to_owned(), q.to_owned(), p.to_owned()]);

    let (t3, f3) = main_fixture();
    t3.git(&["config", "--local", "--add", "remote.uniq.url", a]);
    t3.git(&["config", "--local", "--add", "remote.uniq.url", b]);
    t3.git(&["config", "--local", "--add", "remote.uniq.url", b]);
    let replaced = f3.actions.run(Action::EditRemote {
        name: "uniq".into(), new_name: "uniq".into(),
        expected_revision: remote_revision(&f3.actions, "uniq"),
        url: UrlIntent::Replace { value: c.into() }, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(replaced.status, ActionStatus::Succeeded);
    assert_eq!(replaced.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::SetUrl,
    ]);
    assert!(replaced.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert_eq!(config_values(&t3, "remote.uniq.url"), vec![c.to_owned(), b.to_owned(), b.to_owned()]);
}

#[test]
fn delete_last_push_url_falls_back() {
    let (t, f) = main_fixture();
    let url = "https://example.invalid/fetch.git";
    let push = "https://example.invalid/push.git";
    t.git(&["config", "--local", "--add", "remote.fallback.url", url]);
    t.git(&["config", "--local", "--add", "remote.fallback.pushurl", push]);
    let deleted = f.actions.run(Action::EditRemote {
        name: "fallback".into(), new_name: "fallback".into(),
        expected_revision: remote_revision(&f.actions, "fallback"),
        url: UrlIntent::Replace { value: url.into() }, push_url: UrlIntent::Clear {},
    }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert_eq!(deleted.steps.len(), 1);
    assert_eq!(deleted.steps[0].step, StepKind::SetPushUrl);
    assert_eq!(deleted.steps[0].status, StepStatus::Succeeded);
    assert!(config_values(&t, "remote.fallback.pushurl").is_empty());
    assert_eq!(t.git(&["remote", "get-url", "--push", "fallback"]), url);
    assert_eq!(t.git(&["remote", "get-url", "fallback"]), url);
}

#[test]
fn prune_remote_git_failure_keeps_failure_and_refresh() {
    let (t, f) = main_fixture();
    let missing = t.root.join("missing-remote.git");
    t.git(&["config", "remote.origin.url", missing.to_str().unwrap()]);
    let before = std::fs::read(config_path(&t)).unwrap();
    let result = f.actions.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f.actions, "origin"),
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PruneRemote);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().unwrap_or("").contains("剪枝远程失败"));
    assert_eq!(std::fs::read(config_path(&t)).unwrap(), before, "a failed prune must not touch config");
}

#[test]
fn prune_remote_accepts_custom_fetch_namespace_deletions() {
    let (t, f) = main_fixture();
    t.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/custom/*"]);
    t.git(&["fetch", "-q", "origin"]);
    let root = t.oid("HEAD");
    t.git(&["update-ref", "refs/custom/gone", &root]);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/custom/gone"]).0, 0);
    let pruned = f.actions.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f.actions, "origin"),
    }).unwrap();
    assert_eq!(pruned.status, ActionStatus::Succeeded, "{pruned:?}");
    assert!(pruned.refresh);
    assert_eq!(pruned.steps[0].step, StepKind::PruneRemote);
    assert_eq!(pruned.steps[0].status, StepStatus::Succeeded);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/custom/gone"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/custom/main"]).0, 0);
    assert_eq!(config_values(&t, "remote.origin.fetch"), vec!["+refs/heads/*:refs/custom/*".to_owned()]);
}

#[test]
fn delete_and_prune_remote() {
    let (t, f) = main_fixture();
    let root = t.oid("HEAD");
    t.git(&["update-ref", "refs/remotes/origin/stale", &root]);
    let pruned = f.actions.run(Action::PruneRemote {
        name: "origin".into(), expected_revision: remote_revision(&f.actions, "origin"),
    }).unwrap();
    assert_eq!(pruned.status, ActionStatus::Succeeded);
    assert!(pruned.refresh);
    assert_eq!(pruned.steps.len(), 1);
    assert_eq!(pruned.steps[0].step, StepKind::PruneRemote);
    assert_eq!(pruned.steps[0].status, StepStatus::Succeeded);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/stale"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"]).0, 0);

    let deleted = f.actions.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: remote_revision(&f.actions, "origin"),
    }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert!(deleted.refresh);
    assert_eq!(deleted.steps.len(), 1);
    assert_eq!(deleted.steps[0].step, StepKind::DeleteRemote);
    assert_eq!(deleted.steps[0].status, StepStatus::Succeeded);
    assert!(config_values(&t, "remote.origin.url").is_empty());
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"]).0, 0);
    assert!(t.git(&["remote"]).is_empty());

    let missing = f.actions.run(Action::DeleteRemote {
        name: "origin".into(), expected_revision: "rr_unknown".into(),
    }).unwrap_err();
    assert_eq!(missing.code, ErrorCode::StaleRequest);
    assert_eq!(missing.message, "仓库配置已变化，请重新读取");
}

#[test]
fn leading_option_remote_names_are_exact_targets() {
    let (t, f) = main_fixture();
    let root = t.oid("HEAD");
    let url = f.bare.root.to_str().unwrap().to_owned();
    // Existing remotes may be named like Git options when configured outside
    // the app; the action must still address exactly the requested remote.
    for name in ["--dry-run", "-x", "--progress"] {
        t.git(&["config", "--local", &format!("remote.{name}.url"), &url]);
        t.git(&["config", "--local", &format!("remote.{name}.fetch"), &format!("+refs/heads/*:refs/remotes/{name}/*")]);
        t.git(&["update-ref", &format!("refs/remotes/{name}/stale"), &root]);
    }
    let origin_url = config_values(&t, "remote.origin.url");

    let pruned = f.actions.run(Action::PruneRemote {
        name: "--dry-run".into(), expected_revision: remote_revision(&f.actions, "--dry-run"),
    }).unwrap();
    assert_eq!(pruned.status, ActionStatus::Succeeded);
    assert!(pruned.refresh);
    assert_eq!(pruned.steps.len(), 1);
    assert_eq!(pruned.steps[0].step, StepKind::PruneRemote);
    assert_eq!(pruned.steps[0].status, StepStatus::Succeeded);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/--dry-run/stale"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/-x/stale"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/--progress/stale"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"]).0, 0);
    assert_eq!(config_values(&t, "remote.--dry-run.url"), vec![url.clone()]);
    assert_eq!(config_values(&t, "remote.-x.url"), vec![url.clone()]);
    assert_eq!(config_values(&t, "remote.--progress.url"), vec![url.clone()]);

    let deleted = f.actions.run(Action::DeleteRemote {
        name: "-x".into(), expected_revision: remote_revision(&f.actions, "-x"),
    }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert!(deleted.refresh);
    assert_eq!(deleted.steps.len(), 1);
    assert_eq!(deleted.steps[0].step, StepKind::DeleteRemote);
    assert_eq!(deleted.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.try_git(&["config", "--get", "remote.-x.url"]).0, 1);
    assert_ne!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/-x/stale"]).0, 0);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/--progress/stale"]).0, 0);
    assert_eq!(config_values(&t, "remote.--dry-run.url"), vec![url.clone()]);
    assert_eq!(config_values(&t, "remote.--progress.url"), vec![url.clone()]);
    assert_eq!(config_values(&t, "remote.origin.url"), origin_url);

    let edited = f.actions.run(Action::EditRemote {
        name: "--progress".into(), new_name: "--progress".into(),
        expected_revision: remote_revision(&f.actions, "--progress"),
        url: UrlIntent::Replace { value: "https://example.invalid/replaced.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    assert!(edited.refresh);
    assert_eq!(edited.steps.len(), 1);
    assert_eq!(edited.steps[0].step, StepKind::SetUrl);
    assert_eq!(edited.steps[0].status, StepStatus::Succeeded);
    assert_eq!(config_values(&t, "remote.--progress.url"), vec!["https://example.invalid/replaced.git".to_owned()]);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/--progress/stale"]).0, 0);
    assert_eq!(config_values(&t, "remote.--dry-run.url"), vec![url]);
    assert_eq!(config_values(&t, "remote.origin.url"), origin_url);
    assert_eq!(t.try_git(&["rev-parse", "--verify", "--quiet", "refs/remotes/origin/main"]).0, 0);

    let renamed = f.actions.run(Action::EditRemote {
        name: "--progress".into(), new_name: "progress".into(),
        expected_revision: remote_revision(&f.actions, "--progress"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(renamed.status, ActionStatus::Succeeded);
    assert_eq!(renamed.steps.len(), 1);
    assert_eq!(renamed.steps[0].step, StepKind::RenameRemote);
    assert_eq!(renamed.steps[0].status, StepStatus::Succeeded);
    assert!(config_values(&t, "remote.--progress.url").is_empty());
    assert_eq!(config_values(&t, "remote.progress.url"), vec!["https://example.invalid/replaced.git".to_owned()]);
}

#[test]
fn remote_management_network_flags() {
    use treering_core::session::ResolvedAction;
    let add = |fetch| ResolvedAction::AddRemote {
        name: "added".into(), url: "https://example.invalid/r.git".into(), push_url: None, fetch,
    };
    assert!(!add(false).has_network());
    assert!(add(true).has_network());
    assert!(!ResolvedAction::EditRemote {
        name: "r".into(), new_name: "r".into(), expected_revision: "rr_abc".into(),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }.has_network());
    assert!(!ResolvedAction::DeleteRemote { name: "r".into(), expected_revision: "rr_abc".into() }.has_network());
    assert!(ResolvedAction::PruneRemote { name: "r".into(), expected_revision: "rr_abc".into() }.has_network());
}
