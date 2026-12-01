mod common;
use common::{ActionFixture, TestRepo};
use treering_core::types::*;
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

fn bare_remote() -> TestRepo {
    let remote=TestRepo::empty();
    remote.git(&["init","--bare"]);
    remote
}

/// A worktree with local `master`/`feature` plus the same branches published to
/// a local bare origin, fetched back into remote-tracking refs.
fn with_remote() -> (TestRepo, TestRepo) {
    let remote=bare_remote();
    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");
    t.git(&["checkout","-b","feature"]);t.write(b"f",b"feature\n");t.commit("feature");
    t.git(&["switch","-q","master"]);
    t.git(&["remote","add","origin",remote.root.to_str().unwrap()]);
    t.git(&["push","-q","origin","master","feature"]);
    t.git(&["fetch","-q","origin"]);
    t.git(&["remote","set-head","origin","master"]);
    (t,remote)
}

#[test]
fn checkout_remote_branch_sets_tracking() {
    let (t,_remote)=with_remote();
    // Keep only the remote-tracking branch so the action must create the local one.
    t.git(&["branch","-D","feature"]);
    let expected=t.oid("refs/remotes/origin/feature");
    let f=ActionFixture::open(&t);
    let remote_head=f.history.refs.iter().find(|r|r.r#type==RefType::Remote&&r.symbolic_target.is_some())
        .expect("fetching a remote creates its symbolic HEAD");
    let rejected=f.run(Action::CheckoutRemoteBranch {ref_id:remote_head.ref_id.clone(),branch_name:"from-head".into()}).unwrap_err();
    assert_eq!(rejected.code,ErrorCode::InvalidRef);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    let expression=f.run(Action::CheckoutRemoteBranch {ref_id:f.ref_id("origin/feature",RefType::Remote),branch_name:"@{-1}".into()}).unwrap_err();
    assert_eq!(expression.code,ErrorCode::InvalidName);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    let result=f.run(Action::CheckoutRemoteBranch {ref_id:f.ref_id("origin/feature",RefType::Remote),branch_name:"feature".into()}).unwrap();
    assert_eq!(result.status,ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(),1);
    assert_eq!(result.steps[0].step,StepKind::Checkout);
    assert_eq!(result.steps[0].status,StepStatus::Succeeded);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/feature");
    assert_eq!(t.oid("HEAD"),expected);
    assert_eq!(t.git(&["config","--get","branch.feature.remote"]),"origin");
    assert_eq!(t.git(&["config","--get","branch.feature.merge"]),"refs/heads/feature");
}

#[test]
fn checkout_remote_branch_existing_local_rejected() {
    let (t,_remote)=with_remote();
    let local=t.oid("refs/heads/feature");
    let f=ActionFixture::open(&t);
    let e=f.run(Action::CheckoutRemoteBranch {ref_id:f.ref_id("origin/feature",RefType::Remote),branch_name:"feature".into()}).unwrap_err();
    assert_eq!(e.code,ErrorCode::InvalidName);
    assert_eq!(e.message,"本地分支已存在");
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    assert_eq!(t.oid("refs/heads/feature"),local);
}

#[test]
fn create_branch_force_and_checkout() {
    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");let one=t.oid("HEAD");
    t.git(&["branch","feature"]);
    t.write(b"b",b"two\n");t.commit("two");let two=t.oid("HEAD");
    let f=ActionFixture::open(&t);
    let forced=f.run(Action::CreateBranch {name:"feature".into(),target_oid:one.clone(),checkout:false,force:true}).unwrap();
    assert_eq!(forced.status,ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/heads/feature"),one);
    let before=t.oid("refs/heads/master");
    let rejected=f.run(Action::CreateBranch {name:"master".into(),target_oid:two.clone(),checkout:true,force:true}).unwrap_err();
    assert_eq!(rejected.code,ErrorCode::InvalidRequest);
    assert_eq!(rejected.message,"不能替换当前检出的分支");
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    assert_eq!(t.oid("refs/heads/master"),before);
    let created=f.run(Action::CreateBranch {name:"checked".into(),target_oid:two.clone(),checkout:true,force:false}).unwrap();
    assert_eq!(created.status,ActionStatus::Succeeded);
    assert!(created.refresh);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/checked");
    assert_eq!(t.oid("HEAD"),two);
}

#[test]
fn create_branch_force_rejects_destination_changed_since_snapshot() {
    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");let one=t.oid("HEAD");
    t.git(&["branch","feature"]);
    t.write(b"b",b"two\n");let two=t.commit("two");
    let f=ActionFixture::open(&t);
    t.git(&["update-ref","refs/heads/feature",&two]);
    let moved=f.run(Action::CreateBranch {name:"feature".into(),target_oid:one.clone(),checkout:false,force:true}).unwrap_err();
    assert_eq!(moved.code,ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/heads/feature"),two,"a moved destination must not be overwritten");

    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");let one=t.oid("HEAD");
    t.git(&["branch","feature"]);
    let f=ActionFixture::open(&t);
    t.git(&["branch","-D","feature"]);
    let deleted=f.run(Action::CreateBranch {name:"feature".into(),target_oid:one.clone(),checkout:false,force:true}).unwrap_err();
    assert_eq!(deleted.code,ErrorCode::RepositoryChanged);
    assert_eq!(t.try_git(&["show-ref","--verify","--quiet","refs/heads/feature"]).0,1);

    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");let one=t.commit("one");
    let f=ActionFixture::open(&t);
    t.write(b"b",b"two\n");let two=t.commit("two");
    t.git(&["branch","appeared",&two]);
    let appeared=f.run(Action::CreateBranch {name:"appeared".into(),target_oid:one,checkout:false,force:true}).unwrap_err();
    assert_eq!(appeared.code,ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/heads/appeared"),two,"a destination that appeared after the snapshot must not be overwritten");
}

#[test]
fn rename_branch() {
    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let feature=t.oid("refs/heads/feature");
    let f=ActionFixture::open(&t);
    let bad=f.run(Action::RenameBranch {ref_id:f.ref_id("feature",RefType::Head),new_name:"bad name".into()}).unwrap_err();
    assert_eq!(bad.code,ErrorCode::InvalidName);
    assert_eq!(t.oid("refs/heads/feature"),feature);
    let renamed=f.run(Action::RenameBranch {ref_id:f.ref_id("feature",RefType::Head),new_name:"renamed".into()}).unwrap();
    assert_eq!(renamed.status,ActionStatus::Succeeded);
    assert!(renamed.refresh);
    assert_eq!(renamed.steps.len(),1);
    assert_eq!(renamed.steps[0].step,StepKind::RenameBranch);
    assert_eq!(t.oid("refs/heads/renamed"),feature);
    assert_eq!(t.try_git(&["show-ref","--verify","--quiet","refs/heads/feature"]).0,1);
}

#[test]
fn delete_unmerged_requires_confirmation() {
    let t=TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a",b"one\n");t.commit("one");
    t.git(&["checkout","-b","feature"]);t.write(b"f",b"feature\n");t.commit("feature");
    t.git(&["switch","-q","master"]);
    let f=ActionFixture::open(&t);
    let result=f.run(Action::DeleteBranch {ref_id:f.ref_id("feature",RefType::Head),force:false,delete_on_remotes:vec![]}).unwrap();
    assert_eq!(result.status,ActionStatus::ConfirmationRequired);
    assert!(!result.refresh);
    assert_eq!(result.steps.len(),1);
    assert_eq!(result.steps[0].step,StepKind::DeleteBranch);
    assert_eq!(result.steps[0].status,StepStatus::Failed);
    assert!(result.steps[0].message.as_deref().is_some_and(|m|m.contains("not fully merged")));
    assert_eq!(result.confirmation,Some(Confirmation::ForceDeleteBranch {branch:"feature".into()}));
    assert_eq!(t.try_git(&["show-ref","--verify","--quiet","refs/heads/feature"]).0,0);
    let forced=f.run(Action::DeleteBranch {ref_id:f.ref_id("feature",RefType::Head),force:true,delete_on_remotes:vec![]}).unwrap();
    assert_eq!(forced.status,ActionStatus::Succeeded);
    assert!(forced.refresh);
    assert_eq!(forced.steps.len(),1);
    assert_eq!(forced.steps[0].step,StepKind::DeleteBranch);
    assert_eq!(forced.steps[0].status,StepStatus::Succeeded);
    assert_eq!(t.try_git(&["show-ref","--verify","--quiet","refs/heads/feature"]).0,1);
}

#[test]
fn checkout_non_utf8_branch_name() {
    // The default files backend stores loose refs as file names, and macOS
    // rejects non-UTF-8 file names. Reftable keeps raw bytes in its database.
    let t=TestRepo::empty();
    t.git(&["init","--object-format=sha1","--ref-format=reftable"]);
    t.write(b"a",b"one\n");t.commit("one");
    let raw_name=b"caf\xe9";
    t.git_bytes(&[OsString::from("branch"),OsString::from_vec(raw_name.to_vec())]);
    let f=ActionFixture::open(&t);
    let r=f.history.refs.iter().find(|r|r.r#type==RefType::Head&&r.name==r"caf\xE9")
        .expect("history must render the raw branch name");
    let result=f.run(Action::CheckoutBranch {ref_id:r.ref_id.clone(),pull_afterwards:None}).unwrap();
    assert_eq!(result.status,ActionStatus::Succeeded);
    assert!(result.refresh);
    let head=t.git_bytes(&[OsString::from("symbolic-ref"),OsString::from("HEAD")]);
    assert_eq!(head.strip_suffix(b"\n").unwrap(),b"refs/heads/caf\xe9");
}
