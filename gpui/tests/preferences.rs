//! Mounted coverage for the preferences panel and About.
//!
//! Most cases build the panel through the feature's injectable seam. One case
//! renders the real `WindowView` with the production registration, proving the
//! Cmd+, open/focus path, the typed About request and coexistence with the
//! existing actions overlay.
//!
//! Every test builds a fresh temporary HOME/data directory and no saved
//! preferences file. Run with DISPLAY and WAYLAND_DISPLAY unset.

#[path = "../src/features/preferences/mod.rs"]
mod preferences_feature;

mod app_state {
    pub use treering::app_state::*;
}
mod data {
    pub use treering::data::*;
}
mod widgets {
    pub use treering::widgets::*;
}
mod jobs {
    pub use treering::jobs::*;
}
mod session {
    pub use treering::session::*;
}

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use app_state::AppState;
use gpui::{
    AppContext, Context, Entity, IntoElement, Modifiers, MouseButton, Render, TestAppContext,
    VisualTestContext, Window, div, point, prelude::*, px,
};
use jobs::Jobs;
use preferences_feature::{
    AboutInfo, BoolField, ChoiceField, IntField, PreferencesPanel, SaveFn, Section, WriteOutcome,
    new_with_about, new_with_seams,
};
use session::{CoreSession, StorageMode};
use treering::graph::ROW_HEIGHT;
use treering::view::WindowView;
use treering::widgets::TextInput;
use treering_core::types::{CommitOrder, DateDisplay, FileView, Preferences, PreferencesPatch};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-preferences-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn unknown_about() -> preferences_feature::AboutLoader {
    Arc::new(AboutInfo::unknown)
}

fn settled_about() -> preferences_feature::AboutLoader {
    Arc::new(|| AboutInfo {
        app_version: Some("0.1.0".into()),
        platform: Some("macOS arm64".into()),
        git_path: None,
        git_version: None,
        error: None,
    })
}

fn harness<'a>(
    cx: &'a mut TestAppContext,
    label: &str,
    about: preferences_feature::AboutLoader,
) -> (
    TempDir,
    Arc<CoreSession>,
    Entity<AppState>,
    Entity<PreferencesPanel>,
    &'a mut VisualTestContext,
) {
    let temp = TempDir::new(label);
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (panel, cx) =
        cx.add_window_view(|window, cx| new_with_about(state.clone(), about, window, cx));
    (temp, session, state, panel, cx)
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + bounds.size.width / 2.0,
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn open(panel: &Entity<PreferencesPanel>, section: Section, cx: &mut VisualTestContext) {
    panel.update(cx, |panel, cx| panel.open(section, cx));
    cx.run_until_parked();
}

fn settle(panel: &Entity<PreferencesPanel>, cx: &mut VisualTestContext) {
    // Let the foreground delivery task run at least once, then wait for the
    // single serialized write to finish.
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
    let deadline = Instant::now() + Duration::from_secs(15);
    while panel.read_with(cx, |panel, _| panel.saving()) {
        assert!(Instant::now() < deadline, "preferences save did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    // Widget reconciliation is deferred out of control callbacks; let the
    // effect cycle paint the settled control state before the assertions read
    // it.
    cx.run_until_parked();
}

/// Wait for the About job to deliver before reading its rows. The initial
/// state also renders `Unknown`, so only the present-value case can tell the
/// difference; a hosted runner is slow enough to lose that race.
fn settle_about(panel: &Entity<PreferencesPanel>, cx: &mut VisualTestContext) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while panel.read_with(cx, |panel, _| panel.about.loading) {
        assert!(Instant::now() < deadline, "About worker did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
    cx.run_until_parked();
}

/// The rendered banner is derived purely from the panel's error list, so the
/// list is the frame-independent contract to assert. GPUI 0.2.2 never clears
/// its per-window debug-bound map, which makes selector absence meaningless
/// after a first paint.
fn panel_error_named(
    panel: &Entity<PreferencesPanel>,
    cx: &mut VisualTestContext,
    label: &str,
) -> bool {
    panel.read_with(cx, |panel, _| {
        panel
            .errors
            .iter()
            .any(|error| error.field.label() == label)
    })
}

fn preferences_file(temp: &TempDir) -> PathBuf {
    temp.0.join("data").join("preferences-v1.json")
}

/// Production-registration fixture: a real two-commit repository so the
/// mounted actions overlay can prepare a context menu, all inside the
/// temporary directory owned by the test.
struct MountedRepo {
    root: PathBuf,
    _temp: TempDir,
}

impl MountedRepo {
    fn new(label: &str) -> Self {
        let temp = TempDir::new(label);
        let root = temp.0.join("repo");
        fs::create_dir_all(&root).unwrap();
        let repo = Self {
            root,
            _temp: temp,
        };
        git(&repo.root, &["init", "-q", "-b", "main"]);
        git(&repo.root, &["config", "user.name", "Fixture"]);
        git(
            &repo.root,
            &["config", "user.email", "fixture@example.invalid"],
        );
        git(&repo.root, &["config", "commit.gpgsign", "false"]);
        fs::write(repo.root.join("a.txt"), b"one\n").unwrap();
        git(&repo.root, &["add", "a.txt"]);
        git(&repo.root, &["commit", "-q", "-m", "one"]);
        fs::write(repo.root.join("a.txt"), b"two\n").unwrap();
        git(&repo.root, &["add", "a.txt"]);
        git(&repo.root, &["commit", "-q", "-m", "two"]);
        repo
    }
}

fn git(root: &Path, args: &[&str]) -> String {
    let executable = std::env::var_os("TEST_GIT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("git"));
    let output = Command::new(executable)
        .current_dir(root)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root.join(".config"))
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

/// Wait for a selector to paint inside the real window. Deferred overlays and
/// the actions prepare worker deliver on the foreground executor, so the test
/// must pump the executor while waiting rather than assume one frame.
fn wait_for_selector(cx: &mut VisualTestContext, selector: &'static str, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        cx.run_until_parked();
        if cx.debug_bounds(selector).is_some() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: selector {selector} did not render before the deadline"
        );
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn fresh_environment_shows_confirmed_defaults_without_writing(cx: &mut TestAppContext) {
    let (temp, _session, _state, panel, cx) = harness(cx, "fresh", unknown_about());
    open(&panel, Section::Timeline, cx);
    assert!(cx.debug_bounds("preferences-panel").is_some());
    assert_eq!(
        panel.read_with(cx, |panel, cx| {
            panel.choice_value(ChoiceField::TimelineOrder, cx)
        }),
        Some("date".to_string())
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| {
            panel.choice_value(ChoiceField::TimelineDate, cx)
        }),
        Some("utcDay".to_string())
    );
    open(&panel, Section::Rows, cx);
    assert!(panel.read_with(cx, |panel, cx| {
        panel.bool_value(BoolField::RowsAuthor, cx)
    }));
    open(&panel, Section::Paging, cx);
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.int_value(IntField::PagingInitial, cx)),
        2_000
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.int_value(IntField::PagingMore, cx)),
        2_000
    );
    open(&panel, Section::Discovery, cx);
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel
            .int_value(IntField::DiscoveryDepth, cx)),
        3
    );
    assert!(
        !preferences_file(&temp).exists(),
        "showing defaults must not create a preferences file"
    );
}

