mod common;
use common::{git_binary, ActionFixture, TestRepo, TestService};
use treering_core::{
    exec::UserEnv,
    git::{DiscoveryEnv, Runner},
    types::*,
};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn env() -> DiscoveryEnv { DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]} }

fn service() -> TestService { TestService::new(Runner::new(), env()) }

fn bind(dir: &std::path::Path) -> TestService {
    let s = service();
    s.bind_data_dir(dir.to_owned()).unwrap();
    s
}

#[test]
fn not_bound_is_not_configured() {
    let s = service();
    let get = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap_err();
    assert_eq!(get.code, ErrorCode::NotConfigured);
    let update = s.update_settings(UpdateSettingsRequest {
        request_id: "u".into(),
        changes: serde_json::Map::new(),
        ui_state: None,
    }).unwrap_err();
    assert_eq!(update.code, ErrorCode::NotConfigured);
    assert_eq!(s.data_dir().unwrap_err().code, ErrorCode::NotConfigured);
}

#[test]
fn defaults_for_all_keys() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.values.len(), 77);
    assert_eq!(result.values["repository.commits.initialLoad"], 300);
    let colours = result.values["graph.colours"].as_array().unwrap();
    assert_eq!(colours.len(), 12);
    for (got, want) in colours.iter().zip(["#0085d9","#d9008f","#00d90a","#d98500","#a300d9","#ff0000","#00d9cc","#e138e8","#85d900","#dc5b23","#6f24d6","#ffcc00"]) {
        assert_eq!(got, want);
    }
    let columns = result.values["defaultColumnVisibility"].as_object().unwrap();
    for key in ["Date", "Author", "Commit"] { assert_eq!(columns[key], true); }
    assert_eq!(result.values["integrations.terminalApp"], "Terminal");
    assert_eq!(result.values["fileEncoding"], "utf8");
    assert!(result.explicit.is_empty());
}

#[test]
fn depth_setting_has_77_key_schema() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let defaults = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(defaults.values.len(), 77);
    assert_eq!(defaults.values["maxDepthOfRepoSearch"], 3);
    assert_eq!(defaults.values["repositoryDropdownOrder"], "Manual");
    assert!(defaults.explicit.is_empty(), "the new depth key starts implicit at its default");
    assert_eq!(defaults.ui_state, UiState::default());

    // The complete 77-key values object is accepted in both directions.
    let full = SettingsResult {
        values: defaults.values.clone(),
        explicit: Vec::new(),
        ui_state: UiState::default(),
        warnings: Vec::new(),
    };
    let encoded = serde_json::to_value(&full).unwrap();
    assert_eq!(serde_json::from_value::<SettingsResult>(encoded).unwrap(), full);

    // values/changes/explicit each stop at 77.
    let mut values78 = defaults.values.clone();
    values78.insert("unknown.setting".into(), serde_json::json!(true));
    for values in [defaults.values.clone(), values78] {
        let result = SettingsResult { values, explicit: Vec::new(), ui_state: UiState::default(), warnings: Vec::new() };
        let expected = result.values.len() == 77;
        assert_eq!(serde_json::to_value(&result).is_ok(), expected, "values length boundary");
    }
    let keys77 = (0..77).map(|n| format!("k{n:03}")).collect::<Vec<_>>();
    let keys78 = (0..78).map(|n| format!("k{n:03}")).collect::<Vec<_>>();
    for keys in [keys77.clone(), keys78.clone()] {
        let result = SettingsResult {
            values: defaults.values.clone(),
            explicit: keys.clone(),
            ui_state: UiState::default(),
            warnings: Vec::new(),
        };
        assert_eq!(serde_json::to_value(&result).is_ok(), keys.len() == 77, "explicit length boundary");
        let raw = serde_json::json!({
            "values": defaults.values.clone(),
            "explicit": keys,
            "uiState": UiState::default(),
            "warnings": [],
        });
        assert_eq!(serde_json::from_value::<SettingsResult>(raw).is_ok(), keys.len() == 77, "explicit decode boundary");
    }
    let changes = |count: usize| (0..count).map(|n| (format!("k{n:03}"), serde_json::json!(true))).collect::<serde_json::Map<_, _>>();
    for count in [77usize, 78] {
        let request = UpdateSettingsRequest { request_id: "u".into(), changes: changes(count), ui_state: None };
        assert_eq!(serde_json::to_value(&request).is_ok(), count == 77, "changes length boundary");
        let raw = serde_json::json!({"requestId": "u", "changes": changes(count), "uiState": null});
        assert_eq!(serde_json::from_value::<UpdateSettingsRequest>(raw).is_ok(), count == 77, "changes decode boundary");
    }

    let update = |value: serde_json::Value| {
        let mut changes = serde_json::Map::new();
        changes.insert("maxDepthOfRepoSearch".into(), value);
        s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None })
    };
    for depth in [0u8, 16] {
        let result = update(serde_json::json!(depth)).unwrap();
        assert_eq!(result.values["maxDepthOfRepoSearch"], depth);
        assert!(result.explicit.contains(&"maxDepthOfRepoSearch".to_string()));
    }
    for bad in [serde_json::json!(-1), serde_json::json!(17), serde_json::json!(1.5), serde_json::json!("3")] {
        let error = update(bad.clone()).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "accepted maxDepthOfRepoSearch={bad}");
        assert!(error.message.contains("maxDepthOfRepoSearch"), "{error:?}");
        let current = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
        assert_eq!(current.values["maxDepthOfRepoSearch"], 16, "an invalid depth must not change the effective value");
    }
    let reset = update(serde_json::Value::Null).unwrap();
    assert_eq!(reset.values["maxDepthOfRepoSearch"], 3);
    assert!(!reset.explicit.contains(&"maxDepthOfRepoSearch".to_string()));
    assert_eq!(reset.values.len(), 77);
}

