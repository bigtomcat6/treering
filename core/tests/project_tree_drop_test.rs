mod common;

use common::{add_and_scan, root_leaf, TestRepo};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    service::{DropAdmission, Service},
    types::*,
};
use treering_core::service::project_tree_test_support as ts;
use std::{ffi::OsString, path::{Path, PathBuf}};

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }
fn path_env(parts: &[&Path]) -> OsString {
    let mut path = OsString::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 { path.push(":"); }
        path.push(part.as_os_str());
    }
    path
}
fn service(data: &TestRepo) -> Service {
    let service = Service::new(Runner::new(), env());
    service.bind_data_dir(data.root.clone()).unwrap();
    service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
    service.bootstrap().unwrap();
    service
}
fn dropped(s: &Service, paths: Vec<PathBuf>) -> TreeDropSummary {
    let total = paths.len();
    match s.arrive_drop(total).unwrap() {
        DropAdmission::Work(lease) => { s.process_drop(lease, paths).unwrap(); }
        DropAdmission::Publish(lease) => { s.publish_drop_rejections(lease).unwrap(); }
        DropAdmission::SummaryQueued => panic!("unexpected busy"),
    }
    s.list_projects(&s.begin_project_operation().unwrap(), None).unwrap().list.last_drop.unwrap()
}
fn snapshot(s: &Service) -> ProjectSnapshot {
    s.list_projects(&s.begin_project_operation().unwrap(), None).unwrap()
}

struct NestedSelection {
    service: Service,
    project: PathBuf,
    unsafe_sentinel: PathBuf,
    safe_marker: PathBuf,
    _fixtures: (TestRepo, TestRepo, TestRepo),
}

/// An outer repository owns `project/`, whose nearest marker hides the outer
/// ancestor marker from a plain selection environment. The PATH starts with an
/// executable inside the outer repository, followed by a safe Git.
fn nested_selection() -> NestedSelection {
    let outer = TestRepo::new(ObjectFormat::Sha1);
    outer.write(b"outer/keep", b"owned\n");
    outer.commit("outer");
    outer.git(&["init", "project"]);
    let project = outer.root.join("project");
    let unsafe_sentinel = outer.root.join("nested-executed");
    let unsafe_git = outer.executable(
        b"tools/git",
        format!("#!/bin/sh\n: > \"{}\"\nexec \"{}\" \"$@\"\n", unsafe_sentinel.display(), common::git_binary().display()).as_bytes(),
    );
    let safe = TestRepo::empty();
    let safe_marker = safe.root.join("safe-git-used");
    let safe_git = safe.executable(
        b"git",
        format!("#!/bin/sh\n: > \"{}\"\nexec \"{}\" \"$@\"\n", safe_marker.display(), common::git_binary().display()).as_bytes(),
    );
    let data = TestRepo::empty();
    let service = Service::new(
        Runner::new(),
        DiscoveryEnv {
            path: Some(path_env(&[unsafe_git.parent().unwrap(), safe_git.parent().unwrap()])),
            excluded: vec!["/opt/homebrew".into(), "/usr/local".into(), "/usr".into()],
        },
    );
    service.bind_data_dir(data.root.clone()).unwrap();
    service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
    service.bootstrap().unwrap();
    // Bootstrap has no selected path domain and legitimately probes the first
    // PATH Git. From here on, selection must skip the outer repository entirely.
    assert!(unsafe_sentinel.exists(), "fixture bootstrap did not probe the PATH Git");
    std::fs::remove_file(&unsafe_sentinel).unwrap();
    assert!(!safe_marker.exists());
    NestedSelection { service, project, unsafe_sentinel, safe_marker, _fixtures: (outer, safe, data) }
}

#[test]
fn drop_registers_expands_and_never_opens() {
    let data = TestRepo::empty();
    let s = service(&data);
    let folder = TestRepo::empty();
    let summary = dropped(&s, vec![folder.root.clone()]);
    assert_eq!((summary.added, summary.existing, summary.rejected), (1, 0, 0));
    assert_eq!(summary.expanded_project_ids.len(), 1);
    let list = snapshot(&s).list;
    assert_eq!(list.projects.len(), 1);
    assert!(list.projects[0].expanded);
    assert_eq!(list.active_repo_id, None);
    assert!(list.active_project_ids.is_empty());
    // The store persisted only the expanded preference; a rebuilt service must
    // show the project but no process-local drop summary or active repo.
    drop(s);
    let reopened = service(&data);
    let list = snapshot(&reopened).list;
    assert_eq!(list.projects.len(), 1);
    assert!(list.projects[0].expanded);
    assert!(list.last_drop.is_none());
    assert_eq!(list.active_repo_id, None);
}