#[gpui::test]
fn display_only_change_repaints_but_does_not_reload_the_graph(cx: &mut TestAppContext) {
    let (_temp, _session, state, panel, cx) = harness(cx, "display", unknown_about());
    open(&panel, Section::Rows, cx);
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    panel.update(cx, |panel, cx| {
        panel.set_bool_for_test(BoolField::RowsAuthor, false, cx)
    });
    settle(&panel, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.display().show_author),
        false
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.graph_revision()),
        revision,
        "a display-only change must not request a core reload"
    );
    open(&panel, Section::Timeline, cx);
    panel.update(cx, |panel, cx| {
        panel.set_choice_for_test(ChoiceField::TimelineDate, "relative", cx)
    });
    settle(&panel, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.graph_revision()),
        revision,
        "the date formatter is display-only"
    );
    let display = state.read_with(cx, |state, _| state.display());
    assert!(
        std::ptr::fn_addr_eq(
            display.format_date,
            treering::data::format_date_only as fn(i64) -> String
        ) == false,
        "relative formatting must replace the default formatter"
    );
}

#[gpui::test]
fn graph_option_change_invalidates_the_graph(cx: &mut TestAppContext) {
    let (_temp, _session, state, panel, cx) = harness(cx, "graph-reload", unknown_about());
    // A graph reload needs an open repository; without one AppState keeps its
    // no-repo state and a refresh is intentionally a no-op.
    state.update(cx, |state, cx| state.open_repo("fixture".into(), cx));
    open(&panel, Section::Timeline, cx);
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    panel.update(cx, |panel, cx| {
        panel.set_choice_for_test(ChoiceField::TimelineOrder, "topo", cx)
    });
    settle(&panel, cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().timeline.commit_order),
        CommitOrder::Topo
    );
    let after_order = state.read_with(cx, |state, _| state.graph_revision());
    assert!(
        after_order > revision,
        "a read-affecting change must invalidate the graph"
    );
    open(&panel, Section::Graph, cx);
    panel.update(cx, |panel, cx| {
        panel.set_bool_for_test(BoolField::GraphReflogs, true, cx)
    });
    settle(&panel, cx);
    assert!(state.read_with(cx, |state, _| state.preferences().graph.include_reflogs));
    assert!(
        state.read_with(cx, |state, _| state.graph_revision()) > after_order,
        "the Graph section is also read-affecting"
    );
}