#[test]
fn update_and_reset() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let mut changes = serde_json::Map::new();
    changes.insert("date.format".into(), serde_json::json!("Relative"));
    changes.insert("markdown".into(), serde_json::json!(false));
    let result = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    assert_eq!(result.explicit, vec!["date.format".to_string(), "markdown".to_string()]);
    assert_eq!(result.values["date.format"], "Relative");
    assert_eq!(result.values["markdown"], false);
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["settings"]["date.format"], "Relative");
    assert_eq!(file["settings"]["markdown"], false);

    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::Value::Null);
    let result = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    assert_eq!(result.explicit, vec!["date.format".to_string()]);
    assert_eq!(result.values["markdown"], true);

    let reopened = bind(&dir);
    let result = reopened.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.explicit, vec!["date.format".to_string()]);
    assert_eq!(result.values["date.format"], "Relative");
    assert_eq!(result.values["markdown"], true);
}

#[test]
fn all_or_nothing() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::json!(false));
    changes.insert("date.format".into(), serde_json::json!("bad"));
    let error = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("date.format"));
    assert!(!dir.join("settings.json").exists());
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.values["markdown"], true);
    assert_eq!(result.values["date.format"], "Date & Time");

    for value in [serde_json::json!(1), serde_json::Value::Null] {
        let mut changes = serde_json::Map::new();
        changes.insert("foo.bar".into(), value);
        let error = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert!(error.message.contains("foo.bar"));
        assert!(!dir.join("settings.json").exists(), "unknown keys must not write even when null");
        let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
        assert_eq!(result.values["markdown"], true);
        assert_eq!(result.values["date.format"], "Date & Time");
        assert!(result.explicit.is_empty());
    }
}

#[test]
fn ui_state_replaced_whole() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let mut state = UiState::default();
    state.always_accept_checkout_commit = true;
    state.find_case_sensitive = true;
    let result = s.update_settings(UpdateSettingsRequest {
        request_id: "u".into(), changes: serde_json::Map::new(), ui_state: Some(state),
    }).unwrap();
    assert!(result.ui_state.always_accept_checkout_commit);
    assert!(result.ui_state.find_case_sensitive);
    let unchanged = s.update_settings(UpdateSettingsRequest {
        request_id: "u".into(), changes: serde_json::Map::new(), ui_state: None,
    }).unwrap();
    assert!(unchanged.ui_state.always_accept_checkout_commit);
    assert!(unchanged.ui_state.find_case_sensitive);
}

