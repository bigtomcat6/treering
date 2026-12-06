mod common;
use common::{TestRepo, TestService};
use treering_core::{
    git::{DiscoveryEnv, Runner},
    service::Service,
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

fn get(s: &Service) -> SettingsResult {
    s.get_settings(GetSettingsRequest { request_id: "g".into() }).unwrap()
}

fn update(s: &Service, patch: PreferencesPatch) -> Result<SettingsResult, AppError> {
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
fn browse_preferences_are_readable_but_cannot_be_saved() {
    let temp = TestRepo::empty();
    let writer = bind(&temp.root);
    update(&writer, patch_timeline(Some(CommitOrder::Topo), None, None)).unwrap();
    let path = temp.root.join("preferences-v1.json");
    let before = std::fs::read(&path).unwrap();
    let browse = Service::new(Runner::new(), env());
    browse.bind_data_dir_read_only(temp.root.clone()).unwrap();
    assert_eq!(get(&browse).preferences.timeline.commit_order, CommitOrder::Topo);
    let result = update(&browse, patch_timeline(Some(CommitOrder::Date), None, None));
    assert_eq!(std::fs::read(&path).unwrap(), before, "browsing must not change preferences");
    assert_eq!(result.unwrap_err().code, ErrorCode::PermissionDenied);
    assert_eq!(get(&browse).preferences.timeline.commit_order, CommitOrder::Topo);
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
        br#"{"version":1,"paging":{"initialCount":1,"initialCount":2}}"#,
        br#"{"version":1,"paging":{"moreCount":1,"moreCount":2}}"#,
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
    // The label names the compile target, not the CI host: release builds are
    // macOS arm64 and hosted Linux CI reports its actual Linux target.
    let platform = expected_platform_label();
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

/// The intentional public label for this build target. A hard-coded macOS
/// label must fail on every non-macOS target.
fn expected_platform_label() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "macOS arm64",
        ("macos", "x86_64") => "macOS x86_64",
        ("linux", "x86_64") => "Linux x86_64",
        ("linux", "aarch64") => "Linux arm64",
        (os, arch) => panic!("About has no documented platform label for {os} {arch}"),
    }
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

fn patch_graph(
    show_stashes: Option<bool>, show_uncommitted: Option<bool>, show_untracked: Option<bool>,
    show_remote_heads: Option<bool>, include_reflogs: Option<bool>, use_mailmap: Option<bool>,
    show_tag_only_commits: Option<bool>,
) -> PreferencesPatch {
    PreferencesPatch {
        graph: Some(GraphPatch {
            show_stashes, show_uncommitted, show_untracked, show_remote_heads,
            include_reflogs, use_mailmap, show_tag_only_commits,
        }),
        ..PreferencesPatch::default()
    }
}

fn patch_paging(initial_count: Option<usize>, more_count: Option<usize>, auto_load: Option<bool>) -> PreferencesPatch {
    PreferencesPatch {
        paging: Some(PagingPatch { initial_count, more_count, auto_load }),
        ..PreferencesPatch::default()
    }
}

fn patch_details(file_view: Option<FileView>, compact_folders: Option<bool>) -> PreferencesPatch {
    PreferencesPatch {
        details: Some(DetailsPatch { file_view, compact_folders }),
        ..PreferencesPatch::default()
    }
}

fn patch_rows_mute(mute_merge_commits: Option<bool>, mute_non_ancestors: Option<bool>) -> PreferencesPatch {
    PreferencesPatch {
        rows: Some(RowsPatch { mute_merge_commits, mute_non_ancestors, ..RowsPatch::default() }),
        ..PreferencesPatch::default()
    }
}

#[test]
fn new_groups_load_as_document_defaults_on_fresh_environment() {
    const PROBE: &str = "TREERING_SETTINGS_FRESH_ENV_PROBE";
    if std::env::var_os(PROBE).is_none() {
        // HOME is process-global, so the empty home and empty data directory
        // must be created in a child process rather than mutated here.
        let home = TestRepo::empty();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "new_groups_load_as_document_defaults_on_fresh_environment",
                "--nocapture",
            ])
            .env(PROBE, "1")
            .env("HOME", &home.root)
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CONFIG_HOME")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated fresh-environment probe failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "isolated fresh-environment probe did not run exactly one test:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        return;
    }

    // Child process: HOME is empty and this data directory is separate and empty.
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let p = &get(&s).preferences;
    assert!(p.graph.show_stashes);
    assert!(p.graph.show_uncommitted);
    assert!(p.graph.show_untracked);
    assert!(p.graph.show_remote_heads);
    assert!(!p.graph.include_reflogs);
    assert!(!p.graph.use_mailmap);
    assert!(p.graph.show_tag_only_commits);
    assert_eq!(p.paging.initial_count, 2_000);
    assert_eq!(p.paging.more_count, 2_000);
    assert!(p.paging.auto_load);
    assert_eq!(p.details.file_view, FileView::Tree);
    assert!(p.details.compact_folders);
    assert!(!p.rows.mute_merge_commits);
    assert!(!p.rows.mute_non_ancestors);
    assert!(get(&s).warnings.is_empty());
    assert!(!dir.join("preferences-v1.json").exists(), "opening defaults must not write");
}