#[gpui::test]
fn write_failure_rolls_the_control_back_and_names_the_field(cx: &mut TestAppContext) {
    let (temp, _session, state, panel, cx) = harness(cx, "rollback", unknown_about());
    open(&panel, Section::Discovery, cx);
    // Make the save fail before the rename without touching AppState.
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(temp.0.join("data"), fs::Permissions::from_mode(0o500)).unwrap();
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::DiscoveryDepth, 8, cx)
    });
    settle(&panel, cx);
    fs::set_permissions(temp.0.join("data"), fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().discovery.scan_depth),
        3,
        "a failed write keeps the confirmed value"
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel
            .int_value(IntField::DiscoveryDepth, cx)),
        3,
        "the control returns to the confirmed value"
    );
    assert!(
        cx.debug_bounds("preferences-field-error-discovery.scanDepth")
            .is_some(),
        "the failing field is named in the panel"
    );
    assert!(
        cx.debug_bounds("preferences-error-discovery.scanDepth")
            .is_some(),
        "the banner is addressable per failed field"
    );
    assert!(
        !preferences_file(&temp).exists(),
        "a pre-rename failure must not create the preferences file"
    );
}

#[gpui::test]
fn restore_defaults_confirms_then_writes_the_section(cx: &mut TestAppContext) {
    let (_temp, session, state, panel, cx) = harness(cx, "restore", unknown_about());
    // Seed a non-default value through the shared session first.
    let mut rows = treering_core::types::RowsPatch::default();
    rows.show_author = Some(false);
    rows.mute_merge_commits = Some(true);
    session
        .update_preferences(PreferencesPatch {
            rows: Some(rows),
            ..PreferencesPatch::default()
        })
        .unwrap();
    state.update(cx, |state, cx| state.adopt_session_preferences(cx));
    open(&panel, Section::Rows, cx);
    assert!(!panel.read_with(cx, |panel, cx| panel.bool_value(BoolField::RowsAuthor, cx)));
    assert!(cx.debug_bounds("preferences-restore-rows").is_some());
    // Cancel first: the value must not change.
    click(cx, "preferences-restore-rows");
    assert!(panel.read_with(cx, |panel, cx| panel.restore_is_open(cx)));
    assert!(
        cx.debug_bounds("preferences-restore-dialog-panel")
            .is_some()
    );
    click(cx, "preferences-restore-dialog-cancel");
    assert!(
        !panel.read_with(cx, |panel, cx| panel.restore_is_open(cx)),
        "cancel closes the confirmation without writing"
    );
    assert!(!panel.read_with(cx, |panel, cx| panel.bool_value(BoolField::RowsAuthor, cx)));
    // Confirm: the section returns to defaults in one write.
    click(cx, "preferences-restore-rows");
    click(cx, "preferences-restore-dialog-confirm");
    settle(&panel, cx);
    assert!(panel.read_with(cx, |panel, cx| panel.bool_value(BoolField::RowsAuthor, cx)));
    assert!(!panel.read_with(cx, |panel, cx| {
        panel.bool_value(BoolField::RowsMuteMerge, cx)
    }));
    assert!(state.read_with(cx, |state, _| state.preferences().rows.show_author));
}

#[gpui::test]
fn read_only_instance_explains_and_submits_nothing(cx: &mut TestAppContext) {
    let temp = TempDir::new("read-only");
    let data = temp.0.join("data");
    let owner = CoreSession::open_in(data.clone()).expect("owner");
    let reader = CoreSession::open_in(data.clone()).expect("reader");
    assert_eq!(reader.storage_mode(), StorageMode::ReadOnly);
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, reader.clone(), jobs.clone(), cx));
    let (panel, cx) =
        cx.add_window_view(|window, cx| new_with_about(state.clone(), unknown_about(), window, cx));
    open(&panel, Section::Rows, cx);
    assert!(cx.debug_bounds("preferences-read-only").is_some());
    assert!(
        cx.debug_bounds("preferences-rows.showAuthor").is_none(),
        "read-only values are text, not controls"
    );
    assert!(
        cx.debug_bounds("preferences-readonly-rows.showAuthor")
            .is_some()
    );
    assert!(panel.read_with(cx, |panel, _| panel.read_only_reason().is_some()));
    assert!(
        !data.join("preferences-v1.json").exists(),
        "a read-only window must not write"
    );
    owner.shutdown();
    reader.shutdown();
}