#[test]
fn file_with_unknown_and_invalid_values() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), br#"{"version":1,"settings":{"old.key":1,"markdown":"yes","graph.style":"angular","graph.colours":["rgb(1,2,3"]},"uiState":null}"#).unwrap();
    let s = bind(&dir);
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.values["graph.style"], "angular");
    assert!(!result.values.contains_key("old.key"));
    assert_eq!(result.values["markdown"], true);
    assert_eq!(result.values["graph.colours"].as_array().unwrap().len(), 12, "a missing right parenthesis must be rejected on load");
    assert!(result.warnings.iter().any(|w| w.code == "unknownSetting" && w.message.contains("old.key")));
    assert!(result.warnings.iter().any(|w| w.code == "invalidSetting" && w.message.contains("markdown")));
    assert!(result.warnings.iter().any(|w| w.code == "invalidSetting" && w.message.contains("graph.colours")));

    // An invalid uiState in the file restores the default and warns.
    let dir2 = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir2).unwrap();
    std::fs::write(dir2.join("settings.json"), br#"{"version":1,"settings":{},"uiState":{"alwaysAcceptCheckoutCommit":"yes"}}"#).unwrap();
    let s2 = bind(&dir2);
    let result2 = s2.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert!(!result2.ui_state.always_accept_checkout_commit);
    assert!(result2.warnings.iter().any(|w| w.code == "invalidSetting"));
}

#[test]
fn corrupt_file_quarantined() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), b"{").unwrap();
    let s = bind(&dir);
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.values.len(), 77);
    assert!(result.warnings.iter().any(|w| w.code == "storeQuarantined"));
    let names: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().any(|n| {
        let prefix = "settings.json.corrupt-";
        n.starts_with(prefix) && n[prefix.len()..].bytes().all(|b| b.is_ascii_digit())
    }));
}

#[test]
fn extra_path_rebuilds_process_env_only() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    s.use_process_env();
    let home = TestRepo::empty();
    let global = home.root.join("gitconfig");
    std::fs::write(&global, b"[user]\n\tname = F\n\temail = f@example.invalid\n").unwrap();
    let before = s.current_user_env().unwrap();
    assert!(!before.var("PATH").unwrap().to_str().unwrap().contains("/opt/treering-test/bin"));
    let mut changes = serde_json::Map::new();
    changes.insert("git.extraPath".into(), serde_json::json!(["/opt/treering-test/bin"]));
    s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    let after = s.current_user_env().unwrap();
    assert!(after.var("PATH").unwrap().to_str().unwrap().contains("/opt/treering-test/bin"));

    let fixed_dir = TestRepo::empty().root.clone();
    let fixed = bind(&fixed_dir);
    fixed.set_user_env(UserEnv::for_test(&home.root, &global, &git_binary()));
    let fixed_before = fixed.current_user_env().unwrap();
    for path in ["/opt/treering-test/bin", "/opt/treering-test-other/bin"] {
        let mut changes = serde_json::Map::new();
        changes.insert("git.extraPath".into(), serde_json::json!([path]));
        fixed.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
        assert_eq!(fixed.current_user_env().unwrap(), fixed_before, "Fixed source must ignore {path}");
    }
}

#[test]
fn clock_handle_follows_set_clock() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let handle = s.clock_handle();
    let fixed: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(move || UNIX_EPOCH + std::time::Duration::from_secs(1000));
    s.set_clock(fixed);
    assert_eq!(handle(), UNIX_EPOCH + std::time::Duration::from_secs(1000));
}