#[test]
fn drop_counts_duplicate_ordinary_and_forbidden_roots() {
    let data = TestRepo::empty();
    let s = service(&data);
    let folder = TestRepo::empty();
    let ordinary = dropped(&s, vec![folder.root.clone()]);
    assert_eq!((ordinary.added, ordinary.existing, ordinary.rejected), (1, 0, 0));
    let duplicate = dropped(&s, vec![folder.root.clone(), folder.root.clone()]);
    assert_eq!((duplicate.added, duplicate.existing, duplicate.rejected), (0, 2, 0));
    let bare = TestRepo::empty();
    bare.git(&["init", "--bare"]);
    let forbidden = dropped(&s, vec![bare.root.clone(), bare.root.join(".git")]);
    assert_eq!((forbidden.added, forbidden.existing, forbidden.rejected), (0, 0, 2));
    assert!(forbidden.expanded_project_ids.is_empty());
    let repo = TestRepo::new(ObjectFormat::Sha1);
    repo.write(b"a", b"one\n");
    repo.commit("one");
    let linked = TestRepo::empty();
    repo.git_bytes(&["worktree".into(), "add".into(), "--detach".into(), linked.root.clone().into_os_string()]);
    let linked_summary = dropped(&s, vec![linked.root.clone()]);
    assert_eq!((linked_summary.added, linked_summary.existing, linked_summary.rejected), (0, 0, 1));
    let twenty = dropped(&s, vec![repo.root.clone(); 21]);
    assert_eq!((twenty.added, twenty.existing, twenty.rejected), (1, 19, 1));
    assert!(twenty.expanded_project_ids.len() <= 20);
}

#[test]
fn picker_cancel_preserves_current_graph_and_add_is_not_open() {
    let data = TestRepo::empty();
    let s = service(&data);
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a", b"one\n");
    a.commit("one");
    let repo = common::add_and_open(&s, &a.root).unwrap();
    let lease = s.begin_picker().unwrap();
    assert_eq!(s.cancel_picker(&lease).unwrap(), AddProjectResult::Cancelled {});
    assert_eq!(s.list_projects(&s.begin_project_operation().unwrap(), None).unwrap().list.active_repo_id, Some(repo.repo_id.clone()));
    assert!(s.history(LoadHistoryRequest::Initial { request_id:"h".into(),repo_id:repo.repo_id,filter_ref_id:None,show_remote_branches:true }).is_ok());
}

#[test]
fn open_requires_current_unhidden_leaf_and_lookup_then_remove_completes() {
    let data = TestRepo::empty();
    let s = service(&data);
    let repo = TestRepo::new(ObjectFormat::Sha1);
    repo.write(b"a", b"one\n");
    repo.commit("one");
    let (scanned, project_id) = add_and_scan(&s, &repo.root).unwrap();
    let leaf = root_leaf(&scanned);
    let earlier = s.begin_open(&project_id, &leaf).unwrap();
    assert_eq!(s.begin_open(&project_id, &project_id).err().expect("unknown leaf").code, ErrorCode::InvalidRequest);
    assert_eq!(s.begin_open("unknown", &leaf).err().expect("unknown project").code, ErrorCode::InvalidRequest);
    let hide = UpdateProjectTreeStateRequest {
        request_id: "hide".into(), project_id: project_id.clone(),
        change: TreeStateChange::Hidden { repository_id: leaf.clone(), hidden: true },
    };
    s.update_project_tree_state(&s.begin_project_operation().unwrap(), &hide).unwrap();
    assert_eq!(s.begin_open(&project_id, &leaf).err().expect("hidden leaf").code, ErrorCode::InvalidRequest);
    assert_eq!(s.open_project(&earlier).unwrap().repository_id, leaf, "rejected IDs must not revoke the accepted owner");
    let show = UpdateProjectTreeStateRequest {
        request_id: "show".into(), project_id: project_id.clone(),
        change: TreeStateChange::Hidden { repository_id: leaf.clone(), hidden: false },
    };
    s.update_project_tree_state(&s.begin_project_operation().unwrap(), &show).unwrap();
    let accepted = s.begin_open(&project_id, &leaf).unwrap();
    s.remove_project(&s.begin_project_operation().unwrap(), &project_id).unwrap();
    let opened = s.open_project(&accepted).unwrap();
    assert_eq!(opened.project_id, project_id);
    assert_eq!(opened.repository_id, leaf);
    assert!(snapshot(&s).list.projects.is_empty());
    assert_eq!(snapshot(&s).list.active_repo_id, Some(opened.repo.repo_id));
}