#[gpui::test]
fn about_shows_unknown_for_missing_git_and_real_values_when_present(cx: &mut TestAppContext) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "about-missing", unknown_about());
    open(&panel, Section::About, cx);
    settle_about(&panel, cx);
    assert!(
        cx.debug_bounds("preferences-about-version-Unknown")
            .is_some(),
        "a missing version is Unknown"
    );
    assert!(
        cx.debug_bounds("preferences-about-platform-Unknown")
            .is_some(),
        "a missing platform is Unknown"
    );
    assert!(
        cx.debug_bounds("preferences-about-git-path-Unknown")
            .is_some(),
        "a missing Git path is Unknown"
    );
    assert!(
        cx.debug_bounds("preferences-about-git-version-Unknown")
            .is_some(),
        "a missing Git version is Unknown"
    );

    let (_temp, _session, _state, panel, cx) = harness(cx, "about-present", settled_about());
    open(&panel, Section::About, cx);
    settle_about(&panel, cx);
    assert!(cx.debug_bounds("preferences-about-version-0.1.0").is_some());
    assert!(
        cx.debug_bounds("preferences-about-platform-macOS arm64")
            .is_some()
    );
    // Git stays Unknown when the loader has no value; it is never invented.
    assert!(
        cx.debug_bounds("preferences-about-git-version-Unknown")
            .is_some()
    );
}

#[gpui::test]
fn one_section_change_preserves_every_other_group(cx: &mut TestAppContext) {
    let (temp, session, _state, panel, cx) = harness(cx, "sparse", unknown_about());
    open(&panel, Section::Search, cx);
    panel.update(cx, |panel, cx| {
        panel.set_bool_for_test(BoolField::SearchCaseSensitive, true, cx)
    });
    settle(&panel, cx);
    assert!(session.preferences().search.case_sensitive);
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"version\":1"), "{saved}");
    assert!(saved.contains("\"caseSensitive\":true"), "{saved}");
    assert!(saved.contains("\"commitOrder\":\"date\""), "{saved}");
    assert!(saved.contains("\"scanDepth\":3"), "{saved}");
    assert!(saved.contains("\"initialCount\":2000"), "{saved}");
}

#[gpui::test]
fn details_choice_round_trips_through_the_native_file(cx: &mut TestAppContext) {
    let (temp, session, _state, panel, cx) = harness(cx, "round-trip", unknown_about());
    open(&panel, Section::Details, cx);
    panel.update(cx, |panel, cx| {
        panel.set_choice_for_test(ChoiceField::DetailsFileView, "list", cx)
    });
    settle(&panel, cx);
    assert_eq!(session.preferences().details.file_view, FileView::List);
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"fileView\":\"list\""), "{saved}");

    // The graph options produced by these preferences are the same values core
    // receives; a file-view change is not a graph option.
    assert_eq!(
        session.preferences().graph_options().show_stashes,
        Preferences::default().graph_options().show_stashes
    );
}

#[gpui::test]
fn default_section_patches_match_the_native_defaults(cx: &mut TestAppContext) {
    let defaults = Preferences::default();
    let _ = cx;
    for section in Section::ALL {
        let patch = preferences_feature::section_defaults(section);
        let mut candidate = Preferences::default();
        candidate.apply_patch(&patch);
        assert_eq!(
            candidate,
            defaults,
            "{} defaults must equal the native defaults",
            section.label()
        );
    }
}

#[gpui::test]
fn date_formatter_matches_the_toolbar_presentation(cx: &mut TestAppContext) {
    let _ = cx;
    let format = preferences_feature::date_formatter(DateDisplay::UtcDay);
    assert_eq!(
        format(1_700_000_000),
        treering::data::format_date_only(1_700_000_000)
    );
    let format = preferences_feature::date_formatter(DateDisplay::UtcTimestamp);
    assert_eq!(
        format(1_700_000_000),
        treering::data::format_date(1_700_000_000)
    );
}

#[gpui::test]
fn paging_and_discovery_changes_persist_without_a_graph_reload(cx: &mut TestAppContext) {
    let (temp, session, state, panel, cx) = harness(cx, "paging-discovery", unknown_about());
    state.update(cx, |state, cx| state.open_repo("fixture".into(), cx));
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    open(&panel, Section::Paging, cx);
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::PagingInitial, 2_500, cx)
    });
    settle(&panel, cx);
    open(&panel, Section::Discovery, cx);
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::DiscoveryDepth, 5, cx)
    });
    settle(&panel, cx);
    assert_eq!(session.preferences().paging.initial_count, 2_500);
    assert_eq!(session.preferences().discovery.scan_depth, 5);
    assert_eq!(
        state.read_with(cx, |state, _| state.graph_revision()),
        revision,
        "paging and discovery are not graph request options"
    );
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"initialCount\":2500"), "{saved}");
    assert!(saved.contains("\"scanDepth\":5"), "{saved}");
}