#[test]
fn about_before_and_after_bootstrap() {
    let s = service();
    // `platform` is the fixed documented macOS arm64 release label, not the CI
    // host; Linux is only a compile/test platform, not a supported release.
    let platform = "macOS arm64";
    let before = s.get_about(AboutRequest { request_id: "about".into() }).unwrap();
    assert_eq!(before.app_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(before.platform, platform);
    assert!(before.git_version.is_none());
    assert!(before.display_git_path.is_none());

    let boot = s.bootstrap().unwrap();
    assert_eq!(boot.git, GitState::Ready);
    assert!(boot.git_version.is_some());
    assert!(boot.display_git_path.is_some());
    let after = s.get_about(AboutRequest { request_id: "about".into() }).unwrap();
    assert_eq!(after.app_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(after.platform, platform);
    assert_eq!(after.git_version, boot.git_version);
    assert_eq!(after.display_git_path, boot.display_git_path);
}

#[test]
fn bind_creates_missing_data_dir() {
    let base = TestRepo::empty().root.clone();
    let dir = base.join("a").join("b");
    let s = service();
    s.bind_data_dir(dir.clone()).unwrap();
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(result.values.len(), 77);
    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::json!(false));
    s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    assert!(dir.join("settings.json").exists());
    assert_eq!(s.bind_data_dir(dir.clone()).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn update_fails_before_commit_when_directory_cannot_be_opened() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::json!(false));
    s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    let path = dir.join("settings.json");
    let before_file = std::fs::read(&path).unwrap();
    let before = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let mut changes = serde_json::Map::new();
    changes.insert("graph.style".into(), serde_json::json!("angular"));
    let error = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap_err();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&path).unwrap(), before_file, "a pre-commit failure must leave the file alone");
    let after = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert_eq!(after.values["graph.style"], before.values["graph.style"]);
    assert_eq!(after.explicit, before.explicit);
}

#[test]
fn failed_update_keeps_warnings_and_success_clears_them() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("settings.json"), br#"{"version":1,"settings":{"old.key":1},"uiState":null}"#).unwrap();
    let s = bind(&dir);
    let loaded = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert!(loaded.warnings.iter().any(|w| w.code == "unknownSetting"));

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::json!(false));
    let error = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap_err();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    let failed = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert!(failed.warnings.iter().any(|w| w.code == "unknownSetting"), "a failed update must keep warnings");
    assert_eq!(failed.values["markdown"], true);

    let mut changes = serde_json::Map::new();
    changes.insert("markdown".into(), serde_json::json!(false));
    let updated = s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
    assert!(updated.warnings.is_empty(), "a successful update must clear previous warnings");
    let after = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    assert!(after.warnings.is_empty());
    assert_eq!(after.values["markdown"], false);
}

#[test]
fn concurrent_updates_keep_file_and_memory_equal() {
    let dir = TestRepo::empty().root.clone();
    let s = Arc::new(bind(&dir));
    let mut workers = Vec::new();
    for (first, second) in [(false, "angular"), (true, "rounded")] {
        let s = s.clone();
        workers.push(std::thread::spawn(move || {
            for _ in 0..50 {
                let mut changes = serde_json::Map::new();
                changes.insert("markdown".into(), serde_json::json!(first));
                changes.insert("graph.style".into(), serde_json::json!(second));
                s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
            }
        }));
    }
    for w in workers { w.join().unwrap(); }
    let result = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap();
    let file: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("settings.json")).unwrap()).unwrap();
    let file_settings = file["settings"].as_object().unwrap();
    let mut file_explicit: Vec<_> = file_settings.keys().cloned().collect();
    file_explicit.sort();
    assert_eq!(result.explicit, file_explicit);
    assert_eq!(file_settings.len(), 2);
    assert_eq!(file_settings["markdown"], result.values["markdown"]);
    assert_eq!(file_settings["graph.style"], result.values["graph.style"]);
    let angular = file_settings["markdown"] == false && file_settings["graph.style"] == "angular";
    let rounded = file_settings["markdown"] == true && file_settings["graph.style"] == "rounded";
    assert!(angular || rounded, "file must hold one complete update: {file_settings:?}");
    assert_eq!(result.values["markdown"], file_settings["markdown"]);
    assert_eq!(result.values["graph.style"], file_settings["graph.style"]);
}