#[test]
fn missing_cached_root_accepts_latest_selection_and_keeps_current_graph() {
    let data = TestRepo::empty();
    let s = service(&data);
    let a = TestRepo::new(ObjectFormat::Sha1);
    let b = TestRepo::empty();
    b.git(&["init", "project"]);
    let b_root = b.root.join("project");
    let c = TestRepo::new(ObjectFormat::Sha1);
    c.write(b"c", b"current\n");
    c.commit("current");
    let (a_tree, a_project) = add_and_scan(&s, &a.root).unwrap();
    let a_leaf = root_leaf(&a_tree);
    let (b_tree, b_project) = add_and_scan(&s, &b_root).unwrap();
    let b_leaf = root_leaf(&b_tree);
    let current = common::add_and_open(&s, &c.root).unwrap();
    let earlier = s.begin_open(&a_project, &a_leaf).unwrap();
    std::fs::rename(&b_root, b.root.join("moved-b")).unwrap();
    let cached = s.list_projects(&s.begin_project_operation().unwrap(), Some(&b_project)).unwrap();
    assert!(cached.tree.unwrap().repositories.iter().any(|leaf| leaf.repository_id == b_leaf && !leaf.hidden));
    let latest = s.begin_open(&b_project, &b_leaf).expect("a registered unhidden cached leaf must accept the latest selection before filesystem revalidation");
    assert_eq!(s.open_project(&latest).unwrap_err().code, ErrorCode::RepoUnavailable);
    assert_eq!(s.open_project(&earlier).unwrap_err().code, ErrorCode::StaleRequest);
    assert_eq!(snapshot(&s).list.active_repo_id, Some(current.repo_id.clone()));
    assert!(s.history(LoadHistoryRequest::Initial {
        request_id: "current".into(), repo_id: current.repo_id, filter_ref_id: None, show_remote_branches: true,
    }).is_ok(), "the failed latest selection must leave C's graph usable");
}

#[test]
fn open_rejects_changed_root_or_linked_identity_and_preserves_old_graph() {
    let data = TestRepo::empty();
    let s = service(&data);
    let repo = TestRepo::new(ObjectFormat::Sha1);
    repo.write(b"a", b"one\n");
    repo.commit("one");
    let (scanned, project_id) = add_and_scan(&s, &repo.root).unwrap();
    let leaf = root_leaf(&scanned);
    let repo_info = s.open_project(&s.begin_open(&project_id, &leaf).unwrap()).unwrap().repo;
    let accepted = s.begin_open(&project_id, &leaf).unwrap();
    std::fs::rename(repo.root.join(".git"), repo.root.join("saved-git")).unwrap();
    let error = s.open_project(&accepted).unwrap_err();
    assert!(matches!(error.code, ErrorCode::RepositoryChanged | ErrorCode::RepoUnavailable | ErrorCode::NotRepository), "{error:?}");
    // The failed open did not publish a replacement graph; after restoring the
    // metadata the previous repository selection remains usable.
    assert_eq!(snapshot(&s).list.active_repo_id, Some(repo_info.repo_id.clone()));
    std::fs::rename(repo.root.join("saved-git"), repo.root.join(".git")).unwrap();
    assert!(s.history(LoadHistoryRequest::Initial { request_id:"h".into(),repo_id:repo_info.repo_id.clone(),filter_ref_id:None,show_remote_branches:true }).is_ok());
    assert_eq!(snapshot(&s).list.projects.len(), 1);
}