#[gpui::test]
fn cmd_comma_opens_the_panel_and_escape_closes_it(cx: &mut TestAppContext) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "shortcut", unknown_about());
    assert!(!panel.read_with(cx, |panel, _| panel.is_open()));
    cx.simulate_keystrokes("secondary-,");
    cx.run_until_parked();
    assert!(panel.read_with(cx, |panel, _| panel.is_open()));
    assert!(cx.debug_bounds("preferences-panel").is_some());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!panel.read_with(cx, |panel, _| panel.is_open()));
    assert!(cx.debug_bounds("preferences-panel").is_none());
}

#[gpui::test]
fn open_panel_event_opens_preferences_and_about(cx: &mut TestAppContext) {
    let (_temp, _session, state, panel, cx) = harness(cx, "open-event", unknown_about());
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::Preferences, cx)
    });
    cx.run_until_parked();
    assert!(panel.read_with(cx, |panel, _| panel.is_open()));
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.section),
        Section::Timeline
    );
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::About, cx)
    });
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.section),
        Section::About
    );
}

#[gpui::test]
fn fresh_isolated_home_and_data_show_defaults_without_a_preferences_file(cx: &mut TestAppContext) {
    const CHILD: &str = "TREERING_PREFERENCES_ISOLATED_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let temp_root = PathBuf::from(std::env::var("TREERING_PREFERENCES_TEMP").unwrap());
        let data_dir = session::default_data_dir().expect("isolated data dir");
        assert!(
            data_dir.starts_with(&temp_root),
            "the isolated HOME/XDG must own the session data: {}",
            data_dir.display()
        );
        let session = CoreSession::open_in(data_dir.clone()).expect("isolated session");
        let jobs = Jobs::default();
        let state =
            cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
        let (panel, cx) = cx.add_window_view(|window, cx| {
            new_with_about(state.clone(), unknown_about(), window, cx)
        });
        open(&panel, Section::Timeline, cx);
        assert_eq!(
            panel.read_with(cx, |panel, cx| {
                panel.choice_value(ChoiceField::TimelineOrder, cx)
            }),
            Some("date".to_string())
        );
        assert!(!data_dir.join("preferences-v1.json").exists());
        return;
    }
    let temp = TempDir::new("isolated-home");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    for sub in [&home, &data] {
        fs::create_dir_all(sub).unwrap();
    }
    let mut command = Command::new(std::env::current_exe().unwrap());
    let output = command
        .args([
            "--exact",
            "fresh_isolated_home_and_data_show_defaults_without_a_preferences_file",
            "--test-threads=1",
        ])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data)
        .env("XDG_CONFIG_HOME", temp.0.join("config"))
        .env("TMPDIR", temp.0.join("tmp"))
        .env(CHILD, "1")
        .env("TREERING_PREFERENCES_TEMP", &temp.0)
        .output()
        .expect("isolated preferences test");
    assert!(
        output.status.success(),
        "isolated fresh-environment test failed: stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let _ = fs::remove_dir_all(&temp.0);
}

#[gpui::test]
fn selecting_the_current_dropdown_option_is_a_noop_without_reentering_the_widget(
    cx: &mut TestAppContext,
) {
    let (temp, _session, _state, panel, cx) = harness(cx, "same-option", unknown_about());
    open(&panel, Section::Details, cx);
    // Opening the menu focuses the Select and highlights its current option.
    // Enter activates the highlight through the widget's real on_change path,
    // i.e. selecting the already-selected value.
    click(cx, "preferences-details.fileView");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        panel.read_with(cx, |panel, _| panel.is_open()),
        "an unchanged selection must not re-enter or close the panel"
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| {
            panel.choice_value(ChoiceField::DetailsFileView, cx)
        }),
        Some("tree".to_string())
    );
    assert!(
        !preferences_file(&temp).exists(),
        "an unchanged selection must not write preferences"
    );
}

