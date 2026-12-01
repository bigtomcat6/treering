mod common;

use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt},
    path::PathBuf,
    sync::Arc,
    time::{Duration, UNIX_EPOCH},
};

use common::{TestRepo, TestService};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    store::Clock,
    types::*,
};

const T0: u64 = 1_700_000_000_000;

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

fn fixed_clock() -> Clock { Arc::new(|| UNIX_EPOCH + Duration::from_millis(T0)) }

fn bound_service(data: &TestRepo) -> TestService {
    let service = TestService::new(Runner::new(), env());
    service.bind_data_dir(data.root.clone()).unwrap();
    service.set_clock(fixed_clock());
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    service
}

fn open(service: &TestService, t: &TestRepo) -> RepoInfo {
    service.add_and_open(&t.root).unwrap()
}

fn commit_one(t: &TestRepo) {
    t.write(b"a", b"one\n");
    t.commit("one");
}

fn get(service: &TestService, repo_id: &str) -> Result<RepoStateResult, AppError> {
    service.get_repo_state(GetRepoStateRequest { request_id: "get".into(), repo_id: repo_id.into() })
}

fn export(service: &TestService, repo_id: &str) -> Result<ExportRepoConfigResult, AppError> {
    service.export_repo_config(ExportRepoConfigRequest { request_id: "export".into(), repo_id: repo_id.into() })
}

fn apply(service: &TestService, repo_id: &str, exported_at: u64, apply: bool) -> Result<RepoStateResult, AppError> {
    service.apply_repo_config_import(ApplyRepoConfigImportRequest {
        request_id: "apply".into(), repo_id: repo_id.into(), exported_at, apply,
    })
}

fn config_path(t: &TestRepo) -> PathBuf { t.root.join(".vscode").join("vscode-git-graph.json") }

fn write_config(t: &TestRepo, value: &serde_json::Value) {
    t.write(b".vscode/vscode-git-graph.json", &serde_json::to_vec(value).unwrap());
}

fn ignored_warning(result: &RepoStateResult) -> bool {
    result.warnings.iter().any(|warning| warning.code == "repoConfigFileIgnored")
}

#[test]
fn export_creates_vscode_and_syncs_last_import() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    assert!(!t.root.join(".vscode").exists());

    let exported = export(&service, &repo.repo_id).unwrap();
    assert_eq!(exported.exported_at, T0);
    assert_eq!(exported.path_encoding, PathEncoding::Utf8);
    assert!(exported.path.ends_with("vscode-git-graph.json"), "{}", exported.path);
    let metadata = fs::metadata(t.root.join(".vscode")).unwrap();
    assert!(metadata.is_dir());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o755);
    assert_eq!(
        fs::read(config_path(&t)).unwrap(),
        format!("{{\n    \"exportedAt\": {T0}\n}}\n").into_bytes(),
    );

    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.last_import_at, T0);
    assert!(result.pending_import.is_none());
    assert!(result.warnings.is_empty());
}

#[test]
fn vscode_symlink_rejected() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let outside = TestRepo::empty();
    let outside_config = format!("{{\"exportedAt\":{}}}", T0 + 1).into_bytes();
    outside.write(b".vscode/vscode-git-graph.json", &outside_config);
    symlink(&outside.root, t.root.join(".vscode")).unwrap();

    let error = export(&service, &repo.repo_id).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidFile);
    assert_eq!(error.request_id, "export");
    assert_eq!(fs::read(outside.root.join(".vscode").join("vscode-git-graph.json")).unwrap(), outside_config);

    let result = get(&service, &repo.repo_id).unwrap();
    assert!(result.pending_import.is_none(), "read must not follow a symlinked .vscode");
    assert!(ignored_warning(&result), "{:?}", result.warnings);
}

#[test]
fn target_symlink_replaced_not_followed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    fs::create_dir(t.root.join(".vscode")).unwrap();
    let outside = TestRepo::empty();
    outside.write(b"payload", b"outside\n");
    symlink(outside.root.join("payload"), config_path(&t)).unwrap();

    export(&service, &repo.repo_id).unwrap();
    let metadata = fs::symlink_metadata(config_path(&t)).unwrap();
    assert!(metadata.is_file() && !metadata.file_type().is_symlink(), "export must replace the symlink itself");
    assert_eq!(fs::read(outside.root.join("payload")).unwrap(), b"outside\n");
}

