mod common;
use common::{TestRepo, TestService};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    types::*,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn env() -> DiscoveryEnv { DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] } }

fn service() -> TestService { TestService::new(Runner::new(), env()) }

fn bind(dir: &std::path::Path) -> TestService {
    let s = service();
    s.bind_data_dir(dir.to_owned()).unwrap();
    s
}

fn get(s: &TestService) -> SettingsResult {
    s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap()
}

fn update(s: &TestService, patch: PreferencesPatch) -> Result<SettingsResult, AppError> {
    s.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes: patch })
}

fn patch_timeline(commit_order: Option<CommitOrder>, timestamp_source: Option<TimestampSource>, date_display: Option<DateDisplay>) -> PreferencesPatch {
    PreferencesPatch {
        timeline: Some(TimelinePatch {
            commit_order,
            timestamp_source,
            date_display,
        }),
        ..PreferencesPatch::default()
    }
}

#[test]
fn not_bound_is_not_configured() {
    let s = service();
    let get = s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap_err();
    assert_eq!(get.code, ErrorCode::NotConfigured);
    let update = s.update_settings(UpdateSettingsRequest {
        request_id: "u".into(),
        changes: PreferencesPatch::default(),
    }).unwrap_err();
    assert_eq!(update.code, ErrorCode::NotConfigured);
    assert_eq!(s.data_dir().unwrap_err().code, ErrorCode::NotConfigured);
}

#[test]
fn native_defaults_are_the_day_to_day_preferences_and_do_not_write() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let result = get(&s);
    let p = &result.preferences;
    assert_eq!(p.timeline.commit_order, CommitOrder::Date);
    assert_eq!(p.timeline.timestamp_source, TimestampSource::Author);
    assert_eq!(p.timeline.date_display, DateDisplay::UtcDay, "the visible date defaults to the UTC calendar day");
    assert!(p.rows.show_author);
    assert!(p.rows.show_date);
    assert!(p.rows.show_remote_branches);
    assert!(p.rows.show_tags);
    assert!(!p.rows.first_parent_only);
    assert_eq!(p.search.find_shortcut, "F");
    assert!(!p.search.case_sensitive);
    assert!(!p.search.regex);
    assert_eq!(p.discovery.scan_depth, 3);
    assert!(result.warnings.is_empty());
    assert!(!dir.join("preferences-v1.json").exists(), "opening the defaults must not write");
    assert!(!dir.join("settings.json").exists(), "the legacy settings file is never created");
}

#[test]
fn sparse_updates_preserve_untouched_fields_and_persist_native_file() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let mut patch = patch_timeline(Some(CommitOrder::Topo), None, None);
    patch.search = Some(SearchPatch { case_sensitive: Some(true), ..SearchPatch::default() });
    let result = update(&s, patch).unwrap();
    let p = &result.preferences;
    assert_eq!(p.timeline.commit_order, CommitOrder::Topo);
    assert_eq!(p.timeline.timestamp_source, TimestampSource::Author, "an omitted field keeps its value");
    assert_eq!(p.timeline.date_display, DateDisplay::UtcDay);
    assert!(p.rows.show_author);
    assert_eq!(p.search.find_shortcut, "F");
    assert!(p.search.case_sensitive);
    assert!(!p.search.regex);
    assert_eq!(p.discovery.scan_depth, 3);

    let file: Value = serde_json::from_slice(&std::fs::read(dir.join("preferences-v1.json")).unwrap()).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["timeline"]["commitOrder"], "topo");
    assert_eq!(file["timeline"]["timestampSource"], "author");
    assert_eq!(file["timeline"]["dateDisplay"], "utcDay");
    assert_eq!(file["search"]["caseSensitive"], true);
    assert_eq!(file["discovery"]["scanDepth"], 3);
    assert!(!dir.join("settings.json").exists());

    let reopened = bind(&dir);
    assert_eq!(get(&reopened).preferences, result.preferences);
    let before = std::fs::read(dir.join("preferences-v1.json")).unwrap();
    let _ = get(&s);
    assert_eq!(std::fs::read(dir.join("preferences-v1.json")).unwrap(), before, "reading must not rewrite preferences");
}