#[test]
fn old_file_without_new_groups_loads_defaults_and_warns_nothing() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let old = br##"{"version":1,"timeline":{"commitOrder":"topo"},"rows":{"showAuthor":false},"search":{"findShortcut":"F"},"discovery":{"scanDepth":3}}"##;
    std::fs::write(dir.join("preferences-v1.json"), old).unwrap();
    let s = bind(&dir);
    let p = &get(&s).preferences;
    assert_eq!(p.timeline.commit_order, CommitOrder::Topo);
    assert!(!p.rows.show_author);
    assert!(p.graph.show_stashes);
    assert_eq!(p.paging.initial_count, 2_000);
    assert_eq!(p.details.file_view, FileView::Tree);
    assert!(get(&s).warnings.is_empty(), "an old file without new groups is valid");
}

#[test]
fn invalid_new_group_field_falls_back_warns_and_refuses_overwrite() {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("preferences-v1.json");
    let bytes = br#"{"version":1,"graph":{"showStashes":"no"}}"#;
    std::fs::write(&path, bytes).unwrap();
    let s = bind(&dir);
    let result = get(&s);
    assert_eq!(result.preferences, Preferences::default(), "invalid new group falls back to defaults");
    assert!(result.warnings.iter().any(|warning| warning.code == "invalidPreferences"), "{:?}", result.warnings);
    let error = update(&s, patch_graph(Some(true), None, None, None, None, None, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert!(error.message.contains("拒绝覆盖"), "{error:?}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "invalid document must never be overwritten");
}

#[test]
fn paging_initial_count_out_of_range_is_rejected_before_any_write() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let path = dir.join("preferences-v1.json");
    let error = update(&s, patch_paging(Some(0), None, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("paging.initialCount"), "{error:?}");
    let error = update(&s, patch_paging(Some(100_001), None, None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("paging.initialCount"), "{error:?}");
    assert!(!path.exists(), "a rejected paging update must not write");
    update(&s, patch_paging(Some(1), None, None)).unwrap();
    update(&s, patch_paging(Some(100_000), None, None)).unwrap();
    assert_eq!(get(&s).preferences.paging.initial_count, 100_000);
}

#[test]
fn paging_more_count_out_of_range_is_rejected_before_any_write() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let path = dir.join("preferences-v1.json");
    let error = update(&s, patch_paging(None, Some(0), None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("paging.moreCount"), "{error:?}");
    let error = update(&s, patch_paging(None, Some(5_001), None)).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert!(error.message.contains("paging.moreCount"), "{error:?}");
    assert!(!path.exists(), "a rejected paging update must not write");
    update(&s, patch_paging(None, Some(1), None)).unwrap();
    update(&s, patch_paging(None, Some(5_000), None)).unwrap();
    assert_eq!(get(&s).preferences.paging.more_count, 5_000);
}

#[test]
fn out_of_range_paging_initial_count_on_disk_names_the_field() {
    assert_paging_on_disk_detail("initialCount", 100_001, "paging.initialCount");
}

#[test]
fn negative_paging_initial_count_on_disk_names_the_field() {
    assert_paging_on_disk_detail("initialCount", -1, "paging.initialCount");
}

#[test]
fn negative_paging_more_count_on_disk_names_the_field() {
    assert_paging_on_disk_detail("moreCount", -1, "paging.moreCount");
}

#[test]
fn oversized_paging_initial_count_on_disk_names_the_field() {
    for value in [9_223_372_036_854_775_808, 18_446_744_073_709_551_616] {
        assert_paging_on_disk_detail("initialCount", value, "paging.initialCount");
    }
}

#[test]
fn oversized_paging_more_count_on_disk_names_the_field() {
    for value in [9_223_372_036_854_775_808, 18_446_744_073_709_551_616] {
        assert_paging_on_disk_detail("moreCount", value, "paging.moreCount");
    }
}

fn assert_paging_on_disk_detail(field: &str, value: i128, key: &str) {
    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("preferences-v1.json");
    let bytes = format!(r#"{{"version":1,"paging":{{"{field}":{value}}}}}"#).into_bytes();
    std::fs::write(&path, &bytes).unwrap();
    let s = bind(&dir);
    let result = get(&s);
    assert_eq!(result.preferences, Preferences::default());
    let warning = result
        .warnings
        .iter()
        .find(|warning| warning.code == "invalidPreferences")
        .unwrap_or_else(|| panic!("missing load warning: {:?}", result.warnings));
    assert!(warning.message.contains(key), "{key}={value}: {warning:?}");
    let error = update(&s, patch_paging(None, None, Some(false))).unwrap_err();
    assert_eq!(error.code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&path).unwrap(), bytes, "invalid values must not be overwritten");
}

#[test]
fn invalid_file_view_is_rejected_on_load_and_in_patches() {
    let decoded = serde_json::from_value::<UpdateSettingsRequest>(json!({
        "requestId": "u",
        "changes": {"details": {"fileView": "grid"}}
    }));
    assert!(decoded.is_err(), "only tree or list file views are accepted");

    let dir = TestRepo::empty().root.clone();
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("preferences-v1.json");
    let bytes = br#"{"version":1,"details":{"fileView":"grid"}}"#;
    std::fs::write(&path, bytes).unwrap();
    let s = bind(&dir);
    let result = get(&s);
    assert_eq!(result.preferences, Preferences::default());
    assert!(result.warnings.iter().any(|warning| warning.code == "invalidPreferences"), "{:?}", result.warnings);
    assert_eq!(update(&s, patch_details(Some(FileView::List), None)).unwrap_err().code, ErrorCode::StorageFailed);
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
}

#[test]
fn patch_merges_groups_and_preserves_untouched_fields() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    let first = update(&s, patch_graph(Some(false), None, None, None, Some(true), None, None)).unwrap();
    assert!(!first.preferences.graph.show_stashes);
    assert!(first.preferences.graph.include_reflogs);
    let second = update(&s, patch_paging(None, Some(100), Some(false))).unwrap();
    assert_eq!(second.preferences.paging.more_count, 100);
    assert!(!second.preferences.paging.auto_load);
    assert!(!second.preferences.graph.show_stashes, "the earlier graph patch survives");
    assert!(second.preferences.graph.include_reflogs, "the earlier graph patch survives");
    assert_eq!(second.preferences.timeline.commit_order, CommitOrder::Date);
    let muted = update(&s, patch_rows_mute(Some(true), Some(false))).unwrap();
    assert!(muted.preferences.rows.mute_merge_commits);
    assert!(!muted.preferences.rows.mute_non_ancestors);
}

#[test]
fn new_groups_round_trip_through_file_and_reopen() {
    let dir = TestRepo::empty().root.clone();
    let s = bind(&dir);
    update(&s, patch_graph(Some(false), Some(false), None, None, None, None, None)).unwrap();
    update(&s, patch_paging(Some(500), None, Some(false))).unwrap();
    update(&s, patch_details(Some(FileView::List), None)).unwrap();
    update(&s, patch_rows_mute(Some(true), Some(false))).unwrap();
    let result = get(&s);
    let file: Value = serde_json::from_slice(&std::fs::read(dir.join("preferences-v1.json")).unwrap()).unwrap();
    assert_eq!(file["version"], 1);
    assert_eq!(file["graph"]["showStashes"], false);
    assert_eq!(file["graph"]["showUncommitted"], false);
    assert_eq!(file["graph"]["showUntracked"], true);
    assert_eq!(file["graph"]["showRemoteHeads"], true);
    assert_eq!(file["graph"]["includeReflogs"], false);
    assert_eq!(file["graph"]["useMailmap"], false);
    assert_eq!(file["graph"]["showTagOnlyCommits"], true);
    assert_eq!(file["paging"]["initialCount"], 500);
    assert_eq!(file["paging"]["moreCount"], 2_000);
    assert_eq!(file["paging"]["autoLoad"], false);
    assert_eq!(file["details"]["fileView"], "list");
    assert_eq!(file["details"]["compactFolders"], true);
    assert_eq!(file["rows"]["muteMergeCommits"], true);
    assert_eq!(file["rows"]["muteNonAncestors"], false);
    let reopened = bind(&dir);
    assert_eq!(get(&reopened).preferences, result.preferences, "reopening restores every group");
}

#[test]
fn unknown_field_in_new_group_is_rejected_by_typed_patch() {
    let decoded = serde_json::from_value::<UpdateSettingsRequest>(json!({
        "requestId": "u",
        "changes": {"graph": {"showStashes": true, "unknownField": 1}}
    }));
    assert!(decoded.is_err(), "unknown preference fields are rejected");
    let decoded = serde_json::from_value::<UpdateSettingsRequest>(json!({
        "requestId": "u",
        "changes": {"paging": {"initialCount": 2000, "bogus": true}}
    }));
    assert!(decoded.is_err(), "unknown preference fields are rejected");
}

#[test]
fn preferences_graph_options_maps_groups_correctly() {
    let mut prefs = Preferences::default();
    prefs.timeline.commit_order = CommitOrder::Topo;
    prefs.graph.show_stashes = false;
    prefs.graph.show_uncommitted = false;
    prefs.graph.show_untracked = false;
    prefs.graph.show_remote_heads = false;
    prefs.graph.include_reflogs = true;
    prefs.graph.use_mailmap = true;
    prefs.graph.show_tag_only_commits = false;
    prefs.rows.first_parent_only = true;
    prefs.rows.show_remote_branches = false;
    prefs.rows.show_tags = false;
    let options = prefs.graph_options();
    assert_eq!(options.order, GraphOrder::Topo);
    assert!(options.first_parent);
    assert!(options.include_reflogs);
    assert!(!options.show_remote_branches);
    assert!(!options.show_remote_heads);
    assert!(!options.show_tags);
    assert!(!options.show_commits_only_referenced_by_tags);
    assert!(!options.show_stashes);
    assert!(!options.show_uncommitted);
    assert!(!options.show_untracked);
    assert!(options.use_mailmap);
    assert_eq!(options.timestamp_source, TimestampSource::Author);
    assert!(options.hidden_remotes.is_empty());
}