#[test]
fn newer_file_offers_import() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);

    write_config(&t, &serde_json::json!({"exportedAt": T0 + 1}));
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    assert_eq!(pending.exported_at, T0 + 1);
    assert!(pending.invalid_field.is_none());

    export(&service, &repo.repo_id).unwrap();
    write_config(&t, &serde_json::json!({"exportedAt": T0}));
    assert!(get(&service, &repo.repo_id).unwrap().pending_import.is_none());
    write_config(&t, &serde_json::json!({"exportedAt": T0 - 1}));
    assert!(get(&service, &repo.repo_id).unwrap().pending_import.is_none());

    for value in [
        serde_json::json!({"exportedAt": 1.5}),
        serde_json::json!({"exportedAt": 0}),
        serde_json::json!({"exportedAt": (1u64 << 53)}),
    ] {
        write_config(&t, &value);
        assert!(get(&service, &repo.repo_id).unwrap().pending_import.is_none(), "{value}");
    }
}

#[test]
fn invalid_field_reported() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    write_config(&t, &serde_json::json!({"exportedAt": T0 + 1, "hideRemotes": "not-an-array"}));

    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    assert_eq!(pending.exported_at, T0 + 1);
    assert_eq!(pending.invalid_field.as_deref(), Some("hideRemotes"));

    let error = apply(&service, &repo.repo_id, T0 + 1, true).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(error.request_id, "apply");
    assert!(error.message.contains("hideRemotes"), "{error:?}");
    assert!(!data.root.join("repo-states.json").exists(), "a rejected import must not write state");

    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, RepoState::default());
    assert_eq!(result.last_import_at, 0);
    assert_eq!(result.pending_import.unwrap().invalid_field.as_deref(), Some("hideRemotes"));
}

#[test]
fn apply_overrides_only_present_fields() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let mut initial = RepoState::default();
    initial.name = Some("Mine".into());
    initial.show_tags = Override::Disabled;
    service.update_repo_state(UpdateRepoStateRequest {
        request_id: "update".into(), repo_id: repo.repo_id.clone(), state: initial,
    }).unwrap();

    write_config(&t, &serde_json::json!({"exportedAt": T0, "showStashes": false}));
    let applied = apply(&service, &repo.repo_id, T0, true).unwrap();
    assert_eq!(applied.state.name.as_deref(), Some("Mine"));
    assert_eq!(applied.state.show_tags, Override::Disabled);
    assert_eq!(applied.state.show_stashes, Override::Disabled);
    assert_eq!(applied.last_import_at, T0);
    assert!(applied.pending_import.is_none());

    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, applied.state);
    assert_eq!(result.last_import_at, T0);
    assert!(result.pending_import.is_none());
}

#[test]
fn decline_ignores_invalid_field() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let mut initial = RepoState::default();
    initial.name = Some("Mine".into());
    service.update_repo_state(UpdateRepoStateRequest {
        request_id: "update".into(), repo_id: repo.repo_id.clone(), state: initial.clone(),
    }).unwrap();

    write_config(&t, &serde_json::json!({"exportedAt": T0, "hideRemotes": "not-an-array"}));
    let declined = apply(&service, &repo.repo_id, T0, false).unwrap();
    assert_eq!(declined.state, initial, "declining must never apply fields, even invalid ones");
    assert_eq!(declined.last_import_at, T0);
    assert!(declined.pending_import.is_none());
    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, initial);
    assert_eq!(result.last_import_at, T0);
    assert!(result.pending_import.is_none());
}

#[test]
fn exact_size_config_file_is_read() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let prefix = format!("{{\"exportedAt\":{},", T0 + 1);
    let suffix = "}";
    let pad = 256 * 1024 - prefix.len() - "\"pad\":\"\"".len() - suffix.len();
    let body = format!("{prefix}\"pad\":\"{}\"{suffix}", "x".repeat(pad));
    assert_eq!(body.len(), 256 * 1024);
    t.write(b".vscode/vscode-git-graph.json", body.as_bytes());
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    assert_eq!(pending.exported_at, T0 + 1);
    assert!(pending.invalid_field.is_none());
}