#[gpui::test]
fn rapid_reversal_keeps_the_last_intent_for_buttons_and_choices(cx: &mut TestAppContext) {
    let (temp, session, _state, panel, cx) = harness(cx, "reversal", unknown_about());
    open(&panel, Section::Rows, cx);
    // Two real clicks on the checkbox before the first serialized save settles:
    // off then back on. The second intent must be evaluated against the value
    // settled at dequeue, not dropped against the pre-write snapshot.
    let bounds = cx.debug_bounds("preferences-rows.showAuthor").unwrap();
    let center = point(
        bounds.origin.x + bounds.size.width / 2.0,
        bounds.origin.y + bounds.size.height / 2.0,
    );
    cx.simulate_click(center, Modifiers::none());
    cx.simulate_click(center, Modifiers::none());
    settle(&panel, cx);
    assert!(
        session.preferences().rows.show_author,
        "the last button intent must win"
    );
    assert!(panel.read_with(cx, |panel, cx| panel.bool_value(BoolField::RowsAuthor, cx)));

    open(&panel, Section::Details, cx);
    panel.update(cx, |panel, cx| {
        panel.set_choice_for_test(ChoiceField::DetailsFileView, "list", cx);
        panel.set_choice_for_test(ChoiceField::DetailsFileView, "tree", cx);
    });
    settle(&panel, cx);
    assert_eq!(
        session.preferences().details.file_view,
        FileView::Tree,
        "the last dropdown intent must win"
    );
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"showAuthor\":true"), "{saved}");
    assert!(saved.contains("\"fileView\":\"tree\""), "{saved}");
}

#[gpui::test]
fn unrelated_success_keeps_the_previous_field_error_until_that_field_saves(
    cx: &mut TestAppContext,
) {
    let (temp, session, _state, panel, cx) = harness(cx, "preserve-error", unknown_about());
    open(&panel, Section::Discovery, cx);
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(temp.0.join("data"), fs::Permissions::from_mode(0o500)).unwrap();
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::DiscoveryDepth, 8, cx)
    });
    settle(&panel, cx);
    fs::set_permissions(temp.0.join("data"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        panel_error_named(&panel, cx, "discovery.scanDepth"),
        "the failed field is named before any unrelated save"
    );

    open(&panel, Section::Search, cx);
    panel.update(cx, |panel, cx| {
        panel.set_bool_for_test(BoolField::SearchCaseSensitive, true, cx)
    });
    settle(&panel, cx);
    assert!(session.preferences().search.case_sensitive);
    assert!(
        panel_error_named(&panel, cx, "discovery.scanDepth"),
        "an unrelated successful save must not clear the visible field error"
    );

    open(&panel, Section::Discovery, cx);
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::DiscoveryDepth, 8, cx)
    });
    settle(&panel, cx);
    assert_eq!(session.preferences().discovery.scan_depth, 8);
    // The banner is rendered purely from this list, so an empty list is the
    // clearing contract. Asserting the painted selector is absent would be
    // wrong here: GPUI 0.2.2 never clears its per-window debug-bound map, so a
    // selector that painted once stays readable for the window's lifetime.
    assert!(
        panel.read_with(cx, |panel, _| panel.errors.is_empty()),
        "the panel drops the error once the failed field saves"
    );
}

#[gpui::test]
fn pre_commit_failure_rolls_back_without_claiming_a_replacement(cx: &mut TestAppContext) {
    let temp = TempDir::new("precommit");
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let calls = Arc::new(AtomicUsize::new(0));
    let counted = calls.clone();
    let writer_session = session.clone();
    let writer: SaveFn = Arc::new(move |_patch| {
        counted.fetch_add(1, Ordering::SeqCst);
        WriteOutcome::Failed {
            message: "simulated pre-commit failure".into(),
            authoritative: writer_session.preferences(),
        }
    });
    let (panel, cx) = cx.add_window_view(|window, cx| {
        new_with_seams(state.clone(), unknown_about(), Some(writer), window, cx)
    });
    open(&panel, Section::Paging, cx);
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::PagingInitial, 2_500, cx)
    });
    settle(&panel, cx);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one attempt, no retries");
    assert_eq!(session.preferences().paging.initial_count, 2_000);
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().paging.initial_count),
        2_000
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.int_value(IntField::PagingInitial, cx)),
        2_000,
        "a pre-commit failure rolls the control back"
    );
    assert!(
        panel_error_named(&panel, cx, "paging.initialCount"),
        "a pre-commit failure keeps its field error"
    );
    assert!(!preferences_file(&temp).exists());
}