#[test]
fn hide_and_remove_do_not_close_the_current_graph() {
    let data = TestRepo::empty();
    let s = service(&data);
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a", b"one\n");
    a.commit("one");
    let b = TestRepo::new(ObjectFormat::Sha1);
    b.write(b"b", b"one\n");
    b.commit("one");
    let repo = common::add_and_open(&s, &a.root).unwrap();
    let (scanned, project_id) = add_and_scan(&s, &b.root).unwrap();
    let leaf = root_leaf(&scanned);
    let history = s.history(LoadHistoryRequest::Initial { request_id:"h".into(),repo_id:repo.repo_id.clone(),filter_ref_id:None,show_remote_branches:true }).unwrap();
    let hide = UpdateProjectTreeStateRequest { request_id:"hide".into(),project_id:project_id.clone(),change:TreeStateChange::Hidden { repository_id: leaf.clone(), hidden: true } };
    s.update_project_tree_state(&s.begin_project_operation().unwrap(), &hide).unwrap();
    s.remove_project(&s.begin_project_operation().unwrap(), &project_id).unwrap();
    assert!(s.details(DetailsRequest { request_id:"d".into(),repo_id:repo.repo_id.clone(),query_id:history.query_id.clone(),commit_oid:history.commits[0].hash.clone() }).is_ok());
    assert_eq!(s.list_projects(&s.begin_project_operation().unwrap(), None).unwrap().list.active_repo_id, Some(repo.repo_id));
}

#[test]
fn latest_drop_summary_wins_without_auto_open() {
    let data = TestRepo::empty();
    let s = service(&data);
    let a = TestRepo::new(ObjectFormat::Sha1);
    let first = dropped(&s, vec![a.root.clone()]);
    let b = TestRepo::empty();
    let second = dropped(&s, vec![b.root.clone()]);
    assert!(second.drop_id > first.drop_id);
    let list = snapshot(&s).list;
    let summary = list.last_drop.unwrap();
    assert_eq!(summary.drop_id, second.drop_id);
    assert_eq!(summary.expanded_project_ids, second.expanded_project_ids);
    assert_eq!(list.projects.len(), 2);
    assert_eq!(list.active_repo_id, None);
}

#[test]
fn reorder_two_layers_complete_hidden_and_manual_leaf_only() {
    let data = TestRepo::empty();
    let s = service(&data);
    let root = TestRepo::new(ObjectFormat::Sha1);
    root.write(b"a", b"one\n");
    root.commit("one");
    root.git(&["init", "nested"]);
    let (snapshot, project_id) = add_and_scan(&s, &root.root).unwrap();
    let tree = snapshot.tree.unwrap();
    let ids = tree.repositories.iter().map(|repository| repository.repository_id.clone()).collect::<Vec<_>>();
    assert_eq!(ids.len(), 2);
    // Parent reorder is the complete top-level set and is independent of leaf mode.
    assert_eq!(s.reorder_projects(&s.begin_project_operation().unwrap(), None, &[project_id.clone()]).unwrap().list.projects.len(), 1);
    let ordered = s.reorder_projects(&s.begin_project_operation().unwrap(), Some(&project_id), &ids).unwrap();
    assert_eq!(ordered.tree.unwrap().repositories.iter().map(|repository| repository.repository_id.clone()).collect::<Vec<_>>(), ids);
    // A filtered/subset leaf order is never a legal permutation.
    assert_eq!(s.reorder_projects(&s.begin_project_operation().unwrap(), Some(&project_id), &ids[..1]).unwrap_err().code, ErrorCode::InvalidRequest);
    // Non-Manual derived sorting may not write manual leaf order.
    let mut changes = serde_json::Map::new();
    changes.insert("repositoryDropdownOrder".into(), serde_json::json!("Name"));
    s.update_settings(UpdateSettingsRequest { request_id: "sort".into(), changes, ui_state: None }).unwrap();
    assert_eq!(s.reorder_projects(&s.begin_project_operation().unwrap(), Some(&project_id), &ids).unwrap_err().code, ErrorCode::InvalidRequest);
    // Parent order still works while leaf sorting is derived.
    s.reorder_projects(&s.begin_project_operation().unwrap(), None, &[project_id.clone()]).unwrap();
    // Hidden leaves remain part of the complete manual set.
    let mut changes = serde_json::Map::new();
    changes.insert("repositoryDropdownOrder".into(), serde_json::json!("Manual"));
    s.update_settings(UpdateSettingsRequest { request_id: "manual".into(), changes, ui_state: None }).unwrap();
    let hide = UpdateProjectTreeStateRequest { request_id:"hide".into(),project_id:project_id.clone(),change:TreeStateChange::Hidden { repository_id:ids[0].clone(), hidden:true } };
    let hidden = s.update_project_tree_state(&s.begin_project_operation().unwrap(), &hide).unwrap();
    assert!(hidden.tree.unwrap().repositories.iter().find(|repository| repository.repository_id == ids[0]).unwrap().hidden);
    let reversed = vec![ids[1].clone(), ids[0].clone()];
    assert_eq!(s.reorder_projects(&s.begin_project_operation().unwrap(), Some(&project_id), &reversed).unwrap().tree.unwrap().repositories.iter().map(|repository| repository.repository_id.clone()).collect::<Vec<_>>(), reversed);
}

