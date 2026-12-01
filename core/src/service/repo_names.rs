//! Repository-name reads. They consume the current cached project-tree leaves,
//! project only the names store in a single load, and never run Git or touch
//! repository metadata. The tree, Session and `repo_states` locks are never held
//! together, and the tree revision plus page lease are rechecked after the read.
use crate::{session::error, types::*};

use super::{attach, service_checkpoint, MutationLease, Service, ServiceStage};

impl Service {
    pub fn get_repo_names(&self, req: GetRepoNamesRequest, lease: &MutationLease) -> Result<RepoNamesResult, AppError> {
        let request_id = req.request_id.clone();
        let result = (|| {
            validate_id(&req.request_id, 64).map_err(|code| error(code, "请求标识不合法"))?;
            // Null is retained in the DTO so old clients fail as a business
            // rejection, never as a structural/serde alias for "all names".
            let Some(requested_ref) = req.repo_keys.as_ref() else {
                return Err(error(ErrorCode::InvalidRequest, "repoKeys 不能为 null"));
            };
            // Direct Service construction bypasses the raw-entry guards;
            // enforce the same count/uniqueness and complete canonical request
            // bound here, before any directory lookup or store read.
            if !valid_repo_keys(requested_ref) {
                return Err(error(ErrorCode::InvalidRequest, "仓库键列表不合法"));
            }
            if request_json_bytes(&req).is_none_or(|bytes| bytes > REPO_NAMES_REQUEST_BYTES) {
                return Err(error(ErrorCode::OutputLimit, "仓库名字请求超过字节上限"));
            }
            let requested = req.repo_keys.expect("null and shape were rejected above");
            // Even an empty batch needs the data-directory binding, a live page
            // lease and a readable tree store; only names are skipped.
            self.data_dir()?;
            { let s = self.lock()?; self.check_project_operation(&s, lease)?; }
            let (revision, whitelist) = self.names_view(&lease.ticket)?;
            // Valid hex is not read authorization: every requested key must be
            // a current cached leaf (hidden included) before the names store is
            // touched. Removed/blocked/current-session-only keys never broaden it.
            if requested.iter().any(|key| whitelist.binary_search(key).is_err()) {
                return Err(error(ErrorCode::InvalidRequest, "请求包含未发现的仓库键"));
            }
            service_checkpoint(ServiceStage::RepoNamesBeforeStore);
            // One names-store load under the repo_states mutex only; a zero-key
            // batch never touches the file.
            let (names, warnings) = if requested.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                let guard = self.repo_states.lock().unwrap_or_else(|p| p.into_inner());
                let store = guard.as_ref().ok_or_else(|| error(ErrorCode::NotConfigured, "数据目录未初始化"))?;
                store.get_names(&requested)?
            };
            service_checkpoint(ServiceStage::RepoNamesAfterStore);
            // Recheck the same association and page lease after the read; a
            // changed tree revision never returns mixed names.
            let (recheck_revision, recheck_whitelist) = self.names_view(&lease.ticket)?;
            if recheck_revision != revision || recheck_whitelist != whitelist {
                return Err(error(ErrorCode::StaleRequest, "仓库名字读取期间目录已变化"));
            }
            { let s = self.lock()?; self.check_project_operation(&s, lease)?; }
            let result = RepoNamesResult { project_revision: revision, bindings: Vec::new(), names, warnings };
            // The complete reply includes the Reply envelope, not only data.
            if reply_json_bytes(&request_id, &result).is_none_or(|bytes| bytes > REPO_NAMES_REPLY_BYTES) {
                return Err(error(ErrorCode::OutputLimit, "仓库名字回复超过字节上限"));
            }
            Ok(result)
        })();
        attach(result, &request_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        git::{DiscoveryEnv, Runner},
        review::repo_key,
        test_common::{add_and_scan, root_leaf, TestRepo},
        types::RepoState,
    };
    use std::{os::unix::fs::PermissionsExt, path::Path};

    fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }
    fn key(root: &Path) -> RepoKey { RepoKey::new(&repo_key(root)).unwrap() }
    fn write_names(path: &Path, entries: &[(RepoKey, Option<&str>)]) {
        let mut repos = serde_json::Map::new();
        for (key, name) in entries {
            let mut state = RepoState::default();
            state.name = name.map(str::to_owned);
            repos.insert(key.as_str().to_owned(), serde_json::json!({
                "state": serde_json::to_value(&state).unwrap(),
                "lastImportAt": 7,
            }));
        }
        std::fs::write(path, serde_json::to_vec(&serde_json::json!({"version": 1, "repos": repos})).unwrap()).unwrap();
    }
    fn service(data: &TestRepo) -> Service {
        let service = Service::new(Runner::new(), env());
        service.bind_data_dir(data.root.clone()).unwrap();
        service.bind_project_tree_paths(data.root.join("project-tree.json"), data.root.join("projects.json")).unwrap();
        service
    }
    fn request(keys: Option<Vec<RepoKey>>) -> GetRepoNamesRequest {
        GetRepoNamesRequest { request_id: "names".into(), repo_keys: keys }
    }
    fn names(s: &Service, keys: Option<Vec<RepoKey>>) -> Result<RepoNamesResult, AppError> {
        let lease = s.begin_project_operation().unwrap();
        s.get_repo_names(request(keys), &lease)
    }
    fn name_of<'a>(result: &'a RepoNamesResult, key: &RepoKey) -> Option<&'a str> {
        result.names.iter().find(|entry| &entry.repo_key == key).unwrap().name.as_deref()
    }

    #[test]
    fn repo_names_follow_tree_whitelist_and_never_open() {
        let a = TestRepo::new(ObjectFormat::Sha1);
        let b = TestRepo::new(ObjectFormat::Sha1);
        for t in [&a, &b] { t.write(b"a", b"one\n"); t.commit("one"); }
        let data = TestRepo::empty();
        let svc = service(&data);
        svc.bootstrap().unwrap();
        let (_, a_project) = add_and_scan(&svc, &a.root).unwrap();
        let (b_snapshot, b_project) = add_and_scan(&svc, &b.root).unwrap();
        let b_leaf = root_leaf(&b_snapshot);
        let keys = [key(&a.root), key(&b.root)];
        write_names(&data.root.join("repo-states.json"), &[(keys[0].clone(), Some("A")), (keys[1].clone(), Some("B"))]);
        let listed = svc.list_projects(&svc.begin_project_operation().unwrap(), None).unwrap();
        let all = names(&svc, Some(vec![keys[1].clone(), keys[0].clone()])).unwrap();
        assert_eq!(all.project_revision, listed.list.revision);
        assert!(all.bindings.is_empty(), "G2 bindings are always empty");
        let mut sorted=keys.to_vec();sorted.sort();
        assert_eq!(all.names.iter().map(|name| name.repo_key.clone()).collect::<Vec<_>>(), sorted);
        assert_eq!(name_of(&all, &keys[0]), Some("A"));
        assert_eq!(name_of(&all, &keys[1]), Some("B"));
        assert!(!svc.lock().unwrap().has_repo(), "name reads never open a repository");

        // Null is a business rejection, not "all leaves".
        assert_eq!(names(&svc, None).unwrap_err().code, ErrorCode::InvalidRequest);
        // Hidden leaves stay authorized; hidden state is presentation only.
        let change = UpdateProjectTreeStateRequest {
            request_id: "hide".into(), project_id: b_project.clone(),
            change: TreeStateChange::Hidden { repository_id: b_leaf.clone(), hidden: true },
        };
        svc.update_project_tree_state(&svc.begin_project_operation().unwrap(), &change).unwrap();
        let hidden = names(&svc, Some(vec![keys[1].clone()])).unwrap();
        assert_eq!(name_of(&hidden, &keys[1]), Some("B"));
        // Removing the project revokes its last association immediately.
        svc.remove_project(&svc.begin_project_operation().unwrap(), &b_project).unwrap();
        assert_eq!(names(&svc, Some(vec![keys[1].clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(names(&svc, Some(vec![keys[0].clone()])).unwrap().names.len(), 1);
        let _ = a_project;
    }

    #[test]
    fn repo_names_reject_unknown_keys_before_store_and_empty_skips_store() {
        let repo = TestRepo::new(ObjectFormat::Sha1);
        repo.write(b"a", b"one\n"); repo.commit("one");
        let data = TestRepo::empty();
        let svc = service(&data);
        svc.bootstrap().unwrap();
        let (_, project) = add_and_scan(&svc, &repo.root).unwrap();
        let known = key(&repo.root);
        let store = data.root.join("repo-states.json");
        write_names(&store, &[(known.clone(), Some("Known"))]);
        let unknown = RepoKey::new("00").unwrap();
        let started = svc.runner.test_spawn_attempts();
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o000)).unwrap();
        assert_eq!(names(&svc, Some(vec![unknown.clone()])).unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(names(&svc, Some(vec![unknown, known.clone()])).unwrap_err().code, ErrorCode::InvalidRequest, "one unknown key rejects the whole batch before loading");
        assert_eq!(names(&svc, Some(vec![known.clone()])).unwrap_err().code, ErrorCode::StorageFailed, "a known key would have loaded the unreadable store");
        // An empty batch still checks data dir, tree store and page lease, but
        // never opens the unreadable names store.
        let empty = names(&svc, Some(vec![])).unwrap();
        assert!(empty.names.is_empty() && empty.bindings.is_empty() && empty.warnings.is_empty());
        std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(names(&svc, Some(vec![known.clone()])).unwrap().names.len(), 1);
        assert_eq!(svc.runner.test_spawn_attempts(), started, "name reads, including rejects, must never spawn Git");
        let _ = project;
    }

    #[test]
    fn repo_names_reply_and_request_joint_byte_helpers() {
        let keys = (0..200u32).map(|n| {
            RepoKey::new(&format!("{n:04x}{}", "a".repeat(8188))).unwrap()
        }).collect::<Vec<_>>();
        let request = GetRepoNamesRequest { request_id: "long".into(), repo_keys: Some(keys.clone()) };
        assert!(crate::types::request_json_bytes(&request).unwrap() > crate::types::REPO_NAMES_REQUEST_BYTES);
        let names = keys.into_iter().map(|repo_key| RepoName { repo_key, name: Some("x".repeat(255)) }).collect();
        let result = RepoNamesResult { project_revision: 1, bindings: Vec::new(), names, warnings: Vec::new() };
        assert!(crate::types::reply_json_bytes("long", &result).unwrap() > crate::types::REPO_NAMES_REPLY_BYTES);
    }

    #[test]
    fn repo_names_revalidate_tree_revision() {
        use super::super::TestServiceHook;
        use std::sync::{mpsc, Arc};
        use std::time::Duration;
        for (stage, label) in [(ServiceStage::RepoNamesBeforeStore, "before"), (ServiceStage::RepoNamesAfterStore, "after")] {
            for action in ["remove", "invalidate", "hidden", "alias"] {
                let repo = TestRepo::new(ObjectFormat::Sha1);
                repo.write(b"a", b"one\n"); repo.commit("one");
                let data = TestRepo::empty();
                let svc = Arc::new(service(&data));
                svc.bootstrap().unwrap();
                let (snapshot, project) = add_and_scan(&svc, &repo.root).unwrap();
                let key = key(&repo.root);
                write_names(&data.root.join("repo-states.json"), &[(key.clone(), Some("Known"))]);
                let lease = svc.begin_project_operation().unwrap();
                let (ready_tx, ready_rx) = mpsc::channel();
                let (release_tx, release_rx) = mpsc::channel();
                let key = key.clone();
                let worker = {
                    let service = svc.clone();
                    let checks = svc.clone();
                    std::thread::spawn(move || {
                        let _hook = TestServiceHook::install(move |at| {
                            if at == stage {
                                assert!(checks.session.try_lock().is_ok(), "Session lock held at {label}");
                                assert!(checks.tree.inner.try_lock().is_ok(), "tree lock held at {label}");
                                assert!(checks.repo_states.try_lock().is_ok(), "repo_states lock held at {label}");
                                ready_tx.send(()).unwrap();
                                release_rx.recv().unwrap();
                            }
                        });
                        service.get_repo_names(request(Some(vec![key.clone()])), &lease)
                    })
                };
                ready_rx.recv_timeout(Duration::from_secs(5)).unwrap();
                match action {
                    "remove" => { svc.remove_project(&svc.begin_project_operation().unwrap(), &project).unwrap(); }
                    "hidden" => {
                        let leaf = snapshot.tree.as_ref().unwrap().repositories[0].repository_id.clone();
                        let change = UpdateProjectTreeStateRequest {
                            request_id: "hide".into(), project_id: project.clone(),
                            change: TreeStateChange::Hidden { repository_id: leaf, hidden: true },
                        };
                        svc.update_project_tree_state(&svc.begin_project_operation().unwrap(), &change).unwrap();
                    }
                    "alias" => {
                        let change = UpdateProjectTreeStateRequest {
                            request_id: "alias".into(), project_id: project.clone(),
                            change: TreeStateChange::Alias { alias: Some("Changed".into()) },
                        };
                        svc.update_project_tree_state(&svc.begin_project_operation().unwrap(), &change).unwrap();
                    }
                    _ => svc.invalidate(),
                }
                release_tx.send(()).unwrap();
                assert_eq!(worker.join().unwrap().unwrap_err().code, ErrorCode::StaleRequest, "{label}+{action}");
            }
        }
    }
}