#[gpui::test]
fn post_commit_failure_adopts_the_authoritative_value_without_a_second_write(
    cx: &mut TestAppContext,
) {
    let temp = TempDir::new("postcommit");
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let calls = Arc::new(AtomicUsize::new(0));
    let writer_session = session.clone();
    let counted = calls.clone();
    let writer: SaveFn = Arc::new(move |patch| {
        counted.fetch_add(1, Ordering::SeqCst);
        // Emulate the store's committed-then-error path: the replacement lands,
        // then durability is reported as unconfirmed. Production reads the
        // committed state back and returns it here as `authoritative`.
        let committed = writer_session
            .update_preferences(patch)
            .expect("emulated committed replacement")
            .0;
        WriteOutcome::Failed {
            message:
                "Preference file was replaced but the directory sync failed; durability is unconfirmed."
                    .into(),
            authoritative: committed,
        }
    });
    let (panel, cx) = cx.add_window_view(|window, cx| {
        new_with_seams(state.clone(), unknown_about(), Some(writer), window, cx)
    });
    open(&panel, Section::Paging, cx);
    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::PagingInitial, 2_500, cx)
    });
    settle(&panel, cx);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "no retry or double write");
    assert_eq!(session.preferences().paging.initial_count, 2_500);
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().paging.initial_count),
        2_500,
        "the panel adopts the verified authoritative state"
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.int_value(IntField::PagingInitial, cx)),
        2_500,
        "the control reconciles to the committed value, not the stale snapshot"
    );
    assert!(
        panel_error_named(&panel, cx, "paging.initialCount"),
        "the durability error stays visible"
    );
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"initialCount\":2500"), "{saved}");
}

#[gpui::test]
fn escape_dismisses_an_open_dropdown_before_the_panel(cx: &mut TestAppContext) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "escape-dropdown", unknown_about());
    open(&panel, Section::Details, cx);
    click(cx, "preferences-details.fileView");
    let select = panel.read_with(cx, |panel, _| {
        panel
            .controls
            .choices
            .iter()
            .find(|(field, _)| *field == ChoiceField::DetailsFileView)
            .map(|(_, select)| select.clone())
            .unwrap()
    });
    assert!(select.read_with(cx, |select, _| select.is_open()));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        !select.read_with(cx, |select, _| select.is_open()),
        "Escape closes the focused dropdown first"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel.is_open()),
        "the panel stays open after dismissing the dropdown"
    );
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!panel.read_with(cx, |panel, _| panel.is_open()));
}

#[gpui::test]
fn tab_traps_focus_inside_the_panel_and_wraps(cx: &mut TestAppContext) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "focus-trap", unknown_about());
    open(&panel, Section::Timeline, cx);
    let (container, first, last) = panel.read_with(cx, |panel, _| {
        let first = panel.controls.nav[0].1.clone();
        let last = panel
            .controls
            .restore
            .iter()
            .find(|(section, _)| *section == Section::Timeline)
            .map(|(_, focus)| focus.clone())
            .unwrap();
        (panel.focus_handle(), first, last)
    });
    let focused = |cx: &mut VisualTestContext| cx.update(|window, cx| window.focused(cx));
    assert_eq!(focused(cx), Some(container));
    cx.simulate_keystrokes("tab");
    assert_eq!(focused(cx), Some(first.clone()));
    cx.simulate_keystrokes("shift-tab");
    assert_eq!(focused(cx), Some(last.clone()));
    cx.simulate_keystrokes("tab");
    assert_eq!(focused(cx), Some(first));
}

#[gpui::test]
fn cmd_comma_still_opens_while_a_text_field_is_focused(cx: &mut TestAppContext) {
    struct TextFieldHost {
        panel: Entity<PreferencesPanel>,
        input: Entity<TextInput>,
    }
    impl Render for TextFieldHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .size_full()
                .child(self.panel.clone())
                .child(self.input.clone())
        }
    }

    let temp = TempDir::new("hotkey-text");
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let (host, cx) = cx.add_window_view(|_window, cx| {
        let panel = cx.new(|cx| new_with_about(state.clone(), unknown_about(), _window, cx));
        let input = cx.new(|cx| TextInput::with_selector("", "Find", "preferences-test-text", cx));
        TextFieldHost { panel, input }
    });
    let panel = host.read_with(cx, |host, _| host.panel.clone());
    let input = host.read_with(cx, |host, _| host.input.clone());
    let input_focus = input.read_with(cx, |input, _| input.focus_handle());
    cx.update(|window, _| window.focus(&input_focus));
    cx.run_until_parked();
    assert!(
        cx.update(|window, cx| input.read(cx).focus_handle().is_focused(window)),
        "the text field owns focus before the shortcut"
    );
    cx.simulate_keystrokes("secondary-,");
    cx.run_until_parked();
    assert!(
        panel.read_with(cx, |panel, _| panel.is_open()),
        "Cmd+, opens preferences even when a Find-style text field is focused"
    );
}

#[gpui::test]
fn closed_panel_renders_nothing_and_grabs_nothing(cx: &mut TestAppContext) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "closed", unknown_about());
    assert!(
        cx.debug_bounds("preferences-panel").is_none(),
        "a closed overlay must contribute no hit or focus target"
    );
    open(&panel, Section::Timeline, cx);
    assert!(cx.debug_bounds("preferences-panel").is_some());
    panel.update(cx, |panel, cx| panel.hide_for_test(cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("preferences-panel").is_none());
}