#[test]
fn decline_only_updates_last_import() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    let mut initial = RepoState::default();
    initial.name = Some("Mine".into());
    service.update_repo_state(UpdateRepoStateRequest {
        request_id: "update".into(), repo_id: repo.repo_id.clone(), state: initial.clone(),
    }).unwrap();

    write_config(&t, &serde_json::json!({"exportedAt": T0, "showTags": true}));
    let declined = apply(&service, &repo.repo_id, T0, false).unwrap();
    assert_eq!(declined.state, initial);
    assert_eq!(declined.last_import_at, T0);
    assert!(declined.pending_import.is_none());

    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, initial);
    assert_eq!(result.last_import_at, T0);
    assert!(result.pending_import.is_none());
}

#[test]
fn file_changed_between_calls() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    write_config(&t, &serde_json::json!({"exportedAt": T0}));
    assert_eq!(get(&service, &repo.repo_id).unwrap().pending_import.unwrap().exported_at, T0);

    write_config(&t, &serde_json::json!({"exportedAt": T0 + 1, "showTags": true}));
    let error = apply(&service, &repo.repo_id, T0, true).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged);
    assert_eq!(error.request_id, "apply");
    assert!(error.message.contains("配置文件已变化"), "{error:?}");
    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, RepoState::default());
    assert_eq!(result.last_import_at, 0);
    assert_eq!(result.pending_import.unwrap().exported_at, T0 + 1);
}

#[test]
fn oversized_or_symlinked_file_ignored() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);

    let oversized = format!("{{\"exportedAt\":{T0},\"pad\":\"{}\"}}", "x".repeat(256 * 1024)).into_bytes();
    assert!(oversized.len() > 256 * 1024);
    t.write(b".vscode/vscode-git-graph.json", &oversized);
    let result = get(&service, &repo.repo_id).unwrap();
    assert!(result.pending_import.is_none());
    assert!(ignored_warning(&result), "{:?}", result.warnings);

    fs::remove_file(config_path(&t)).unwrap();
    let outside = TestRepo::empty();
    outside.write(b"config", format!("{{\"exportedAt\":{}}}", T0 + 1).as_bytes());
    symlink(outside.root.join("config"), config_path(&t)).unwrap();
    let result = get(&service, &repo.repo_id).unwrap();
    assert!(result.pending_import.is_none(), "a symlinked config file must not be read");
    assert!(ignored_warning(&result), "{:?}", result.warnings);
}