#[test]
fn invalid_updates_are_rejected_before_any_mutation() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let path = dir.join("preferences-v1.json");

    let mut patch = PreferencesPatch {
        discovery: Some(DiscoveryPatch { scan_depth: Some(17) }),
        ..PreferencesPatch::default()
    };
    let error = update(&s, patch).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("discovery.scanDepth"), "{error:?}");
    assert!(!path.exists(), "an invalid depth must not write");

    patch = PreferencesPatch {
        search: Some(SearchPatch { find_shortcut: Some("AB".into()), ..SearchPatch::default() }),
        ..PreferencesPatch::default()
    };
    let error = update(&s, patch).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("search.findShortcut"), "{error:?}");
    assert!(!path.exists(), "an invalid shortcut must not write");

    let valid = update(&s, patch_timeline(Some(CommitOrder::AuthorDate), None, None)).unwrap();
    assert_eq!(valid.preferences.timeline.commit_order, CommitOrder::AuthorDate);
    let before = std::fs::read(&path).unwrap();

    let mut invalid = patch_timeline(None, None, None);
    invalid.discovery = Some(DiscoveryPatch { scan_depth: Some(99) });
    let error = update(&s, invalid).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(std::fs::read(&path).unwrap(), before, "a rejected update keeps the file byte-identical");
    assert_eq!(get(&s).preferences.timeline.commit_order, CommitOrder::AuthorDate);

    let decoded = serde_json::from_value::<UpdateSettingsRequest>(json!({
        "requestId": "u",
        "changes": {"timeline": {"dateDisplay": "localZone"}}
    }));
    assert!(decoded.is_err(), "unknown date displays are rejected by the typed patch");
    let decoded = serde_json::from_value::<UpdateSettingsRequest>(json!({
        "requestId": "u",
        "changes": {"timeline": {"extra": true}}
    }));
    assert!(decoded.is_err(), "unknown preference fields are rejected");
}

#[test]
fn old_settings_bytes_are_never_opened_or_rewritten() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let old = br##"{"version":1,"legacy":{"opaque":"bytes"},"uiState":null}"##;
    std::fs::write(dir.join("settings.json"), old).unwrap();
    let before = std::fs::read(dir.join("settings.json")).unwrap();

    let s = bind(&dir);
    assert_eq!(get(&s).preferences, Preferences::default());
    update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap();
    assert_eq!(std::fs::read(dir.join("settings.json")).unwrap(), before, "valid legacy bytes must stay unchanged");
    let names: Vec<String> = std::fs::read_dir(&dir).unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|name| name == "preferences-v1.json"));
    assert!(!names.iter().any(|name| name.starts_with("settings.json.corrupt-")), "{names:?}");

    let malformed = TestRepo::empty().root.clone();
    std::fs::create_dir(&malformed).unwrap();
    std::fs::write(malformed.join("settings.json"), b"{").unwrap();
    let malformed_before = std::fs::read(malformed.join("settings.json")).unwrap();
    let m = bind(&malformed);
    let result = get(&m);
    assert_eq!(result.preferences, Preferences::default());
    assert!(result.warnings.is_empty(), "the untouched legacy file produces no warning");
    assert_eq!(std::fs::read(malformed.join("settings.json")).unwrap(), malformed_before, "malformed legacy bytes must stay unchanged");
    assert!(!malformed.join("preferences-v1.json").exists());
}

#[test]
fn malformed_native_preferences_warn_and_are_left_untouched() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("preferences-v1.json");
    let bytes = br#"{"version":1,"timeline":{"commitOrder":"sideways"}}"#;
    std::fs::write(&path, bytes).unwrap();
    let s = bind(&dir);
    let result = get(&s);
    assert_eq!(result.preferences, Preferences::default(), "invalid native values fall back to defaults");
    assert!(result.warnings.iter().any(|warning| warning.code == "invalidPreferences"), "{:?}", result.warnings);
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "reading must not quarantine or rewrite malformed preferences");

    let error = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "an invalid document must never be overwritten");
    assert_eq!(get(&s).preferences, Preferences::default());
}