/// One real mounted window through the production `mounts.rs` registration.
///
/// Covers the wiring only: Cmd+, opens and focuses the panel, a typed About
/// request reaches the same mounted panel, the panel layer occludes the graph
/// while closed overlays take no input, and the actions overlay stays painted
/// and clickable above the preferences modal.
#[gpui::test]
fn mounted_window_opens_preferences_and_keeps_the_actions_overlay_usable(
    cx: &mut TestAppContext,
) {
    let repo = MountedRepo::new("mounted-overlays");
    let graph = treering::data::load_repo(&repo.root, 2_000).expect("load fixture graph");
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(repo.root.clone(), graph, Jobs::default(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    let list = cx
        .debug_bounds("treering-list")
        .expect("graph list must render");
    let row = point(
        list.origin.x + px(300.0),
        list.origin.y + px(ROW_HEIGHT / 2.0),
    );
    let focus = |cx: &mut VisualTestContext| cx.update(|window, cx| window.focused(cx));

    // A closed preferences overlay is absent and still lets the graph reach
    // the actions overlay.
    assert!(cx.debug_bounds("preferences-panel").is_none());
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
    wait_for_selector(cx, "treering-action-menu", "actions menu");
    assert!(cx.debug_bounds("preferences-panel").is_none());
    let menu_focus = focus(cx).expect("the actions menu takes the keyboard");

    // Open the production panel under the still-open actions menu. The panel
    // entity is mounted and paints below; the keyboard-owning menu keeps
    // focus, and the typed request reaches the same mounted panel.
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::Preferences)
    });
    wait_for_selector(cx, "preferences-panel", "preferences panel");
    assert_eq!(
        focus(cx).as_ref(),
        Some(&menu_focus),
        "a lower preferences layer must not steal keyboard focus from an Action modal"
    );
    assert!(
        cx.debug_bounds("treering-action-menu").is_some(),
        "opening preferences below the actions overlay must not unmount it"
    );

    // Clicking the menu entry proves the actions layer is above the
    // preferences card: an occluded card would swallow this click.
    click(cx, "treering-action-item-1");
    wait_for_selector(cx, "treering-action-dialog", "actions dialog");
    assert!(
        cx.debug_bounds("preferences-panel").is_some(),
        "the preferences modal stays visible under the actions dialog"
    );

    // The actions dialog owns the keyboard; Escape must not close a
    // preferences panel visible underneath it.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("preferences-panel").is_some(),
        "an Action modal must keep Escape away from the preferences layer"
    );
    assert!(cx.debug_bounds("treering-action-dialog").is_some());

    click(cx, "treering-action-cancel");
    cx.run_until_parked();
    assert!(cx.debug_bounds("treering-action-dialog").is_none());

    // Escape closes the preferences layer once no modal owns the keyboard.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("preferences-panel").is_none());

    // With preferences closed, the same row reaches the actions overlay
    // again: the closed layer contributes no hit target.
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
    wait_for_selector(cx, "treering-action-menu", "actions menu after close");
    let menu_open_focus = focus(cx).expect("the reopened actions menu takes the keyboard");

    // Cmd+, belongs to the focused Action modal, not to the closed panel
    // below it.
    cx.simulate_keystrokes("secondary-,");
    cx.run_until_parked();
    assert_eq!(
        focus(cx),
        Some(menu_open_focus.clone()),
        "an Action modal keeps focus and suppresses the preferences shortcut"
    );
    assert!(
        cx.debug_bounds("preferences-panel").is_none(),
        "the shortcut must not open the closed preferences layer"
    );

    // Dismiss the menu through its backdrop, then use the shortcut so the
    // typed About request reaches the same mounted entity.
    let menu = cx
        .debug_bounds("treering-action-menu")
        .expect("actions menu after close");
    cx.simulate_click(
        point(menu.origin.x + menu.size.width / 2.0, list.origin.y + list.size.height - px(1.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("treering-action-menu").is_none(),
        "clicking the menu backdrop dismisses it"
    );
    cx.simulate_keystrokes("secondary-,");
    wait_for_selector(cx, "preferences-panel", "Cmd+, preferences panel");
    let open_focus = focus(cx);
    assert!(
        open_focus.is_some() && open_focus.as_ref() != Some(&menu_focus),
        "Cmd+, moves keyboard focus into the mounted preferences modal"
    );
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::About)
    });
    wait_for_selector(cx, "preferences-about-version-Unknown", "About request");

    // Escape closes preferences and restores the focus it took.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(cx.debug_bounds("preferences-panel").is_none());
    assert_ne!(
        focus(cx),
        open_focus,
        "closing preferences restores the focus it took"
    );
}