#[test]
fn update_changes_are_single_intent_and_alias_expanded_keep_tree_revision() {
    let data = TestRepo::empty();
    let s = service(&data);
    let repo = TestRepo::new(ObjectFormat::Sha1);
    repo.write(b"a", b"one\n");
    repo.commit("one");
    let (snapshot, project_id) = add_and_scan(&s, &repo.root).unwrap();
    let leaf = root_leaf(&snapshot);
    let tree_revision = snapshot.tree.unwrap().revision;
    let alias = s.update_project_tree_state(&s.begin_project_operation().unwrap(), &UpdateProjectTreeStateRequest {
        request_id:"alias".into(),project_id:project_id.clone(),change:TreeStateChange::Alias { alias:Some("Parent".into()) },
    }).unwrap();
    assert_eq!(alias.list.projects[0].alias.as_deref(), Some("Parent"));
    assert!(alias.list.projects[0].expanded);
    assert_eq!(alias.tree.as_ref().unwrap().revision, tree_revision);
    let expanded = s.update_project_tree_state(&s.begin_project_operation().unwrap(), &UpdateProjectTreeStateRequest {
        request_id:"expanded".into(),project_id:project_id.clone(),change:TreeStateChange::Expanded { expanded:false },
    }).unwrap();
    assert_eq!(expanded.list.projects[0].alias.as_deref(), Some("Parent"));
    assert!(!expanded.list.projects[0].expanded);
    assert_eq!(expanded.tree.as_ref().unwrap().revision, tree_revision);
    let hidden = s.update_project_tree_state(&s.begin_project_operation().unwrap(), &UpdateProjectTreeStateRequest {
        request_id:"hidden".into(),project_id:project_id.clone(),change:TreeStateChange::Hidden { repository_id:leaf, hidden:true },
    }).unwrap();
    assert_eq!(hidden.list.projects[0].alias.as_deref(), Some("Parent"));
    assert!(!hidden.list.projects[0].expanded);
    assert!(hidden.tree.as_ref().unwrap().revision > tree_revision);
    assert!(hidden.tree.unwrap().repositories[0].hidden);
}

#[test]
fn picker_reports_added_then_existing_in_original_order() {
    let data = TestRepo::empty();
    let s = service(&data);
    let repo = TestRepo::new(ObjectFormat::Sha1);
    repo.write(b"a", b"one\n");
    repo.commit("one");
    let first = s.add_selected(&s.begin_picker().unwrap(), &repo.root).unwrap();
    let AddProjectResult::Added { project_id, existing, snapshot } = first else { panic!("first add must be Added") };
    assert!(!existing, "the first registration is not an existing project");
    assert_eq!(snapshot.list.projects.len(), 1);
    assert_eq!(snapshot.list.projects[0].project_id, project_id);
    let revision = snapshot.list.revision;
    let tree_revision = snapshot.tree.as_ref().unwrap().revision;
    let second = s.add_selected(&s.begin_picker().unwrap(), &repo.root).unwrap();
    let AddProjectResult::Added { project_id: repeat, existing, snapshot } = second else { panic!("repeat add must be Added") };
    assert!(existing, "a repeated registration is an existing project");
    assert_eq!(repeat, project_id);
    assert_eq!(snapshot.list.projects.iter().map(|project| project.project_id.clone()).collect::<Vec<_>>(), vec![project_id.clone()]);
    assert_eq!(snapshot.list.projects[0].scan.state, ScanState::Unscanned);
    assert_eq!(snapshot.list.revision, revision, "a repeated expanded project must not invent a list revision");
    assert_eq!(snapshot.tree.as_ref().unwrap().revision, tree_revision);
    assert_eq!(snapshot.list.active_repo_id, None);
}

