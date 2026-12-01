mod common;
use common::{ActionFixture, TestRepo, TestService};
use treering_core::{git::{DiscoveryEnv, Runner}, types::*};
use std::time::{Duration, Instant};

fn env() -> DiscoveryEnv { DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]} }

/// Waits for `path` to exist (hook start marker) without a fixed sleep, so the
/// assertion runs while the action really is still in flight.
fn wait_exists(path:&std::path::Path) {
    let deadline=Instant::now()+Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now()<deadline,"timed out waiting for {path:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn checkout_action(f:&ActionFixture,name:&str)->Action {
    Action::CheckoutBranch {ref_id:f.ref_id(name,RefType::Head),pull_afterwards:None}
}

#[test]
fn checkout_and_create_branch_succeed() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    t.git(&["branch","feature"]);t.git(&["commit","--allow-empty","-m","two"]);
    let mut f=ActionFixture::open(&t);
    let expected=t.oid("refs/heads/feature");
    let result=f.run(checkout_action(&f,"feature")).unwrap();
    assert_eq!(result.status,ActionStatus::Succeeded);assert!(result.refresh);
    assert_eq!(result.steps.len(),1);assert_eq!(result.steps[0].step,StepKind::Checkout);assert_eq!(result.steps[0].status,StepStatus::Succeeded);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/feature");assert_eq!(t.oid("HEAD"),expected);
    f.refresh();
    let base=t.oid("HEAD");
    let head_ref=f.history.commits[0].hash.clone();
    let created=f.run(Action::CreateBranch {name:"made".into(),target_oid:head_ref.clone(),checkout:true,force:false}).unwrap();
    assert_eq!(created.status,ActionStatus::Succeeded);assert!(created.refresh);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/made");assert_eq!(t.oid("HEAD"),head_ref);assert_ne!(head_ref,base);
    f.refresh();
    let created=f.run(Action::CreateBranch {name:"quiet".into(),target_oid:f.history.commits[0].hash.clone(),checkout:false,force:false}).unwrap();
    assert_eq!(created.status,ActionStatus::Succeeded);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/made");assert_eq!(t.oid("refs/heads/quiet"),t.oid("HEAD"));
}

#[test]
fn create_branch_previous_checkout_expression_cannot_replace_current_branch() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    // `@{-1}` resolves to master because master was the previous checkout.
    t.git(&["branch","other"]);t.git(&["switch","-q","other"]);t.git(&["switch","-q","master"]);t.git(&["switch","-q","master"]);
    t.git(&["commit","--allow-empty","-m","two"]);
    let f=ActionFixture::open(&t);
    let old_master=t.oid("refs/heads/master");
    let target=t.oid("refs/heads/other");
    assert_ne!(target,old_master,"the target must differ so a force reset would be visible");
    let e=f.run(Action::CreateBranch {name:"@{-1}".into(),target_oid:target.clone(),checkout:true,force:true}).unwrap_err();
    assert_eq!(e.code,ErrorCode::InvalidName);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    assert_eq!(t.oid("refs/heads/master"),old_master,"HEAD's branch must not be reset");
    assert_eq!(t.oid("refs/heads/other"),target);
    // The rejected precheck released the slot and ordinary names still work.
    let ok=f.run(Action::CreateBranch {name:"safe".into(),target_oid:target,checkout:false,force:false}).unwrap();
    assert_eq!(ok.status,ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/heads/safe"),t.oid("refs/heads/other"));
}