#[test]
fn invalid_native_document_is_preserved_and_never_overwritten() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("preferences-v1.json");
    let mixed = br#"{"version":1,"rows":{"showAuthor":false},"search":{"findShortcut":"BAD"}}"#;
    std::fs::write(&path, mixed).unwrap();

    let s = bind(&dir);
    let read = get(&s);
    assert_eq!(read.preferences, Preferences::default(), "an invalid document falls back for reading");
    assert!(read.warnings.iter().any(|warning| warning.code == "invalidPreferences"));

    let error = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert!(error.message.contains("拒绝覆盖"), "{error:?}");
    assert_eq!(std::fs::read(&path).unwrap(), mixed, "the invalid document bytes must be preserved");
    let after = get(&s);
    assert_eq!(after.preferences, read.preferences, "a refused save must not change the live model");
    assert!(after.warnings.iter().any(|warning| warning.code == "invalidPreferences"), "a refused save keeps the load warning");
    let names: Vec<String> = std::fs::read_dir(&dir).unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!names.iter().any(|name| name.contains(".corrupt-")), "{names:?}");

    let malformed = TestRepo::empty().root.clone();
    std::fs::create_dir(&malformed).unwrap();
    let malformed_path = malformed.join("preferences-v1.json");
    let malformed_bytes = b"{\"version\":1,";
    std::fs::write(&malformed_path, malformed_bytes).unwrap();
    let m = bind(&malformed);
    let read = get(&m);
    assert_eq!(read.preferences, Preferences::default());
    assert!(read.warnings.iter().any(|warning| warning.code == "invalidPreferences"));
    assert_eq!(update(&m, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap_err().code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&malformed_path).unwrap(), malformed_bytes, "malformed bytes must not be quarantined or replaced");
    assert_eq!(get(&m).preferences, read.preferences);
}

#[test]
fn duplicate_native_fields_are_rejected_without_overwriting() {
    for bytes in [
        br#"{"version":2,"version":1}"#.as_slice(),
        br#"{"version":1,"rows":{"showTags":null},"rows":{"showTags":true}}"#,
        br#"{"version":1,"timeline":{"commitOrder":"sideways","commitOrder":"topo"}}"#,
        br#"{"version":1,"rows":{"showAuthor":null,"showAuthor":false}}"#,
        br#"{"version":1,"search":{"findShortcut":"BAD","findShortcut":"A"}}"#,
        br#"{"version":1,"discovery":{"scanDepth":99,"scanDepth":4}}"#,
    ] {
        let dir = TestRepo::empty();
        std::fs::create_dir_all(&dir.root).unwrap();
        let path = dir.root.join("preferences-v1.json");
        std::fs::write(&path, bytes).unwrap();
        let s = bind(&dir.root);
        let read = get(&s);

        let saved = update(&s, patch_timeline(None, Some(TimestampSource::Commit), None));
        assert_eq!(std::fs::read(&path).unwrap(), bytes, "must not overwrite duplicate keys: {}", String::from_utf8_lossy(bytes));
        assert_eq!(saved.unwrap_err().code, ErrorCode::StorageFailed);
        assert_eq!(read.preferences, Preferences::default());
        assert!(read.warnings.iter().any(|warning| warning.code == "invalidPreferences"));
        assert_eq!(get(&s), read);
        assert_eq!(std::fs::read_dir(&dir.root).unwrap().count(), 1, "no quarantine or temp file");
    }
}

#[test]
fn malformed_external_replacement_is_not_overwritten() {
    let dir = TestRepo::empty();
    std::fs::create_dir_all(&dir.root).unwrap();
    let path = dir.root.join("preferences-v1.json");
    std::fs::write(&path, br#"{"version":1,"rows":{"showAuthor":false}}"#).unwrap();
    let s = bind(&dir.root);
    let loaded = get(&s);
    assert!(!loaded.preferences.rows.show_author);

    let malformed = b"{\"version\":1,";
    let replacement = dir.root.join("replacement");
    std::fs::write(&replacement, malformed).unwrap();
    std::fs::rename(replacement, &path).unwrap();

    let saved = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None));
    assert_eq!(std::fs::read(&path).unwrap(), malformed, "the malformed replacement must survive a save");
    assert_eq!(saved.unwrap_err().code, ErrorCode::StorageFailed);
    assert_eq!(get(&s), loaded, "a refused save keeps the loaded preferences and warnings");
    assert_eq!(std::fs::read_dir(&dir.root).unwrap().count(), 1, "no quarantine or temp file");
}