#[test]
fn picker_and_open_discover_outside_the_parent_candidate_domains() {
    for subdir in [false, true] {
        let project = TestRepo::new(ObjectFormat::Sha1);
        project.write(b"a", b"one\n");
        project.commit("one");
        project.write(b"sub/keep", b"owned");
        let sentinel = project.root.join("unsafe-executed");
        let unsafe_git = project.executable(
            b"bin/git",
            format!("#!/bin/sh\n: > \"{}\"\nexec \"{}\" \"$@\"\n", sentinel.display(), common::git_binary().display()).as_bytes(),
        );
        let safe = TestRepo::empty();
        let safe_git = safe.executable(
            b"git",
            format!("#!/bin/sh\nexec \"{}\" \"$@\"\n", common::git_binary().display()).as_bytes(),
        );
        let data = TestRepo::empty();
        let service = Service::new(
            Runner::new(),
            DiscoveryEnv {
                path: Some(path_env(&[unsafe_git.parent().unwrap(), safe_git.parent().unwrap()])),
                excluded: vec!["/opt/homebrew".into(), "/usr/local".into(), "/usr".into()],
            },
        );
        service.bind_data_dir(data.root.clone()).unwrap();
        service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
        service.bootstrap().unwrap();
        // Bootstrap legitimately discovers the PATH executable; from here on a
        // parent/candidate-domain executable must never be spawned again.
        assert!(sentinel.exists(), "fixture bootstrap did not run the PATH Git");
        std::fs::remove_file(&sentinel).unwrap();
        let (scanned, project_id) = add_and_scan(&service, &project.root).unwrap();
        assert!(!sentinel.exists(), "scan executed a cached Git inside the parent domain");
        let leaf = root_leaf(&scanned);
        let opened = service.open_project(&service.begin_open(&project_id, &leaf).unwrap()).unwrap();
        assert!(!sentinel.exists(), "open executed a cached Git inside the parent/candidate domain");
        assert!(service.history(LoadHistoryRequest::Initial {
            request_id: "h".into(), repo_id: opened.repo.repo_id, filter_ref_id: None, show_remote_branches: true,
        }).is_ok());
        if subdir {
            let sub = project.root.join("sub");
            let added = service.add_selected(&service.begin_picker().unwrap(), &sub).unwrap();
            assert!(matches!(added, AddProjectResult::Added { .. }), "subdirectory selection must register");
            assert!(!sentinel.exists(), "subdirectory selection executed the cached parent-domain Git");
        }
    }
}

#[test]
fn picker_skips_ancestor_git_domain_of_nested_project() {
    let fixture = nested_selection();
    let added = fixture.service.add_selected(&fixture.service.begin_picker().unwrap(), &fixture.project);
    assert!(!fixture.unsafe_sentinel.exists(), "picker executed the outer repository's PATH Git");
    let AddProjectResult::Added { project_id, existing, snapshot } = added.unwrap() else { panic!("nested project must register") };
    assert!(!existing);
    assert!(fixture.safe_marker.exists(), "picker did not use the safe Git");
    assert_eq!(snapshot.list.projects.iter().map(|project| project.project_id.as_str()).collect::<Vec<_>>(), vec![project_id.as_str()]);
    assert_eq!(snapshot.list.active_repo_id, None);
}

#[test]
fn drop_skips_ancestor_git_domain_of_nested_project() {
    let fixture = nested_selection();
    let summary = dropped(&fixture.service, vec![fixture.project.clone()]);
    assert!(!fixture.unsafe_sentinel.exists(), "Drop executed the outer repository's PATH Git");
    assert_eq!((summary.added, summary.existing, summary.rejected), (1, 0, 0));
    assert!(fixture.safe_marker.exists(), "Drop did not use the safe Git");
    let list = snapshot(&fixture.service).list;
    assert_eq!(list.projects.len(), 1);
    assert_eq!(list.active_repo_id, None);
    assert_eq!(list.last_drop.unwrap().expanded_project_ids, vec![list.projects[0].project_id.clone()]);
}

#[test]
fn failed_picker_discovery_keeps_cached_git_and_never_probes_it() {
    let project = TestRepo::new(ObjectFormat::Sha1);
    project.write(b"a", b"one\n");
    project.commit("one");
    project.write(b"sub/keep", b"owned");
    let sentinel = project.root.join("unsafe-probe");
    let unsafe_git = project.executable(
        b"bin/git",
        format!("#!/bin/sh\n: > \"{}\"\nprintf 'git version 2.47.1\\n'\n", sentinel.display()).as_bytes(),
    );
    let data = TestRepo::empty();
    let service = Service::new(
        Runner::new(),
        DiscoveryEnv {
            path: Some(path_env(&[unsafe_git.parent().unwrap()])),
            excluded: vec!["/opt/homebrew".into(), "/usr/local".into(), "/usr".into()],
        },
    );
    service.bind_data_dir(data.root.clone()).unwrap();
    service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    assert!(sentinel.exists());
    std::fs::remove_file(&sentinel).unwrap();
    let cached = ts::cached_git(&service).unwrap();
    let error = service.add_selected(&service.begin_picker().unwrap(), &project.root.join("sub")).unwrap_err();
    assert_eq!(error.code, ErrorCode::GitMissing, "{error:?}");
    assert!(!sentinel.exists(), "failed discovery reused the cached parent-domain executable");
    let after = ts::cached_git(&service).unwrap();
    assert_eq!(after.path, cached.path, "failed selection must keep the cached Git");
}