#[test]
fn missing_user_env_is_not_configured() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let s=TestService::new(Runner::new(),env());
    // Open the repository without installing a user environment.
    s.bootstrap().unwrap();
    let repo=s.add_and_open(&t.root).unwrap();
    let history=s.history(LoadHistoryRequest::Initial {request_id:"h".into(),repo_id:repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
    let req=RunActionRequest {request_id:"act".into(),repo_id:repo.repo_id,query_id:history.query_id,
        action:Action::CheckoutBranch {ref_id:history.refs.iter().find(|r|r.r#type==RefType::Head).unwrap().ref_id.clone(),pull_afterwards:None}};
    let e=s.run_action(req.clone()).unwrap_err();
    assert_eq!(e.code,ErrorCode::NotConfigured);assert_eq!(e.request_id,"act");
    // A second call must not report Busy: nothing was left in the slot.
    assert_eq!(s.run_action(req).unwrap_err().code,ErrorCode::NotConfigured);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
}

#[test]
fn busy_while_action_running() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let marker=t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout",format!("#!/bin/sh\n: > '{}'\n/bin/sleep 30\n",marker.display()).as_bytes());
    let f=ActionFixture::open(&t);
    let f=std::sync::Arc::new(f);
    let worker={let f=f.clone();std::thread::spawn(move||f.run(checkout_action(&f,"feature")))} ;
    wait_exists(&marker);
    let busy=f.run(checkout_action(&f,"feature")).unwrap_err();
    assert_eq!(busy.code,ErrorCode::Busy);
    let project=f.service.list_projects().unwrap().list.projects[0].project_id.clone();
    let snapshot=f.service.project_snapshot(Some(&project),&f.service.begin_project_operation().unwrap()).unwrap();
    let leaf=snapshot.tree.unwrap().repositories.into_iter().find(|repository|repository.is_project_root).unwrap().repository_id;
    let busy_open=match f.service.begin_open(&project,&leaf) {Err(e)=>e,Ok(_)=>panic!("open must be busy during an action")};
    assert_eq!(busy_open.code,ErrorCode::Busy);
    let cancel=f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"act".into()}).unwrap();
    assert!(cancel.cancelled);
    let result=worker.join().unwrap().unwrap();
    assert_eq!(result.status,ActionStatus::Cancelled);assert_eq!(result.steps[0].status,StepStatus::Cancelled);assert!(result.refresh);
    // The slot is released: a fresh query can start a new action without Busy.
    std::fs::remove_file(t.root.join(".git/hooks/post-checkout")).unwrap();
    let refreshed=f.service.history(LoadHistoryRequest::Refresh {request_id:"r".into(),repo_id:f.repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
    let feature=refreshed.refs.iter().find(|r|r.name=="feature"&&r.r#type==RefType::Head).unwrap().ref_id.clone();
    let next=f.service.run_action(RunActionRequest {request_id:"act".into(),repo_id:f.repo.repo_id.clone(),query_id:refreshed.query_id,
        action:Action::CheckoutBranch {ref_id:feature,pull_afterwards:None}}).unwrap();
    assert_eq!(next.status,ActionStatus::Succeeded);
}

#[test]
fn stale_query_rejected() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let mut f=ActionFixture::open(&t);
    let stale=f.history.query_id.clone();
    f.refresh();
    let request=RunActionRequest {request_id:"act".into(),repo_id:f.repo.repo_id.clone(),query_id:stale,
        action:Action::CheckoutBranch {ref_id:f.ref_id("feature",RefType::Head),pull_afterwards:None}};
    let e=f.service.run_action(request).unwrap_err();
    assert_eq!(e.code,ErrorCode::StaleSession);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
}

#[test]
fn ref_moved_after_snapshot_is_repository_changed() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let mut f=ActionFixture::open(&t);
    let request=Action::CheckoutBranch {ref_id:f.ref_id("feature",RefType::Head),pull_afterwards:None};
    t.git(&["commit","--allow-empty","-m","moved"]);t.git(&["branch","--force","feature","HEAD"]);
    let e=f.run(request).unwrap_err();
    assert_eq!(e.code,ErrorCode::RepositoryChanged);assert_eq!(e.request_id,"act");
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
    // The slot was released by the failed precheck.
    f.refresh();assert!(!f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"act".into()}).map(|r|r.cancelled).unwrap_or(true));
}

#[test]
fn ref_deleted_after_snapshot_is_repository_changed() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let f=ActionFixture::open(&t);
    let request=Action::CheckoutBranch {ref_id:f.ref_id("feature",RefType::Head),pull_afterwards:None};
    t.git(&["branch","-D","feature"]);
    let e=f.run(request).unwrap_err();
    assert_eq!(e.code,ErrorCode::RepositoryChanged);
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/master");
}

#[test]
fn cancel_running_action() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let marker=t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout",format!("#!/bin/sh\n: > '{}'\n/bin/sleep 30\n",marker.display()).as_bytes());
    let f=ActionFixture::open(&t);
    let f=std::sync::Arc::new(f);
    let worker={let f=f.clone();std::thread::spawn(move||f.run(checkout_action(&f,"feature")))} ;
    wait_exists(&marker);
    let reply=f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"act".into()}).unwrap();
    assert!(reply.cancelled);
    let result=worker.join().unwrap().unwrap();
    assert_eq!(result.status,ActionStatus::Cancelled);
    assert!(result.steps.iter().any(|s|s.status==StepStatus::Cancelled));
    assert!(result.refresh);
    // Git updates HEAD before running post-checkout, so the switch itself is
    // visible even though the hook was cancelled; `refresh` tells the UI to
    // re-read that state.
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/feature");
    assert!(marker.exists());
    // Slot released: another action is not Busy.
    assert!(!f.service.cancel_action(CancelActionRequest {request_id:"c2".into(),action_request_id:"act".into()}).unwrap().cancelled);
}

#[test]
fn shutdown_after_spawn_requests_refresh() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let marker=t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout",format!("#!/bin/sh\n: > '{}'\n/bin/sleep 30\n",marker.display()).as_bytes());
    let f=ActionFixture::open(&t);
    let f=std::sync::Arc::new(f);
    let worker={let f=f.clone();std::thread::spawn(move||f.run(checkout_action(&f,"feature")))} ;
    wait_exists(&marker);
    f.service.shutdown();
    let result=worker.join().unwrap().unwrap();
    assert_eq!(result.status,ActionStatus::Failed);
    assert_eq!(result.steps[0].step,StepKind::Checkout);
    assert_eq!(result.steps[0].status,StepStatus::Failed);
    assert_eq!(result.steps[0].message.as_deref(),Some("动作进程已关闭"));
    assert!(result.refresh,"a spawned checkout interrupted by shutdown already changed HEAD and must refresh");
    assert_eq!(t.git(&["symbolic-ref","HEAD"]),"refs/heads/feature");
}