#[test]
fn save_requires_the_exact_loaded_bytes_or_continued_absence() {
    let original = br#"{"version":1}"#.as_slice();
    let reformatted = b"{ \"version\": 1 }\n".as_slice();
    for (loaded, external) in [(None, Some(original)), (Some(original), Some(reformatted)), (Some(original), None)] {
        let dir = TestRepo::empty();
        std::fs::create_dir_all(&dir.root).unwrap();
        let path = dir.root.join("preferences-v1.json");
        if let Some(loaded) = loaded {
            std::fs::write(&path, loaded).unwrap();
        }
        let s = bind(&dir.root);
        let read = get(&s);
        match external {
            Some(bytes) => std::fs::write(&path, bytes).unwrap(),
            None => std::fs::remove_file(&path).unwrap(),
        }

        let saved = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None));
        assert_eq!(saved.unwrap_err().code, ErrorCode::StorageFailed, "loaded={loaded:?}, external={external:?}");
        match external {
            Some(bytes) => assert_eq!(std::fs::read(&path).unwrap(), bytes),
            None => assert!(!path.exists()),
        }
        assert_eq!(get(&s), read);
    }
}

#[test]
fn dangling_destination_is_not_treated_as_absent() {
    let dir = TestRepo::empty();
    let s = bind(&dir.root);
    let loaded = get(&s);
    let path = dir.root.join("preferences-v1.json");
    let missing = dir.root.join("missing");
    std::os::unix::fs::symlink(&missing, &path).unwrap();

    let saved = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None));
    assert_eq!(saved.unwrap_err().code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read_link(&path).unwrap(), missing);
    assert_eq!(get(&s), loaded);
    assert_eq!(std::fs::read_dir(&dir.root).unwrap().count(), 1, "no quarantine or temp file");
}

#[test]
fn valid_native_document_can_still_be_updated() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("preferences-v1.json"), br#"{"version":1,"rows":{"showAuthor":false}}"#).unwrap();
    let s = bind(&dir);
    let read = get(&s);
    assert!(!read.preferences.rows.show_author);
    let saved = update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap();
    assert!(!saved.preferences.rows.show_author, "an unrelated save keeps a valid existing field");
    assert_eq!(saved.preferences.timeline.commit_order, CommitOrder::Topo);
}

#[test]
fn failed_save_before_commit_keeps_file_and_memory_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap();
    let path = dir.join("preferences-v1.json");
    let before_file = std::fs::read(&path).unwrap();
    let before = get(&s).preferences;

    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o300)).unwrap();
    let error = update(&s, patch_timeline(Some(CommitOrder::Date), Some(TimestampSource::Commit), None)).unwrap_err();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&path).unwrap(), before_file, "a pre-commit failure must leave the file alone");
    assert_eq!(get(&s).preferences, before, "a pre-commit failure must leave the live model alone");
}

#[test]
fn concurrent_updates_keep_file_and_memory_equal() {
    let dir = TestRepo::empty().root.clone();
    let s = Arc::new(bind(&dir));
    let mut workers = Vec::new();
    for (show_author, order) in [(false, CommitOrder::Topo), (true, CommitOrder::Date)] {
        let s = s.clone();
        workers.push(std::thread::spawn(move || {
            for _ in 0..50 {
                let patch = PreferencesPatch {
                    timeline: Some(TimelinePatch { commit_order: Some(order), ..TimelinePatch::default() }),
                    rows: Some(RowsPatch { show_author: Some(show_author), ..RowsPatch::default() }),
                    ..PreferencesPatch::default()
                };
                update(&s, patch).unwrap();
            }
        }));
    }
    for worker in workers { worker.join().unwrap(); }

    let result = get(&s);
    let file: Value = serde_json::from_slice(&std::fs::read(dir.join("preferences-v1.json")).unwrap()).unwrap();
    assert_eq!(file["rows"]["showAuthor"], result.preferences.rows.show_author);
    assert_eq!(file["timeline"]["commitOrder"], match result.preferences.timeline.commit_order {
        CommitOrder::Date => "date",
        CommitOrder::AuthorDate => "authorDate",
        CommitOrder::Topo => "topo",
    });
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
    assert_eq!(get(&s).preferences, Preferences::default());
    update(&s, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap();
    assert!(dir.join("preferences-v1.json").exists());
    assert_eq!(s.bind_data_dir(dir.clone()).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn bootstrap_has_no_derived_defaults_dto() {
    let s = service();
    let value = serde_json::to_value(s.bootstrap().unwrap()).unwrap();
    assert!(value.get("defaults").is_none(), "the dead bootstrap defaults DTO is removed");
}