#[test]
fn upstream_style_sample_imports() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    // Written for this test; the shape mirrors the documented interoperable
    // fields (booleans for the tri-state overrides, an upstream-style sample).
    write_config(&t, &serde_json::json!({
        "commitOrdering": "topo",
        "exportedAt": T0 + 1,
        "fileViewType": "tree",
        "hideRemotes": ["origin"],
        "includeCommitsMentionedByReflogs": true,
        "issueLinkingConfig": {"issue": "#123", "url": "https://example.invalid/issues/${issue}"},
        "name": "Upstream sample",
        "onlyFollowFirstParent": false,
        "onRepoLoadShowCheckedOutBranch": true,
        "onRepoLoadShowSpecificBranches": ["main", "feature/x"],
        "pullRequestConfig": {
            "provider": "gitlab", "custom": null, "hostRootUrl": "https://gitlab.example",
            "sourceRemote": "origin", "sourceOwner": "so", "sourceRepo": "sr",
            "destRemote": null, "destOwner": "do", "destRepo": "dr",
            "destProjectId": "42", "destBranch": "main",
        },
        "showRemoteBranches": false,
        "showStashes": true,
        "showTags": false,
        "unknownField": {"ignored": true},
    }));

    let applied = apply(&service, &repo.repo_id, T0 + 1, true).unwrap();
    assert_eq!(applied.state.commit_ordering, RepoCommitOrdering::Topo);
    assert_eq!(applied.state.file_view_type, FileViewType::Tree);
    assert_eq!(applied.state.hide_remotes, vec!["origin".to_string()]);
    assert_eq!(applied.state.include_commits_mentioned_by_reflogs, Override::Enabled);
    assert_eq!(applied.state.only_follow_first_parent, Override::Disabled);
    assert_eq!(applied.state.on_repo_load_show_checked_out_branch, Override::Enabled);
    assert_eq!(applied.state.on_repo_load_show_specific_branches, Some(vec!["main".into(), "feature/x".into()]));
    assert_eq!(applied.state.show_remote_branches, Override::Disabled);
    assert_eq!(applied.state.show_stashes, Override::Enabled);
    assert_eq!(applied.state.show_tags, Override::Disabled);
    assert_eq!(applied.state.name.as_deref(), Some("Upstream sample"));
    let issue = applied.state.issue_linking_config.as_ref().unwrap();
    assert_eq!(issue.issue, "#123");
    assert_eq!(issue.url, "https://example.invalid/issues/${issue}");
    let pull = applied.state.pull_request_config.as_ref().unwrap();
    assert_eq!(pull.provider, PullRequestProvider::Gitlab);
    assert!(pull.custom.is_none());
    assert_eq!(pull.host_root_url, "https://gitlab.example");
    assert_eq!(pull.source_remote, "origin");
    assert_eq!(pull.source_owner, "so");
    assert_eq!(pull.source_repo, "sr");
    assert_eq!(pull.dest_remote, None);
    assert_eq!(pull.dest_owner, "do");
    assert_eq!(pull.dest_repo, "dr");
    assert_eq!(pull.dest_project_id, "42");
    assert_eq!(pull.dest_branch, "main");
    assert_eq!(applied.state.view, ViewState::default());
    assert_eq!(applied.last_import_at, T0 + 1);
    assert!(applied.pending_import.is_none());
}

#[test]
fn update_keeps_last_import_at() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    write_config(&t, &serde_json::json!({"exportedAt": T0, "showTags": true}));
    apply(&service, &repo.repo_id, T0, false).unwrap();

    let mut next = RepoState::default();
    next.name = Some("Next".into());
    let updated = service.update_repo_state(UpdateRepoStateRequest {
        request_id: "update".into(), repo_id: repo.repo_id.clone(), state: next.clone(),
    }).unwrap();
    assert_eq!(updated.state, next);
    assert_eq!(updated.last_import_at, T0);
    assert!(updated.pending_import.is_none());

    let result = get(&service, &repo.repo_id).unwrap();
    assert_eq!(result.state, next);
    assert_eq!(result.last_import_at, T0);
    assert!(result.pending_import.is_none());
}

enum Swap { Directory, Symlink }

struct ReplacedRoot { original: PathBuf, saved: PathBuf, replacement: Option<PathBuf>, symlink: bool }

impl ReplacedRoot {
    fn new(t: &TestRepo, outside: &TestRepo, swap: Swap) -> Self {
        let original = t.root.clone();
        let saved = original.with_file_name(format!("{}-saved-root", original.file_name().unwrap().to_string_lossy()));
        fs::rename(&original, &saved).unwrap();
        match swap {
            Swap::Directory => {
                fs::rename(&outside.root, &original).unwrap();
                Self { original, saved, replacement: Some(outside.root.clone()), symlink: false }
            },
            Swap::Symlink => {
                symlink(&outside.root, &original).unwrap();
                Self { original, saved, replacement: None, symlink: true }
            },
        }
    }
}

impl Drop for ReplacedRoot {
    fn drop(&mut self) {
        if self.symlink { let _ = fs::remove_file(&self.original); }
        else if let Some(replacement) = &self.replacement { let _ = fs::rename(&self.original, replacement); }
        else { let _ = fs::remove_dir_all(&self.original); }
        let _ = fs::rename(&self.saved, &self.original);
    }
}

#[test]
fn replaced_root_blocks_config_read() {
    for swap in [Swap::Directory, Swap::Symlink] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&t);
        let outside = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&outside);
        outside.write(b".vscode/vscode-git-graph.json", format!("{{\"exportedAt\":{}}}", T0 + 1).as_bytes());
        let data = TestRepo::empty();
        let service = bound_service(&data);
        let repo = open(&service, &t);
        let _swap = ReplacedRoot::new(&t, &outside, swap);

        let error = get(&service, &repo.repo_id).unwrap_err();
        assert_eq!(error.code, ErrorCode::RepositoryChanged);
        assert_eq!(error.request_id, "get");
        let stale = get(&service, &repo.repo_id).unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleSession);
    }
}