fn bind_settings(f: &ActionFixture) {
    let dir = TestRepo::empty().root.clone();
    f.service.bind_data_dir(dir).unwrap();
}

fn set_settings(f: &ActionFixture, changes: &[(&str, serde_json::Value)]) {
    let changes = changes.iter().map(|(key, value)| ((*key).to_owned(), value.clone())).collect();
    f.service.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
}

/// Real SSH signing identity: a locally generated key plus the repository-local
/// `gpg.format`/`user.signingkey` pairs. It never reads the developer's config.
fn configure_ssh_signing(t: &TestRepo, home: &TestRepo) -> PathBuf {
    let key = home.root.join("signkey");
    let status = std::process::Command::new("/usr/bin/ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", ""])
        .arg("-f")
        .arg(&key)
        .status()
        .unwrap();
    assert!(status.success(), "fixture ssh-keygen must succeed");
    let public = key.with_extension("pub");
    assert!(public.is_file(), "ssh-keygen must write the public key");
    t.git(&["config", "gpg.format", "ssh"]);
    t.git(&["config", "user.signingkey", public.to_str().unwrap()]);
    key
}

fn commit_message(raw: &[u8]) -> &[u8] {
    let end = raw.windows(2).position(|w| w == b"\n\n").expect("commit header terminator");
    &raw[end + 2..]
}

fn raw_head(t: &TestRepo) -> Vec<u8> {
    t.git_bytes(&[OsString::from("cat-file"), OsString::from("commit"), OsString::from("HEAD")])
}

fn diverged_repo() -> TestRepo {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    t.git(&["branch", "base"]);
    t.git(&["checkout", "-b", "feature"]);
    t.write(b"f", b"feature\n"); t.commit("feature");
    t.git(&["switch", "-q", "master"]);
    t.write(b"m", b"master\n"); t.commit("master");
    t
}

#[test]
fn sign_commits_setting_signs_merge() {
    let t = diverged_repo();
    let mut f = ActionFixture::open(&t);
    configure_ssh_signing(&t, &f.home);
    bind_settings(&f);
    set_settings(&f, &[("repository.sign.commits", serde_json::json!(true))]);

    let target = ActionTarget::Ref { ref_id: f.ref_id("feature", RefType::Head) };
    let signed = f.run(Action::Merge { target, no_fast_forward: true, squash: false, no_commit: false }).unwrap();
    assert_eq!(signed.status, ActionStatus::Succeeded);
    let raw = raw_head(&t);
    assert!(raw.windows(b"gpgsig ".len()).any(|w| w == b"gpgsig "), "a signed merge must include a gpgsig header");

    t.git(&["checkout", "-q", "-b", "extra", "feature"]);
    t.write(b"e", b"extra\n");
    t.commit("extra");
    t.git(&["switch", "-q", "master"]);
    f.refresh();
    set_settings(&f, &[("repository.sign.commits", serde_json::json!(false))]);
    let target = ActionTarget::Ref { ref_id: f.ref_id("extra", RefType::Head) };
    let unsigned = f.run(Action::Merge { target, no_fast_forward: true, squash: false, no_commit: false }).unwrap();
    assert_eq!(unsigned.status, ActionStatus::Succeeded);
    let raw = raw_head(&t);
    assert!(!raw.windows(b"gpgsig ".len()).any(|w| w == b"gpgsig "), "signing off must not add a gpgsig header");

    // The setting being off must not override Git's own `commit.gpgSign`.
    t.git(&["config", "commit.gpgSign", "true"]);
    t.git(&["checkout", "-q", "-b", "extra2", "extra"]);
    t.write(b"e2", b"extra2\n");
    t.commit("extra2");
    t.git(&["switch", "-q", "master"]);
    f.refresh();
    let target = ActionTarget::Ref { ref_id: f.ref_id("extra2", RefType::Head) };
    let git_signed = f.run(Action::Merge { target, no_fast_forward: true, squash: false, no_commit: false }).unwrap();
    assert_eq!(git_signed.status, ActionStatus::Succeeded);
    let raw = raw_head(&t);
    assert!(raw.windows(b"gpgsig ".len()).any(|w| w == b"gpgsig "), "sign_commits=false must not override commit.gpgSign");
}