#[test]
fn picker_registration_admission_competes_with_revoke() {
    use std::sync::{Arc, Barrier};
    use treering_core::project_tree::test_support as store_ts;
    for admitted in [false, true] {
        let data = TestRepo::empty();
        let s = Arc::new(service(&data));
        let current = TestRepo::new(ObjectFormat::Sha1);
        current.write(b"a", b"one\n");
        current.commit("one");
        let opened = common::add_and_open(&s, &current.root).unwrap();
        let other = TestRepo::new(ObjectFormat::Sha1);
        other.write(b"b", b"one\n");
        other.commit("one");
        let lease = s.begin_picker().unwrap();
        let ready = Arc::new(Barrier::new(2));
        let end = Arc::new(Barrier::new(2));
        let worker = {
            let s = s.clone();
            let r = ready.clone();
            let e = end.clone();
            std::thread::spawn(move || {
                let _hook = store_ts::install(move |stage, _| {
                    if stage == if admitted { store_ts::Stage::Admitted } else { store_ts::Stage::BeforeAdmit } {
                        r.wait();
                        e.wait();
                    }
                });
                s.add_selected(&lease, &other.root)
            })
        };
        ready.wait();
        // The product invalidation revokes the page/picker tickets atomically
        // before any coordination-lock cleanup; this models that first phase so
        // the admitted writer really races a revoked page ticket.
        ts::revoke_session_tickets(&s);
        end.wait();
        let error = worker.join().unwrap().unwrap_err();
        s.invalidate();
        assert_eq!(error.code, ErrorCode::StaleRequest, "admitted={admitted}");
        let list = snapshot(&s).list;
        // A transaction that already linearized in the Store survives the
        // revoke; one that had not been admitted must not register.
        assert_eq!(list.projects.len(), if admitted { 2 } else { 1 }, "admitted={admitted}");
        assert_eq!(list.active_repo_id, None);
        assert!(s.history(LoadHistoryRequest::Initial {
            request_id: "h".into(), repo_id: opened.repo_id, filter_ref_id: None, show_remote_branches: true,
        }).is_err(), "revoke must clear the current repository binding");
    }
}

/// Mirrors the native window-event contract: the handler admits with
/// `arrive_drop` in the same event turn, so this reproduces S3 part 1 without
/// collapsing it into two completed rounds. The first round is held after
/// classifying its path and before Store admission; the second arrival must be
/// queued whole-rejected and published only when the first owner drains it.
#[test]
fn second_drop_while_first_round_incomplete_publishes_only_the_latest_rejection() {
    use std::sync::{Arc, Barrier};
    let data = TestRepo::empty();
    let s = Arc::new(service(&data));
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a", b"one\n");
    a.commit("one");
    let b = TestRepo::new(ObjectFormat::Sha1);
    b.write(b"b", b"one\n");
    b.commit("one");
    let lease = match s.arrive_drop(1).expect("first Drop admitted") {
        DropAdmission::Work(lease) => lease,
        _ => panic!("the first Drop must own Work"),
    };
    let ready = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let worker = {
        let s = s.clone();
        let (ready, resume) = (ready.clone(), resume.clone());
        let root = a.root.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::DropSelected {
                    ready.wait();
                    resume.wait();
                }
            });
            s.process_drop(lease, vec![root])
        })
    };
    ready.wait();
    assert!(matches!(s.arrive_drop(1).unwrap(), DropAdmission::SummaryQueued));
    let during = snapshot(&s).list;
    let base_revision = during.revision;
    assert!(during.projects.is_empty(), "the first round has not reached Store admission");
    assert!(during.last_drop.is_none(), "a queued busy batch may not publish before the owner drains");
    assert_eq!(during.active_repo_id, None);
    resume.wait();
    assert!(worker.join().unwrap().expect("first worker completes").is_some());
    let after = snapshot(&s).list;
    let summary = after.last_drop.expect("latest busy summary");
    assert_eq!((summary.added, summary.existing, summary.rejected), (0, 0, 1));
    assert!(summary.expanded_project_ids.is_empty());
    assert_eq!(summary.revision, after.revision);
    assert_eq!(
        after.revision,
        base_revision + 2,
        "only the committed registration and the latest busy summary may advance the revision; a stale first-batch summary must not publish",
    );
    // The first round's already-committed registration survives; its own
    // summary cannot overwrite the newer rejected arrival.
    assert_eq!(after.projects.len(), 1);
    let display = |root: &Path| treering_core::git::display_bytes(root.as_os_str().as_encoded_bytes()).0;
    assert_eq!(after.projects[0].display_path, display(&a.root));
    assert!(after.projects[0].expanded);
    assert_eq!(after.projects[0].scan.state, ScanState::Unscanned);
    assert_ne!(after.projects[0].display_path, display(&b.root));
    assert_eq!(after.active_repo_id, None);
    assert!(after.active_project_ids.is_empty());
}