#[test]
fn replaced_root_blocks_export_without_external_write() {
    for swap in [Swap::Directory, Swap::Symlink] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&t);
        let outside = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&outside);
        let data = TestRepo::empty();
        let service = bound_service(&data);
        let repo = open(&service, &t);
        let _swap = ReplacedRoot::new(&t, &outside, swap);

        let error = export(&service, &repo.repo_id).unwrap_err();
        assert_eq!(error.code, ErrorCode::RepositoryChanged);
        assert_eq!(error.request_id, "export");
        assert!(!t.root.join(".vscode").exists(), "export wrote into a replaced root");
        let stale = export(&service, &repo.repo_id).unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleSession);
    }
}

#[test]
fn replaced_root_blocks_import() {
    for swap in [Swap::Directory, Swap::Symlink] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&t);
        let outside = TestRepo::new(ObjectFormat::Sha1);
        commit_one(&outside);
        outside.write(b".vscode/vscode-git-graph.json", format!("{{\"exportedAt\":{}}}", T0 + 1).as_bytes());
        let data = TestRepo::empty();
        let service = bound_service(&data);
        let repo = open(&service, &t);
        let _swap = ReplacedRoot::new(&t, &outside, swap);

        let error = apply(&service, &repo.repo_id, T0 + 1, true).unwrap_err();
        assert_eq!(error.code, ErrorCode::RepositoryChanged);
        assert_eq!(error.request_id, "apply");
        assert!(!data.root.join("repo-states.json").exists(), "a rejected import must not write state");
        let stale = apply(&service, &repo.repo_id, T0 + 1, true).unwrap_err();
        assert_eq!(stale.code, ErrorCode::StaleSession);
    }
}

#[test]
fn pending_import_rejects_non_object_and_unknown_only() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    fs::create_dir(t.root.join(".vscode")).unwrap();
    fs::write(config_path(&t), b"[1,2,3]").unwrap();
    assert!(get(&service, &repo.repo_id).unwrap().pending_import.is_none());
    fs::write(config_path(&t), b"not json").unwrap();
    assert!(get(&service, &repo.repo_id).unwrap().pending_import.is_none());
    fs::write(config_path(&t), br#"{"exportedAt":1700000000001,"unknown":{"a":1}}"#).unwrap();
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    assert_eq!(pending.exported_at, 1_700_000_000_001);
    assert!(pending.invalid_field.is_none());
}

#[test]
fn pending_import_reports_first_invalid_field_in_spec_order() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    commit_one(&t);
    let data = TestRepo::empty();
    let service = bound_service(&data);
    let repo = open(&service, &t);
    write_config(&t, &serde_json::json!({
        "exportedAt": T0 + 1,
        "name": 123,
        "hideRemotes": "not-an-array",
        "showTags": "yes",
    }));
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    // spec 3 field order: hideRemotes precedes name and showTags.
    assert_eq!(pending.invalid_field.as_deref(), Some("hideRemotes"));

    write_config(&t, &serde_json::json!({
        "exportedAt": T0 + 1,
        "commitOrdering": "bogus",
        "hideRemotes": "not-an-array",
    }));
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    assert_eq!(pending.invalid_field.as_deref(), Some("commitOrdering"));

    write_config(&t, &serde_json::json!({
        "exportedAt": T0 + 1,
        "hideRemotes": "not-an-array",
        "showTags": "yes",
    }));
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    // hideRemotes precedes showTags in the same table.
    assert_eq!(pending.invalid_field.as_deref(), Some("hideRemotes"));

    write_config(&t, &serde_json::json!({
        "exportedAt": T0 + 1,
        "issueLinkingConfig": {"issue": "", "url": "https://i"},
        "name": 123,
    }));
    let pending = get(&service, &repo.repo_id).unwrap().pending_import.unwrap();
    // issueLinkingConfig precedes name in the same table.
    assert_eq!(pending.invalid_field.as_deref(), Some("issueLinkingConfig"));
}