#[test]
fn sign_tags_setting_signs_annotated_tag() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n"); t.commit("root");
    let f = ActionFixture::open(&t);
    configure_ssh_signing(&t, &f.home);
    bind_settings(&f);
    set_settings(&f, &[("repository.sign.tags", serde_json::json!(true))]);

    let result = f.run(Action::AddTag {
        name: "v1".into(),
        target_oid: t.oid("HEAD"),
        tag_type: TagType::Annotated,
        message: "release".into(),
        force: false,
        push_to_remote: None,
        skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    let tag_oid = t.oid("refs/tags/v1");
    let raw = t.git_bytes(&[OsString::from("cat-file"), OsString::from("tag"), OsString::from(tag_oid)]);
    assert!(
        raw.windows(b"-----BEGIN SSH SIGNATURE-----".len()).any(|w| w == b"-----BEGIN SSH SIGNATURE-----"),
        "a signed tag must carry an SSH signature block"
    );

    // The setting being off must not override Git's own `tag.gpgSign`.
    set_settings(&f, &[("repository.sign.tags", serde_json::json!(false))]);
    t.git(&["config", "tag.gpgSign", "true"]);
    let result = f.run(Action::AddTag {
        name: "v2".into(),
        target_oid: t.oid("HEAD"),
        tag_type: TagType::Annotated,
        message: "release 2".into(),
        force: false,
        push_to_remote: None,
        skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    let tag_oid = t.oid("refs/tags/v2");
    let raw = t.git_bytes(&[OsString::from("cat-file"), OsString::from("tag"), OsString::from(tag_oid)]);
    assert!(
        raw.windows(b"-----BEGIN SSH SIGNATURE-----".len()).any(|w| w == b"-----BEGIN SSH SIGNATURE-----"),
        "sign_tags=false must not override tag.gpgSign"
    );
}

#[test]
fn squash_format_from_settings() {
    let t = diverged_repo();
    let saved = t.root.join("squash-msg.saved");
    t.executable(
        b".git/hooks/pre-commit",
        format!(
            "#!/bin/sh\nif [ -f .git/SQUASH_MSG ]; then cp .git/SQUASH_MSG '{}'; fi\nexit 0\n",
            saved.display()
        ).as_bytes(),
    );
    let mut f = ActionFixture::open(&t);
    bind_settings(&f);
    set_settings(&f, &[("dialog.merge.squashMessageFormat", serde_json::json!("Git SQUASH_MSG"))]);

    let target = ActionTarget::Ref { ref_id: f.ref_id("feature", RefType::Head) };
    let result = f.run(Action::Merge { target, no_fast_forward: false, squash: true, no_commit: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 2);
    assert_eq!(result.steps[1].step, StepKind::CommitSquash);
    let expected = std::fs::read(&saved).expect("pre-commit hook must capture SQUASH_MSG before Git removes it");
    assert!(!expected.is_empty());
    let raw = raw_head(&t);
    assert_eq!(commit_message(&raw), expected.as_slice());

    t.git(&["checkout", "-q", "-b", "extra", "feature"]);
    t.write(b"e", b"extra\n");
    t.commit("extra");
    t.git(&["switch", "-q", "master"]);
    f.refresh();
    set_settings(&f, &[("dialog.merge.squashMessageFormat", serde_json::json!("Default"))]);
    let target = ActionTarget::Ref { ref_id: f.ref_id("extra", RefType::Head) };
    let result = f.run(Action::Merge { target, no_fast_forward: false, squash: true, no_commit: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(t.git(&["log", "-1", "--format=%s"]), "Merge branch 'extra'");
}