/// Service-side counterpart of the S3 late-selection case: B is explicitly
/// opened while A's Drop is still at the same checkpoint, and B remains the
/// active repository after A finishes registering itself.
#[test]
fn explicit_open_b_while_drop_a_incomplete_keeps_b_after_a_finishes() {
    use std::sync::{Arc, Barrier};
    let data = TestRepo::empty();
    let s = Arc::new(service(&data));
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a", b"one\n");
    a.commit("one");
    let b = TestRepo::new(ObjectFormat::Sha1);
    b.write(b"b", b"one\n");
    b.commit("one");
    let (b_tree, b_project) = add_and_scan(&s, &b.root).expect("B registered and scanned");
    let b_leaf = root_leaf(&b_tree);
    let lease = match s.arrive_drop(1).expect("A Drop admitted") {
        DropAdmission::Work(lease) => lease,
        _ => panic!("A must own Work"),
    };
    let ready = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    let worker = {
        let s = s.clone();
        let (ready, resume) = (ready.clone(), resume.clone());
        let root = a.root.clone();
        std::thread::spawn(move || {
            let _hook = ts::install(move |stage| {
                if stage == ts::Stage::DropSelected {
                    ready.wait();
                    resume.wait();
                }
            });
            s.process_drop(lease, vec![root])
        })
    };
    ready.wait();
    let opened = s.open_project(&s.begin_open(&b_project, &b_leaf).unwrap()).expect("explicit selection B accepted");
    assert_eq!(opened.project_id, b_project);
    assert_eq!(opened.repository_id, b_leaf);
    let during = snapshot(&s).list;
    assert_eq!(during.active_repo_id, Some(opened.repo.repo_id.clone()));
    assert_eq!(during.active_repo_key, Some(opened.repo_key.clone()));
    assert_eq!(during.active_project_ids, vec![b_project.clone()]);
    resume.wait();
    assert!(worker.join().unwrap().expect("A worker completes").is_some());
    let after = snapshot(&s).list;
    assert_eq!(after.active_repo_id, Some(opened.repo.repo_id.clone()));
    assert_eq!(after.active_repo_key, Some(opened.repo_key));
    assert_eq!(after.active_project_ids, vec![b_project]);
    let display = |root: &Path| treering_core::git::display_bytes(root.as_os_str().as_encoded_bytes()).0;
    let a_project = after
        .projects
        .iter()
        .find(|project| project.display_path == display(&a.root))
        .expect("the in-flight Drop still registers its own project");
    assert!(a_project.expanded);
    assert_eq!(a_project.scan.state, ScanState::Unscanned);
    let summary = after.last_drop.expect("A publishes a summary");
    assert_eq!((summary.added, summary.existing, summary.rejected), (1, 0, 0));
    assert_eq!(summary.expanded_project_ids, vec![a_project.project_id.clone()]);
    let history = s
        .history(LoadHistoryRequest::Initial {
            request_id: "b-after-a".into(),
            repo_id: opened.repo.repo_id.clone(),
            filter_ref_id: None,
            show_remote_branches: true,
        })
        .expect("B's graph stays usable after A finishes");
    assert_eq!(history.state, HistoryState::Ready);
    assert!(history.commits.iter().any(|commit| commit.hash == b.oid("HEAD")));
}
