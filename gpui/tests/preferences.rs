//! Mounted coverage for the preferences panel and About.
//!
//! Most cases build the panel through the feature's injectable seam. Two cases
//! render the real `WindowView` with the production registration: a session-less
//! window proves the Cmd+, open/focus path, the typed About request and
//! coexistence with the existing actions overlay, while a writable
//! session-backed window proves the restore confirmation's keyboard ownership.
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
use std::sync::mpsc;
use std::time::{Duration, Instant};

use app_state::AppState;
use gpui::{
    AppContext, Context, Entity, IntoElement, Modifiers, MouseButton, Render, TestAppContext,
    VisualTestContext, Window, div, point, prelude::*, px,
};
use jobs::Jobs;
use preferences_feature::{
    AboutInfo, BoolField, ChoiceField, FailureDisposition, IntField, PreferencesPanel, SaveFn,
    Section, WriteOutcome, new_with_about, new_with_seams,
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

fn panel_error_disposition(
    panel: &Entity<PreferencesPanel>,
    cx: &mut VisualTestContext,
    label: &str,
) -> Option<FailureDisposition> {
    panel.read_with(cx, |panel, _| {
        panel
            .errors
            .iter()
            .find(|error| error.field.label() == label)
            .map(|error| error.disposition)
    })
}

fn preferences_file(temp: &TempDir) -> PathBuf {
    temp.0.join("data").join("preferences-v1.json")
}

/// Production-registration fixture: a real linear repository with enough rows
/// that a context click lands under the centred preferences card, all inside
/// the temporary directory owned by the test.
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
        for index in 0..30 {
            fs::write(repo.root.join("a.txt"), format!("{index}\n")).unwrap();
            git(&repo.root, &["add", "a.txt"]);
            git(
                &repo.root,
                &["commit", "-q", "-m", &format!("commit {index}")],
            );
        }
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

/// Pump the window until focus settles on `expected`.
fn wait_for_focus(cx: &mut VisualTestContext, expected: &gpui::FocusHandle, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if cx.update(|window, cx| window.focused(cx)).as_ref() == Some(expected) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: focus did not settle");
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Pump the window until focus is some handle other than `excluded`.
fn wait_for_focus_change(
    cx: &mut VisualTestContext,
    excluded: Option<&gpui::FocusHandle>,
    what: &str,
) -> gpui::FocusHandle {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if let Some(focused) = cx.update(|window, cx| window.focused(cx)) {
            if Some(&focused) != excluded {
                return focused;
            }
        }
        assert!(Instant::now() < deadline, "{what}: focus did not move");
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Pump until the graph emits one `ContextTarget`. This is the input fact the
/// overlay stacking contract is asserted on; debug-selector absence is sticky
/// in GPUI 0.2.2 and therefore not a usable negative signal.
fn wait_for_context_target(
    cx: &mut VisualTestContext,
    rx: &mpsc::Receiver<app_state::ContextTarget>,
    what: &str,
) -> app_state::ContextTarget {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if let Ok(target) = rx.try_recv() {
            return target;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: no context target was emitted"
        );
        cx.executor().advance_clock(Duration::from_millis(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Force one painted frame so a layer that just opened contributes its
/// occlusion before the next simulated click. Debug-selector absence is sticky
/// in GPUI 0.2.2, so tests assert focus and emitted graph input instead.
fn redraw(cx: &mut VisualTestContext) {
    cx.run_until_parked();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

/// Pump for a bounded time and assert nothing reached the graph. Used while a
/// full-window overlay must occlude the row underneath it.
fn assert_no_context_target(
    cx: &mut VisualTestContext,
    rx: &mpsc::Receiver<app_state::ContextTarget>,
    what: &str,
) {
    for _ in 0..40 {
        cx.run_until_parked();
        assert!(rx.try_recv().is_err(), "{what}: graph input was not occluded");
        cx.executor().advance_clock(Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(1));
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
    let writer: SaveFn = Arc::new(move |_patch| {
        counted.fetch_add(1, Ordering::SeqCst);
        WriteOutcome::Failed {
            message: "simulated pre-commit failure".into(),
            disposition: FailureDisposition::NotSaved,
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
    assert_eq!(
        panel_error_disposition(&panel, cx, "paging.initialCount"),
        Some(FailureDisposition::NotSaved),
        "a pre-commit failure must not claim the file was replaced"
    );
    assert!(!preferences_file(&temp).exists());
}

#[gpui::test]
fn rejected_save_does_not_claim_a_prior_writers_equal_value(cx: &mut TestAppContext) {
    let (temp, session, state, panel, cx) = harness(cx, "equal-prior-write", unknown_about());
    open(&panel, Section::Paging, cx);

    // Another preferences owner saves the same value before the panel submits
    // its still-unconfirmed edit. Changing the file bytes forces the panel's
    // real store attempt to reject before rename, regardless of permissions.
    let prior = treering_core::types::PagingPatch {
        initial_count: Some(2_500),
        ..Default::default()
    };
    session
        .update_preferences(PreferencesPatch {
            paging: Some(prior),
            ..Default::default()
        })
        .unwrap();
    let file = preferences_file(&temp);
    let mut edited = fs::read(&file).unwrap();
    edited.push(b'\n');
    fs::write(&file, &edited).unwrap();

    panel.update(cx, |panel, cx| {
        panel.set_int_for_test(IntField::PagingInitial, 2_500, cx)
    });
    settle(&panel, cx);
    assert_eq!(fs::read(file).unwrap(), edited);
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().paging.initial_count),
        2_500,
        "the prior writer's confirmed value remains visible"
    );
    assert_eq!(
        panel_error_disposition(&panel, cx, "paging.initialCount"),
        Some(FailureDisposition::NotSaved),
        "an equal value does not mean this attempt replaced the file"
    );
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
        // then durability is reported as unconfirmed.
        writer_session
            .update_preferences(patch)
            .expect("emulated committed replacement");
        WriteOutcome::Failed {
            message:
                "Preference file was replaced but the directory sync failed; durability is unconfirmed."
                    .into(),
            disposition: FailureDisposition::ReplacedDurabilityUnconfirmed,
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
    assert_eq!(
        panel_error_disposition(&panel, cx, "paging.initialCount"),
        Some(FailureDisposition::ReplacedDurabilityUnconfirmed),
        "the banner distinguishes a replaced file from an unsaved preference"
    );
    assert!(
        cx.debug_bounds("preferences-error-state-replaced-paging.initialCount")
            .is_some(),
        "the replaced-file banner is addressable independently of the not-saved one"
    );
    let saved = fs::read_to_string(preferences_file(&temp)).unwrap();
    assert!(saved.contains("\"initialCount\":2500"), "{saved}");
}

#[gpui::test]
fn failed_save_adopts_the_newer_writers_confirmed_value(cx: &mut TestAppContext) {
    let temp = TempDir::new("stale-snapshot");
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    let writer_session = session.clone();
    let writer: SaveFn = Arc::new(move |_patch| {
        // Another owner commits a newer value before the failed delivery.
        let paging = treering_core::types::PagingPatch {
            initial_count: Some(3_100),
            ..treering_core::types::PagingPatch::default()
        };
        writer_session
            .update_preferences(PreferencesPatch {
                paging: Some(paging),
                ..PreferencesPatch::default()
            })
            .expect("newer owner write");
        WriteOutcome::Failed {
            message: "simulated failure after a later write".into(),
            disposition: FailureDisposition::NotSaved,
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
    assert_eq!(
        session.preferences().paging.initial_count,
        3_100,
        "the shared session keeps the later writer's value"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.preferences().paging.initial_count),
        3_100,
        "the foreground adopts the newest confirmed cache, not the captured snapshot"
    );
    assert_eq!(
        panel.read_with(cx, |panel, cx| panel.int_value(IntField::PagingInitial, cx)),
        3_100,
        "the control reconciles to the authoritative cache"
    );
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
fn switching_sections_closes_the_obsolete_dropdown_and_escape_closes_the_panel(
    cx: &mut TestAppContext,
) {
    let (_temp, _session, _state, panel, cx) = harness(cx, "stale-dropdown", unknown_about());
    open(&panel, Section::Timeline, cx);
    click(cx, "preferences-timeline.dateDisplay");
    let timeline_select = panel.read_with(cx, |panel, _| {
        panel
            .controls
            .choices
            .iter()
            .find(|(field, _)| *field == ChoiceField::TimelineDate)
            .map(|(_, select)| select.clone())
            .unwrap()
    });
    assert!(
        timeline_select.read_with(cx, |select, _| select.is_open()),
        "the Timeline dropdown is open before switching sections"
    );
    // The row that owned the dropdown focus disappears when Rows is painted.
    click(cx, "preferences-nav-rows");
    assert!(
        !timeline_select.read_with(cx, |select, _| select.is_open()),
        "switching sections closes the obsolete section's dropdown"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel.is_open()),
        "the panel is still open after switching sections"
    );
    // A single Escape now reaches the panel; a stale dropdown must not swallow it.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        !panel.read_with(cx, |panel, _| panel.is_open()),
        "Escape closes the panel once the stale dropdown is gone"
    );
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
/// Covers the wiring only: the toolbar gear and Cmd+, both focus the one
/// mounted panel, a typed About request reaches it, the open modal occludes
/// graph input, and the existing actions overlay stays mounted once the
/// preferences layer is closed.
#[gpui::test]
fn mounted_window_opens_preferences_and_keeps_the_actions_overlay_usable(
    cx: &mut TestAppContext,
) {
    let repo = MountedRepo::new("mounted-overlays");
    let graph = treering::data::load_repo(&repo.root, 2_000).expect("load fixture graph");
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(repo.root.clone(), graph, Jobs::default(), window, cx)
    });
    // The headless window starts maximized (1920x1080), so the toolbar's
    // right-hand extension slot and all 30 fixture rows are on screen.
    let state = window.read_with(cx, |view, _| view.state());
    let list = cx
        .debug_bounds("treering-list")
        .expect("graph list must render");
    // Row 20 sits under the centred preferences card, so choosing a menu
    // entry opened at this pointer proves the actions layer is above it.
    let row = point(
        list.origin.x + px(300.0),
        list.origin.y + px(ROW_HEIGHT * 20.5),
    );
    let focus = |cx: &mut VisualTestContext| cx.update(|window, cx| window.focused(cx));
    let graph_focus = focus(cx).expect("the graph owns initial keyboard focus");

    // Observe the graph's typed context request. Whether a right-click reaches
    // the graph is the input fact this test asserts on.
    let (target_tx, target_rx) = mpsc::channel();
    let _target_subscription = state.update(cx, |_, cx| {
        cx.subscribe_self(move |_, event: &app_state::ContextTarget, _| {
            let _ = target_tx.send(event.clone());
        })
    });

    // The production toolbar slot renders the preferences gear.
    assert!(
        cx.debug_bounds("find-preferences").is_some(),
        "the find toolbar must render the registered preferences gear"
    );

    // Gear -> the one mounted overlay paints and takes keyboard focus on the
    // Timeline section.
    click(cx, "find-preferences");
    let gear_focus = wait_for_focus_change(cx, Some(&graph_focus), "preferences focus");
    assert!(
        cx.debug_bounds("preferences-panel").is_some()
            && cx.debug_bounds("preferences-nav-timeline").is_some(),
        "the gear opens the mounted panel on its Timeline section"
    );

    // The open modal occludes the graph: a right-click on the row emits no
    // context request and does not move focus out of the modal.
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
    assert_no_context_target(cx, &target_rx, "open preferences modal");
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(gear_focus.clone()),
        "an occluded click must not move focus out of the modal"
    );

    // Escape closes it and restores the focus the gear took.
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "focus restored after gear panel");

    // Cmd+, opens the same mounted entity and moves focus into it. Focus
    // equality with the gear handle proves both entry points share one panel.
    cx.simulate_keystrokes("secondary-,");
    let shortcut_focus = wait_for_focus_change(cx, Some(&graph_focus), "Cmd+, preferences focus");
    assert_eq!(
        shortcut_focus, gear_focus,
        "Cmd+, focuses the same mounted panel the gear opened"
    );
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "focus restored after Cmd+, panel");

    // Right-click reaches the mounted actions overlay with no overlay open.
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
    wait_for_context_target(cx, &target_rx, "first right-click");
    wait_for_selector(cx, "treering-action-menu", "actions menu");
    let menu_focus = wait_for_focus_change(cx, Some(&graph_focus), "actions menu focus");

    // Explicit stacking: opening the lower preferences layer while the
    // keyboard-owning actions menu is open keeps focus in the actions modal,
    // and Escape must leave both layers open.
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::Preferences, cx)
    });
    redraw(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(menu_focus.clone()),
        "a lower preferences layer must not steal keyboard focus from an Action modal"
    );
    cx.simulate_keystrokes("escape");
    redraw(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(menu_focus.clone()),
        "Escape while an Action modal owns the keyboard leaves focus there"
    );

    // The actions layer is above the preferences card, so the menu entry is
    // clickable; choosing it opens a dialog, then cancel dismisses only the
    // actions layer. The preferences panel stays visible underneath and now
    // owns the keyboard, so no graph shortcut can run behind the open modal.
    click(cx, "treering-action-item-1");
    wait_for_selector(cx, "treering-action-dialog", "actions dialog");
    click(cx, "treering-action-cancel");
    // The dialog restores focus to the graph; this frame lets the still-visible
    // preferences modal reclaim the keyboard before any shortcut can run.
    redraw(cx);
    wait_for_focus(
        cx,
        &gear_focus,
        "a dismissed higher Actions dialog hands focus back into preferences",
    );
    assert!(
        cx.debug_bounds("preferences-panel").is_some(),
        "the preferences panel remains the visible modal after the actions dialog closes"
    );

    // Cmd+F is the configured find shortcut: with preferences still visible it
    // must not steal focus out of the panel and into the graph toolbar.
    cx.simulate_keystrokes("secondary-f");
    redraw(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(gear_focus.clone()),
        "the find shortcut must not steal focus from the visible preferences modal"
    );
    assert_no_context_target(cx, &target_rx, "preferences open after dismissing actions");

    // This window has no application session, so the panel is read-only and
    // deliberately offers no Restore defaults action. The restore
    // confirmation's focus contract is covered by the writable mounted case
    // below.
    assert!(
        state.read_with(cx, |state, _| state.session().is_none()),
        "the no-session fixture must stay read-only"
    );

    // Escape reaches that still-open preferences layer and closes it; the
    // same row becomes reachable again, proving the closed layer contributes
    // no hit target and the actions overlay is still mounted.
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "stacked preferences closed");
    cx.simulate_mouse_down(row, MouseButton::Right, Modifiers::none());
    wait_for_context_target(cx, &target_rx, "right-click after closing preferences");
    wait_for_selector(cx, "treering-action-menu", "actions menu after preferences");
    wait_for_focus_change(cx, Some(&graph_focus), "reopened actions menu focus");

    // The menu backdrop dismisses the menu without changing selection or
    // writing; focus returns to the graph.
    cx.simulate_click(point(px(10.0), px(10.0)), Modifiers::none());
    wait_for_focus(cx, &graph_focus, "menu backdrop dismissal restored graph focus");

    // The typed request reaches the same mounted entity; a fresh window has
    // no Git, so About presents Unknown rather than an invented value.
    state.update(cx, |state, cx| {
        state.open_panel(app_state::PanelKind::About, cx)
    });
    wait_for_selector(cx, "preferences-about-version-Unknown", "About request");
    assert!(
        cx.debug_bounds("preferences-about-git-version-Unknown").is_some(),
        "About must show Unknown for a missing Git version"
    );

    // Escape closes the About panel.
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "focus restored after About panel");
}

/// Writable production-registration fixture for the restore confirmation.
///
/// The mounted case above has no application session, so its preferences panel
/// is deliberately read-only and renders no Restore defaults action. This case
/// supplies a writable session through the production launch path and proves
/// the same keyboard-owning layer contract inside the restore confirmation.
#[gpui::test]
fn writable_mounted_window_restore_confirmation_keeps_the_find_shortcut_out(
    cx: &mut TestAppContext,
) {
    let temp = TempDir::new("mounted-restore");
    let session = CoreSession::open_in(temp.0.join("data")).expect("fresh writable session");
    assert_eq!(session.storage_mode(), StorageMode::Writable);
    let jobs = Jobs::default();
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session.clone(), jobs.clone(), window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    assert!(state.read_with(cx, |state, _| state.session().is_some()));
    let graph_focus = cx
        .update(|window, cx| window.focused(cx))
        .expect("the graph owns initial keyboard focus");

    // The writable production window renders the gear and the editable
    // Timeline panel, including its Restore defaults action.
    wait_for_selector(cx, "find-preferences", "production preferences gear");
    click(cx, "find-preferences");
    let panel_focus =
        wait_for_focus_change(cx, Some(&graph_focus), "writable preferences focus");
    wait_for_selector(
        cx,
        "preferences-restore-timeline",
        "writable Timeline restore action",
    );

    // The restore confirmation is a keyboard-owning layer inside this panel:
    // the configured find shortcut must not steal its focus.
    click(cx, "preferences-restore-timeline");
    wait_for_selector(cx, "preferences-restore-dialog-panel", "restore dialog");
    let restore_focus = cx
        .update(|window, cx| window.focused(cx))
        .expect("restore confirmation owns focus");
    cx.simulate_keystrokes("secondary-f");
    redraw(cx);
    assert_eq!(
        cx.update(|window, cx| window.focused(cx)),
        Some(restore_focus),
        "the find shortcut must not steal focus from the restore confirmation"
    );

    // Cancel returns the keyboard to the still-visible panel; a single Escape
    // then closes it and restores the graph focus.
    click(cx, "preferences-restore-dialog-cancel");
    redraw(cx);
    wait_for_focus(cx, &panel_focus, "restore cancel returns focus to the panel");
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "focus restored after writable preferences panel");

    // Reentering a Select after tabbing away must not revive an open list.
    cx.simulate_keystrokes("secondary-,");
    wait_for_focus(cx, &panel_focus, "preferences reopens for dropdown traversal");
    click(cx, "preferences-timeline.dateDisplay");
    wait_for_selector(
        cx,
        "preferences-timeline.dateDisplay-option-0",
        "open Date Display list",
    );
    let select_focus = wait_for_focus_change(cx, Some(&panel_focus), "Date Display focus");
    cx.simulate_keystrokes("tab");
    let next = wait_for_focus_change(cx, Some(&select_focus), "Tab leaves Date Display");
    assert_ne!(next, graph_focus, "Tab stays inside preferences");
    cx.simulate_keystrokes("shift-tab");
    wait_for_focus(cx, &select_focus, "Shift-Tab returns to Date Display");
    cx.simulate_keystrokes("escape");
    wait_for_focus(cx, &graph_focus, "Escape closes the panel, not a stale list");
    jobs.join_after_exit();
    session.shutdown();
}
