mod common;
use treering_core::{git::{Runner,Budget,DiscoveryEnv,discover_git,read_refs,read_history},session::{Session,HistoryCandidate},types::*};
use common::TestService as Service;
fn env()->DiscoveryEnv {DiscoveryEnv{path:std::env::var_os("PATH"),excluded:vec![]}}
fn initial(repo:&str)->LoadHistoryRequest {LoadHistoryRequest::Initial{request_id:"initial".into(),repo_id:repo.into(),filter_ref_id:None,show_remote_branches:true}}
#[test]
fn stale_completion_cannot_publish() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let r=Runner::new();let g=discover_git(&r,&env(),&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);
    let mut s=Session::new();let info=s.set_repo(repo.clone()).unwrap();let req=initial(&info.repo_id);
    let old=s.begin_history(&req).unwrap();let newer=s.begin_history(&req).unwrap();
    let candidate=HistoryCandidate{snapshot:read_refs(&r,&g,&repo,&Budget::rpc()).unwrap(),page:read_history(&r,&g,&repo,&[t.oid("HEAD")],300,&Budget::rpc()).unwrap(),filter_raw:None,show_remote:true};
    let published=s.finish_history(newer,Ok(candidate)).unwrap();
    assert_eq!(s.finish_history(old,Err(AppError::new("initial",ErrorCode::GitFailed,"old failure",true))).unwrap_err().code,ErrorCode::StaleRequest);
    assert_eq!(published.requested_count,300);
}
fn open(s:&Service,t:&common::TestRepo)->RepoInfo {
    assert_eq!(s.bootstrap().unwrap().git,GitState::Ready);
    common::add_and_open(s,&t.root).unwrap()
}
#[test]
fn real351_frozen_snapshot_refresh_and_owned_diff() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let root=t.commit("root");
    for i in 0..350 {t.git(&["commit","--allow-empty","-m",&format!("c{i}")]);}
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let before=t.inventory();
    let first=s.history(initial(&repo.repo_id)).unwrap();assert_eq!(first.commits.len(),300);assert!(first.more_commits_available);
    assert_eq!(t.inventory(),before);
    t.write(b"a",b"two\n");let newtip=t.commit("external");
    let more=s.history(LoadHistoryRequest::More{request_id:"more".into(),repo_id:repo.repo_id.clone(),query_id:first.query_id.clone()}).unwrap();
    assert_eq!(more.commits.len(),351);assert_eq!(more.requested_count,400);assert!(!more.more_commits_available);
    assert_eq!(more.query_id,first.query_id);assert_eq!(more.refs,first.refs);assert!(!more.commits.iter().any(|c|c.hash==newtip));assert!(more.commits.iter().any(|c|c.hash==root));
    let fresh=s.history(LoadHistoryRequest::Refresh{request_id:"refresh".into(),repo_id:repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
    assert_eq!(fresh.commits[0].hash,newtip);assert_ne!(fresh.query_id,first.query_id);
    let details=s.details(DetailsRequest{request_id:"details".into(),repo_id:repo.repo_id.clone(),query_id:fresh.query_id.clone(),commit_oid:newtip}).unwrap();
    assert_eq!(details.file_changes.len(),1);
    let diff=s.diff(DiffRequest{request_id:"diff".into(),repo_id:repo.repo_id.clone(),query_id:fresh.query_id,details_id:details.details_id,file_id:details.file_changes[0].file_id.clone()}).unwrap();
    assert_eq!(diff.status,DiffStatus::Text);assert!(diff.patch.unwrap().contains("+two"));
}
#[test]
fn picker_cancel_preserves_ids_and_cross_epoch_occupancy() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let page=s.history(initial(&repo.repo_id)).unwrap();
    let lease=s.begin_picker().unwrap();assert_eq!(s.cancel_picker(&lease).unwrap(),AddProjectResult::Cancelled {});
    assert!(s.cancel_picker(&lease).is_err());
    assert!(s.details(DetailsRequest{request_id:"d".into(),repo_id:repo.repo_id,query_id:page.query_id,commit_oid:page.commits[0].hash.clone()}).is_ok());
    let old=s.begin_picker().unwrap();s.invalidate();assert!(matches!(s.begin_picker(),Err(e) if e.code==ErrorCode::Busy));
    assert!(s.add_selected(&old,&t.root).is_err());drop(old);
    s.bootstrap().unwrap();let new=s.begin_picker().unwrap();drop(lease);assert!(matches!(s.begin_picker(),Err(e) if e.code==ErrorCode::Busy));s.cancel_picker(&new).unwrap();
}
#[test]
fn filter_deleted_hidden_remote_reset_and_symbolic_ids() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let oid=t.commit("one");t.git(&["branch","other"]);
    t.git(&["update-ref","refs/remotes/origin/main",&oid]);t.git(&["symbolic-ref","refs/remotes/origin/HEAD","refs/remotes/origin/main"]);
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let first=s.history(initial(&repo.repo_id)).unwrap();
    let remote=first.refs.iter().find(|r|r.name=="origin/main").unwrap().ref_id.clone();let alias=first.refs.iter().find(|r|r.name=="origin/HEAD").unwrap();
    assert_eq!(alias.symbolic_target,Some(remote.clone()));assert!(!first.branch_options.iter().any(|b|b.ref_id==alias.ref_id));
    let hidden=s.history(LoadHistoryRequest::Refresh{request_id:"hidden".into(),repo_id:repo.repo_id.clone(),filter_ref_id:Some(remote),show_remote_branches:false}).unwrap();
    assert_eq!(hidden.effective_filter,None);assert!(hidden.warnings.iter().any(|w|w.code=="filterReset"));assert_eq!(hidden.refs.iter().filter(|r|r.r#type==RefType::Remote).count(),2);
    assert!(hidden.branch_options.iter().all(|r|r.r#type!=BranchType::Remote));assert!(hidden.commits.iter().flat_map(|c|&c.refs).all(|r|r.r#type!=RefType::Remote));
    let other=hidden.refs.iter().find(|r|r.name=="other").unwrap().ref_id.clone();t.git(&["branch","-D","other"]);
    let deleted=s.history(LoadHistoryRequest::Refresh{request_id:"deleted".into(),repo_id:repo.repo_id,filter_ref_id:Some(other),show_remote_branches:true}).unwrap();
    assert_eq!(deleted.effective_filter,None);assert!(deleted.warnings.iter().any(|w|w.code=="filterReset"));assert_eq!(deleted.commits[0].hash,oid);assert!(deleted.warnings.len()<=32);
}
#[test]
fn metadata_change_invalidates_ids_and_runner_remains_usable() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let first=s.history(initial(&repo.repo_id)).unwrap();
    t.replace_metadata_directory();let e=s.history(initial(&repo.repo_id)).unwrap_err();assert_eq!(e.code,ErrorCode::RepositoryChanged);assert_eq!(e.request_id,"initial");
    assert!(s.details(DetailsRequest{request_id:"d".into(),repo_id:repo.repo_id.clone(),query_id:first.query_id,commit_oid:first.commits[0].hash.clone()}).is_err());
    let new=common::add_and_open(&s,&t.root).unwrap();assert_ne!(repo.repo_id,new.repo_id);assert!(s.history(initial(&new.repo_id)).is_ok());
}
#[test]
fn real_max2000_sentinel_keeps_more_true() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let tree=t.tree(&[]);let mut oid=t.commit_object(&tree,&[]);
    for _ in 0..2000 {oid=t.commit_object(&tree,&[&oid]);}
    t.git(&["update-ref","HEAD",&oid]);let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let mut h=s.history(initial(&repo.repo_id)).unwrap();
    while h.requested_count<2000 {let old_query=h.query_id.clone();let old_refs=h.refs.clone();h=s.history(LoadHistoryRequest::More{request_id:"more".into(),repo_id:repo.repo_id.clone(),query_id:h.query_id}).unwrap();assert_eq!(h.query_id,old_query);assert_eq!(h.refs,old_refs);}
    assert_eq!(h.commits.len(),2000);assert!(h.more_commits_available);assert!(h.limit_reached);assert_eq!(h.requested_count,2000);
    assert_eq!(s.history(LoadHistoryRequest::More{request_id:"limit".into(),repo_id:repo.repo_id,query_id:h.query_id}).unwrap_err().code,ErrorCode::InvalidRequest);
}
#[test]
fn advisory_noncommit_refs_and_warnings_are_bounded() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let oid=t.commit("one");let tree=t.oid("HEAD^{tree}");
    for i in 0..40 {t.git(&["update-ref",&format!("refs/tags/tree-{i}"),&tree]);}
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let h=s.history(initial(&repo.repo_id)).unwrap();
    assert_eq!(h.commits.len(),1);assert_eq!(h.commits[0].hash,oid);assert_eq!(h.refs.iter().filter(|r|r.r#type==RefType::Tag&&r.commit_oid.is_none()).count(),40);
    assert_eq!(h.warnings.iter().filter(|w|w.code=="nonCommitTags").count(),1);assert!(h.warnings.len()<=32);assert!(h.branch_options.iter().all(|r|r.r#type==BranchType::Head));
}
#[test]
fn local_symbolic_head_remains_a_branch_not_remote_alias() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let oid=t.commit("one");let branch=t.git(&["symbolic-ref","HEAD"]);
    t.git(&["symbolic-ref","refs/heads/local-alias",&branch]);let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let h=s.history(initial(&repo.repo_id)).unwrap();
    let alias=h.refs.iter().find(|r|r.name=="local-alias").unwrap();assert!(h.branch_options.iter().any(|b|b.ref_id==alias.ref_id));
    let filtered=s.history(LoadHistoryRequest::Initial{request_id:"localAlias".into(),repo_id:repo.repo_id,filter_ref_id:Some(alias.ref_id.clone()),show_remote_branches:false}).unwrap();
    assert_eq!(filtered.commits[0].hash,oid);assert!(filtered.effective_filter.is_some());
}
#[test]
fn real_more_failure_preserves_query_and_n_but_not_old_details() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);let tree=t.tree(&[]);let mut oid=t.commit_object(&tree,&[]);
    for _ in 0..350 {oid=t.commit_object(&tree,&[&oid]);}
    t.git(&["update-ref","HEAD",&oid]);let s=Service::new(Runner::new(),env());let repo=open(&s,&t);let h=s.history(initial(&repo.repo_id)).unwrap();
    let d=s.details(DetailsRequest{request_id:"d".into(),repo_id:repo.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();assert!(d.file_changes.is_empty());
    t.remove_loose_object(&oid);let e=s.history(LoadHistoryRequest::More{request_id:"failedMore".into(),repo_id:repo.repo_id.clone(),query_id:h.query_id.clone()}).unwrap_err();assert_eq!(e.code,ErrorCode::MissingObject);assert_eq!(e.request_id,"failedMore");
    // The second displayed commit is still an available commit under the old
    // query ID; failure did not clear that complete publication.
    assert!(s.details(DetailsRequest{request_id:"stillCurrent".into(),repo_id:repo.repo_id,query_id:h.query_id,commit_oid:h.commits[1].hash.clone()}).is_ok());
}
#[test]
fn hidden_remote_target_stays_in_full_catalog_but_not_visible_projection() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"local\n");let local=t.commit("local");
    let tree=t.tree(&[]);let remote=t.commit_object(&tree,&[]);assert_ne!(local,remote);
    t.git(&["update-ref","refs/remotes/origin/hidden",&remote]);
    t.git(&["symbolic-ref","refs/heads/local-alias","refs/remotes/origin/hidden"]);
    let s=Service::new(Runner::new(),env());let repo=open(&s,&t);
    let h=s.history(LoadHistoryRequest::Initial{request_id:"hiddenTarget".into(),repo_id:repo.repo_id,filter_ref_id:None,show_remote_branches:false}).unwrap();
    let alias=h.refs.iter().find(|r|r.name=="local-alias").unwrap();
    let target=h.refs.iter().find(|r|r.name=="origin/hidden").expect("full catalog retains hidden target");
    assert_eq!(alias.symbolic_target,Some(target.ref_id.clone()));
    assert!(h.refs.iter().filter_map(|r|r.symbolic_target.as_ref()).all(|id|h.refs.iter().any(|r|&r.ref_id==id)));
    assert!(h.branch_options.iter().any(|r|r.ref_id==alias.ref_id));
    assert!(h.branch_options.iter().all(|r|r.r#type==BranchType::Head));
    assert!(h.commits.iter().flat_map(|c|&c.refs).all(|r|r.r#type!=RefType::Remote));
    // A local symbolic branch remains a local root even when its target is remote.
    assert!(h.commits.iter().any(|c|c.hash==remote));
}
#[test]
fn linked_worktree_root_and_invalid_marker_are_rejected() {
    let t=common::TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"linked\n");t.commit("linked");let linked=common::TestRepo::empty();
    t.git_bytes(&["worktree".into(),"add".into(),"--detach".into(),linked.root.clone().into_os_string()]);
    let s=Service::new(Runner::new(),env());s.bootstrap().unwrap();
    let lease=s.begin_picker().unwrap();
    assert_eq!(s.add_selected(&lease,&linked.root).unwrap_err().code,ErrorCode::InvalidRequest);
    let invalid=common::TestRepo::empty();invalid.write(b".git",b"not a gitdir link\n");let lease=s.begin_picker().unwrap();
    assert!(s.add_selected(&lease,&invalid.root).is_err());
}