#[test]
fn cancel_unknown_returns_false() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let f=ActionFixture::open(&t);
    let reply=f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"nope".into()}).unwrap();
    assert!(!reply.cancelled);
    assert_eq!(f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"bad/path".into()}).unwrap_err().code,ErrorCode::InvalidRequest);
}

#[test]
fn precheck_failure_releases_slot() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let f=ActionFixture::open(&t);
    let oid=f.history.commits[0].hash.clone();
    let e=f.run(Action::CreateBranch {name:"bad name".into(),target_oid:oid.clone(),checkout:false,force:false}).unwrap_err();
    assert_eq!(e.code,ErrorCode::InvalidName);
    // Immediately usable again, not Busy, and a real branch appears.
    let ok=f.run(Action::CreateBranch {name:"good".into(),target_oid:oid,checkout:false,force:false}).unwrap();
    assert_eq!(ok.status,ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/heads/good"),t.oid("HEAD"));
}

#[test]
fn hook_runs_but_reads_stay_strict() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let sentinel=t.configure_hostile_helpers();
    let marker=t.root.join("hook-ran");
    t.executable(b".git/hooks/post-checkout",format!("#!/bin/sh\n: > '{}'\nexit 0\n",marker.display()).as_bytes());
    let mut f=ActionFixture::open(&t);
    assert!(!sentinel.exists(),"history reads must not run hostile helpers");
    let history=f.service.history(LoadHistoryRequest::Initial {request_id:"h".into(),repo_id:f.repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
    let details=f.service.details(DetailsRequest {request_id:"d".into(),repo_id:f.repo.repo_id.clone(),query_id:history.query_id.clone(),commit_oid:history.commits[0].hash.clone()}).unwrap();
    assert!(!details.file_changes.is_empty());
    assert!(!sentinel.exists(),"details reads must not run hostile helpers");
    f.refresh();
    let result=f.run(checkout_action(&f,"feature")).unwrap();
    assert_eq!(result.status,ActionStatus::Succeeded);
    assert!(marker.exists(),"the post-checkout hook must actually run in the user environment");
}

#[test]
fn hook_output_is_truncated_lossy() {
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    t.executable(b".git/hooks/post-checkout",b"#!/bin/sh\n/usr/bin/head -c 10000 /dev/zero | /usr/bin/tr '\\000' '\\377' >&2\nexit 1\n");
    let f=ActionFixture::open(&t);
    let result=f.run(checkout_action(&f,"feature")).unwrap();
    assert_eq!(result.status,ActionStatus::Failed);
    assert!(result.refresh);
    let message=result.steps[0].message.as_ref().expect("failure has a message");
    assert!(message.len()<=4096,"message was {} bytes",message.len());
    assert!(message.is_char_boundary(message.len()));
    // 10000 invalid bytes become 10000 replacement characters, so reaching the
    // cap proves the output was actually truncated rather than merely fitting.
    assert!(message.len()>=4093,"message was not truncated: {} bytes",message.len());
    assert!(!message.contains('\u{0}'));
}

#[test]
fn history_reads_are_not_blocked_by_a_running_action() {
    // The action slot is separate from the two history read slots: a long write
    // operation must not make history refresh fail with Busy.
    let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");t.git(&["branch","feature"]);
    let marker=t.root.join("hook-started");
    t.executable(b".git/hooks/post-checkout",format!("#!/bin/sh\n: > '{}'\n/bin/sleep 30\n",marker.display()).as_bytes());
    let f=ActionFixture::open(&t);
    let f=std::sync::Arc::new(f);
    let worker={let f=f.clone();std::thread::spawn(move||f.run(checkout_action(&f,"feature")))} ;
    wait_exists(&marker);
    let refreshed=f.service.history(LoadHistoryRequest::Refresh {request_id:"r".into(),repo_id:f.repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true});
    assert!(refreshed.is_ok(),"history refresh during an action: {:?}",refreshed.err());
    let refreshed_query=refreshed.as_ref().unwrap().query_id.clone();
    let details=f.service.details(DetailsRequest {request_id:"d".into(),repo_id:f.repo.repo_id.clone(),query_id:refreshed_query,commit_oid:f.history.commits[0].hash.clone()});
    assert!(details.is_ok(),"details during an action: {:?}",details.err());
    f.service.cancel_action(CancelActionRequest {request_id:"c".into(),action_request_id:"act".into()}).unwrap();
    assert_eq!(worker.join().unwrap().unwrap().status,ActionStatus::Cancelled);
}
