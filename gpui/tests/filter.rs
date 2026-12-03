//! Feature-owned tests for the find toolbar's multi-select branch filter.
//!
//! The pure filter model is compiled from the production source path and
//! exercised directly. The mounted cases use the real `FindBar` entity and a
//! published session-style page carrying retained core ref ids, so every
//! assertion goes through the same `AppState` request authority the graph uses.

pub mod app_state {
    pub use treering::app_state::*;
}
pub mod data {
    pub use treering::data::*;
}
pub mod jobs {
    pub use treering::jobs::*;
}
pub mod widgets {
    pub use treering::widgets::*;
}

#[path = "../src/features/find/filter.rs"]
mod filter_feature;
#[path = "../src/features/find/mod.rs"]
mod find_feature;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui::{AppContext as _, Entity, Modifiers, TestAppContext, VisualTestContext, point, px};
use treering::app_state::{AppState, GraphRequest, GraphSelectionRequest};
use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering_core::git::NativeRef;
use treering_core::types::{
    EffectiveSelection, GraphRef, HeadKind, HeadState, HistoryState, RefType,
};

use filter_feature::{
    BRANCH_PAGE_SIZE, BranchFilter, FilterMode, branch_rows, clamp_page, matching_rows, page_count,
    page_slice, parse_glob,
};
use find_feature::FindBar;

const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";
const THIRD: &str = "3333333333333333333333333333333333333333";

fn native(raw: &[u8], name: &str, kind: RefType, oid: &str) -> NativeRef {
    NativeRef {
        raw_name: raw.to_vec(),
        name: name.to_string(),
        kind,
        object_oid: oid.to_string(),
        commit_oid: Some(oid.to_string()),
        symbolic_target: None,
        annotated: false,
    }
}

fn fixture_refs() -> Vec<NativeRef> {
    vec![
        native(b"refs/heads/main", "main", RefType::Head, FIRST),
        native(b"refs/heads/side", "side", RefType::Head, SECOND),
        native(
            b"refs/remotes/origin/main",
            "origin/main",
            RefType::Remote,
            FIRST,
        ),
        native(b"refs/tags/v1", "v1", RefType::Tag, THIRD),
    ]
}

fn core_result(refs: &[NativeRef], commits: &[&str]) -> treering_core::types::GraphResult {
    treering_core::types::GraphResult {
        query_id: "graph_filter_fixture".to_string(),
        head: HeadState {
            kind: HeadKind::Attached,
            oid: Some(FIRST.to_string()),
            branch_name: Some("main".to_string()),
        },
        refs: refs
            .iter()
            .enumerate()
            .map(|(index, reference)| GraphRef {
                ref_id: format!("ref_{index}"),
                name: reference.name.clone(),
                r#type: reference.kind,
                commit_oid: reference.commit_oid.clone(),
                object_oid: reference.object_oid.clone(),
                symbolic_target: None,
                annotated: false,
                remote: None,
            })
            .collect(),
        branch_options: Vec::new(),
        remotes: Vec::new(),
        selection: EffectiveSelection::All,
        commits: commits
            .iter()
            .map(|hash| treering_core::types::GraphCommit {
                hash: (*hash).to_string(),
                parents: Vec::new(),
                author: "Fixture".to_string(),
                email: "fixture@example.invalid".to_string(),
                date: 1_700_000_000,
                message: "fixture row".to_string(),
                subject_utf8: Some("fixture row".to_string()),
                labels: Vec::new(),
                stash: None,
            })
            .collect(),
        uncommitted: None,
        requested_count: commits.len(),
        more_commits_available: false,
        limit_reached: false,
        warnings: Vec::new(),
        state: HistoryState::Ready,
    }
}

fn view_graph(refs: &[NativeRef], commits: &[&str]) -> treering::data::RepoGraph {
    let layout = treering::data::GraphLayout::default();
    treering::data::RepoGraph {
        repo_label: "fixture".to_string(),
        path: "fixture".to_string(),
        head: Some(FIRST.to_string()),
        commits: commits
            .iter()
            .map(|hash| treering::data::CommitRow {
                hash: (*hash).to_string(),
                parents: Vec::new(),
                subject: "fixture row".to_string(),
                author: "Fixture".to_string(),
                date: 1_700_000_000,
                refs: Vec::new(),
            })
            .collect(),
        layout,
        more_commits_available: false,
        refs: refs.to_vec(),
    }
}

fn publish(state: &Entity<AppState>, refs: &[NativeRef], cx: &mut VisualTestContext) {
    publish_scoped(state, refs, "ref", cx);
}

fn publish_scoped(
    state: &Entity<AppState>,
    refs: &[NativeRef],
    scope: &str,
    cx: &mut VisualTestContext,
) {
    let mut result = core_result(refs, &[FIRST, SECOND, THIRD]);
    for (index, reference) in result.refs.iter_mut().enumerate() {
        reference.ref_id = format!("{scope}_{index}");
    }
    let result = Arc::new(result);
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        let loaded = treering::data::LoadedGraph {
            view: view_graph(refs, &[FIRST, SECOND, THIRD]),
            result,
            native_refs: refs.to_vec(),
        };
        assert!(state.publish_session_graph(revision, loaded, cx));
    });
    cx.run_until_parked();
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-filter-test-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TEST_GIT") {
        return PathBuf::from(path);
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join("git");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("git executable not found");
}

fn git(root: &Path, home: &Path, args: &[&str]) -> String {
    let output = Command::new(git_binary())
        .current_dir(root)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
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

fn init_repo(root: &Path, home: &Path, commits: usize) {
    std::fs::create_dir_all(root).unwrap();
    git(root, home, &["init", "-q", "-b", "main"]);
    for index in 0..commits {
        std::fs::write(root.join(format!("f{index}.txt")), b"line\n").unwrap();
        git(root, home, &["add", "-A"]);
        git(
            root,
            home,
            &["commit", "-q", "-m", &format!("commit {index}")],
        );
    }
}

/// Register -> scan -> open one repository through the public core registry.
fn open_registered(
    session: &CoreSession,
    root: &Path,
) -> Result<(String, String), treering_core::types::AppError> {
    let service = session.service();
    let project_id = match service.add_selected(&service.begin_picker()?, root)? {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => {
            panic!("fixture picker cancelled")
        }
    };
    let list = {
        let lease = service.begin_project_operation()?;
        service.list_projects(&lease, None)?
    };
    let project = list
        .list
        .projects
        .iter()
        .find(|project| project.project_id == project_id)
        .expect("registered project");
    let scan = service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
        request_id: "filter-scan".into(),
        project_id: project_id.clone(),
        expected_generation: project.scan.generation,
    })?;
    let snapshot = service.refresh_project_tree(scan)?;
    let repository_id = snapshot
        .tree
        .as_ref()
        .expect("project tree")
        .repositories
        .iter()
        .find(|repository| repository.is_project_root)
        .expect("project root")
        .repository_id
        .clone();
    let opened = service.open_project(&service.begin_open(&project_id, &repository_id)?)?;
    Ok((opened.repo.repo_id, repository_id))
}

/// Publish one real session-backed page, using the same public read path as
/// the window's graph worker.
fn publish_real_page(
    state: &Entity<AppState>,
    session: &CoreSession,
    repo_id: &str,
    cx: &mut VisualTestContext,
) {
    let (request, path_label) = state.read_with(cx, |state, _| {
        (
            treering_core::types::LoadGraphRequest::Load {
                request_id: "filter-fixture-page".into(),
                repo_id: repo_id.to_string(),
                selection: state.graph_request().selection.to_core(),
                options: state.graph_request().options.clone(),
                count: state.preferences().paging.initial_count.max(1),
            },
            state.requested_path().display().to_string(),
        )
    });
    let page = session
        .load_graph(request, Default::default())
        .expect("fixture page");
    let refs = session
        .retained_native_refs(repo_id, &page.query_id)
        .expect("fixture refs");
    let view = treering::data::repo_graph_from_result(&page, &refs, &path_label, false)
        .expect("fixture projection");
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        assert!(state.publish_session_graph(
            revision,
            treering::data::LoadedGraph {
                view,
                result: Arc::new(page),
                native_refs: refs,
            },
            cx,
        ));
    });
    cx.run_until_parked();
}

/// Mount a real FindBar over a core session and repository. The retained-page
/// Refresh command can only start when the window owns a core session, so the
/// Refresh button case uses this fixture rather than the synthetic page.
fn mount_real_fixture<'a>(
    cx: &'a mut TestAppContext,
) -> (
    TempDir,
    Arc<CoreSession>,
    Jobs,
    Entity<AppState>,
    Entity<FindBar>,
    &'a mut VisualTestContext,
) {
    let temp = TempDir::new("refresh");
    let home = temp.0.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let repo = temp.0.join("repo");
    init_repo(&repo, &home, 3);
    let session = CoreSession::open_in(temp.0.join("data")).expect("session");
    let (repo_id, _) = open_registered(&session, &repo).expect("open fixture repo");
    let jobs = Jobs::default();
    let state =
        cx.new(|cx| AppState::new_launch_with_session(None, session.clone(), jobs.clone(), cx));
    state.update(cx, |state, cx| {
        state.open_session_repo(repo.clone(), repo_id.clone(), None, cx);
    });
    let (find, cx) = cx.add_window_view(|window, cx| FindBar::new(state.clone(), None, window, cx));
    publish_real_page(&state, &session, &repo_id, cx);
    (temp, session, jobs, state, find, cx)
}

fn settle<T>(
    cx: &mut TestAppContext,
    timeout: Duration,
    mut done: impl FnMut(&TestAppContext) -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = done(cx) {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the refresh policy"
        );
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn branch_ids(ids: &[&str]) -> GraphSelectionRequest {
    GraphSelectionRequest::Branches {
        ref_ids: ids.iter().map(|id| (*id).to_string()).collect(),
        names: Vec::new(),
        globs: Vec::new(),
    }
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug selector {selector}"));
    cx.simulate_click(
        point(bounds.origin.x + px(4.0), bounds.origin.y + px(10.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
}

fn selection(state: &Entity<AppState>, cx: &VisualTestContext) -> GraphSelectionRequest {
    state.read_with(cx, |state, _| state.graph_request().selection.clone())
}

#[test]
fn glob_validation_accepts_branch_patterns_and_rejects_malformed_input() {
    for valid in [
        "release/*",
        "heads/release/*",
        "refs/heads/release/*",
        "feature/?",
        "release/[0-9]*",
        "release/[[:digit:]]*",
        "refs/remotes/origin/[a[:digit:]]*",
        "release/[[]*",
        "exact/name",
    ] {
        assert!(parse_glob(valid).is_ok(), "{valid} must be accepted");
    }
    for invalid in [
        "",
        "   ",
        "-leading-dash",
        "release/[",
        "release/]",
        "release/[]",
        "release/[[:digit:]",
        "release/[[:notaclass:]]",
        "release/[[:digit]]",
        "trailing\\",
        "line\nbreak",
        "/leading-slash",
        "trailing/",
        "double//slash",
        "refs/heads/.",
        "refs/remotes/..",
    ] {
        assert!(parse_glob(invalid).is_err(), "{invalid:?} must be rejected");
    }
    let long = "a".repeat(256);
    assert!(parse_glob(&long).is_err(), "255 characters is the limit");
}

#[test]
fn multi_select_accumulates_exact_refs_and_caps_the_wire_limit() {
    let mut filter = BranchFilter::default();
    assert!(filter.is_all());
    filter.toggle_raw(b"refs/heads/main").expect("select first");
    filter
        .toggle_raw(b"refs/heads/side")
        .expect("select second");
    assert_eq!(
        filter.mode,
        FilterMode::Branches,
        "the first checkbox switches to Branches"
    );
    assert_eq!(filter.exact_raw.len(), 2);
    assert_eq!(filter.summary(), "2 branches");

    filter
        .toggle_raw(b"refs/heads/main")
        .expect("unselect first");
    assert_eq!(filter.exact_raw.len(), 1);

    let mut full = BranchFilter::default();
    for index in 0..filter_feature::MAX_SELECTED_REFS {
        full.toggle_raw(format!("refs/heads/b{index}").as_bytes())
            .expect("within the limit");
    }
    assert!(
        full.toggle_raw(b"refs/heads/over").is_err(),
        "the 65th branch is refused with a visible error"
    );
}

#[test]
fn globs_are_limited_unique_and_removable() {
    let mut filter = BranchFilter::default();
    filter
        .push_glob(parse_glob("release/*").expect("valid"))
        .expect("first glob");
    assert_eq!(filter.mode, FilterMode::Branches);
    assert!(
        filter
            .push_glob(parse_glob("release/*").expect("valid"))
            .is_err(),
        "a duplicate pattern is refused"
    );
    for index in 0..filter_feature::MAX_BRANCH_GLOBS - 1 {
        filter
            .push_glob(parse_glob(&format!("pattern-{index}/*")).expect("valid"))
            .expect("within the cap");
    }
    assert!(
        filter
            .push_glob(parse_glob("over/*").expect("valid"))
            .is_err(),
        "the 17th pattern is refused"
    );
    filter.remove_glob(0);
    assert_eq!(
        filter.globs.len(),
        filter_feature::MAX_BRANCH_GLOBS - 1,
        "a removed pattern shrinks the list"
    );
}

#[test]
fn all_and_head_modes_clear_previous_criteria() {
    let mut filter = BranchFilter::default();
    filter
        .toggle_raw(b"refs/heads/main")
        .expect("select a branch");
    filter
        .push_glob(parse_glob("release/*").expect("valid"))
        .expect("add a glob");
    filter.set_mode(FilterMode::Head);
    assert!(filter.is_head());
    assert!(!filter.has_criteria());
    assert_eq!(filter.summary(), "Current branch (HEAD)");
    filter.set_mode(FilterMode::All);
    assert!(filter.is_all());
    assert_eq!(filter.summary(), "All branches");
}

#[test]
fn selection_adopts_external_requests_and_rejects_unknown_ids() {
    let mut filter = BranchFilter::default();
    let mut ids = std::collections::HashMap::new();
    ids.insert("ref_0".to_string(), b"refs/heads/main".to_vec());
    assert!(filter.adopt_selection(
        &GraphSelectionRequest::Branches {
            ref_ids: vec!["ref_0".to_string()],
            names: Vec::new(),
            globs: vec!["release/*".to_string()],
        },
        &ids,
    ));
    assert_eq!(filter.exact_raw.len(), 1);
    assert_eq!(filter.globs.len(), 1);

    assert!(
        !filter.adopt_selection(
            &GraphSelectionRequest::Branches {
                ref_ids: vec!["missing".to_string()],
                names: Vec::new(),
                globs: Vec::new(),
            },
            &ids,
        ),
        "an unknown retained id must not be guessed from a short label"
    );
    assert!(filter.adopt_selection(&GraphSelectionRequest::Head, &ids));
    assert!(filter.is_head());
    assert!(filter.adopt_selection(&GraphSelectionRequest::All, &ids));
    assert!(filter.is_all());
}

#[test]
fn branch_rows_list_local_and_visible_remotes_only() {
    let refs = fixture_refs();
    let mut index = std::collections::HashMap::new();
    for (position, reference) in refs.iter().enumerate() {
        index.insert(reference.raw_name.clone(), format!("ref_{position}"));
    }
    let rows = branch_rows(&refs, true, &index);
    assert_eq!(rows.len(), 3, "two local branches plus one remote");
    assert_eq!(rows[0].label, "main");
    assert_eq!(rows[0].ref_id.as_deref(), Some("ref_0"));
    assert_eq!(rows[2].kind, RefType::Remote);

    let without_remotes = branch_rows(&refs, false, &index);
    assert_eq!(without_remotes.len(), 2, "hidden remotes are not listed");

    let symbolic = NativeRef {
        symbolic_target: Some(b"refs/heads/main".to_vec()),
        ..native(
            b"refs/remotes/origin/HEAD",
            "origin/HEAD",
            RefType::Remote,
            FIRST,
        )
    };
    let mut with_symbolic = refs;
    with_symbolic.push(symbolic);
    assert!(
        !branch_rows(&with_symbolic, true, &index)
            .iter()
            .any(|row| row.label == "origin/HEAD"),
        "a symbolic remote alias is not a branch choice"
    );
}

#[test]
fn search_is_case_insensitive_over_label_and_raw_name() {
    let mut refs = Vec::new();
    for index in 0..30 {
        let raw = format!("refs/heads/release-{index:02}");
        refs.push(native(
            raw.as_bytes(),
            &format!("release-{index:02}"),
            RefType::Head,
            FIRST,
        ));
    }
    refs.push(native(b"refs/heads/main", "main", RefType::Head, SECOND));
    let rows = branch_rows(&refs, true, &std::collections::HashMap::new());
    assert_eq!(matching_rows(&rows, "").len(), 31);
    assert_eq!(matching_rows(&rows, "RELEASE-07").len(), 1);
    assert_eq!(matching_rows(&rows, "refs/heads/release-").len(), 30);
    assert!(matching_rows(&rows, "no-such-branch").is_empty());
}

#[test]
fn five_thousand_branch_rows_stay_bounded_by_paging() {
    let mut refs = Vec::new();
    for index in 0..5_000 {
        let raw = format!("refs/heads/branch-{index:04}");
        refs.push(native(
            raw.as_bytes(),
            &format!("branch-{index:04}"),
            RefType::Head,
            FIRST,
        ));
    }
    let rows = branch_rows(&refs, true, &std::collections::HashMap::new());
    assert_eq!(rows.len(), 5_000);
    assert_eq!(
        page_count(rows.len()),
        5_000usize.div_ceil(BRANCH_PAGE_SIZE)
    );
    let first = page_slice(&rows, 0);
    assert_eq!(first.len(), BRANCH_PAGE_SIZE);
    assert_eq!(first[0].label, "branch-0000");
    let last_page = page_count(rows.len()) - 1;
    let last = page_slice(&rows, last_page);
    assert_eq!(
        last.last().map(|row| row.label.as_str()),
        Some("branch-4999")
    );
    assert!(
        page_slice(&rows, 99_999).len() <= BRANCH_PAGE_SIZE,
        "an out-of-range page clamps instead of panicking"
    );
    assert_eq!(clamp_page(99_999, rows.len()), last_page);
}

/// Mount a real FindBar over a published session fixture. Returns the state,
/// the find entity and the window context.
fn mount_fixture<'a>(
    cx: &'a mut TestAppContext,
    refs: &[NativeRef],
) -> (Entity<AppState>, Entity<FindBar>, &'a mut VisualTestContext) {
    let state = cx.new(|cx| AppState::new("fixture".into(), Jobs::default(), cx));
    state.update(cx, |state, cx| {
        state.open_session_repo("fixture".into(), "repo_fixture".into(), None, cx);
    });
    let (find, cx) = cx.add_window_view(|window, cx| FindBar::new(state.clone(), None, window, cx));
    publish(&state, refs, cx);
    (state, find, cx)
}

#[gpui::test]
fn all_and_head_options_set_the_shared_request(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-head");
    assert_eq!(selection(&state, cx), GraphSelectionRequest::Head);
    assert!(cx.debug_bounds("find-branch-active-head").is_some());

    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-all");
    assert_eq!(selection(&state, cx), GraphSelectionRequest::All);
    assert!(cx.debug_bounds("find-branch-active-all").is_some());
}

#[gpui::test]
fn multi_select_keeps_the_menu_open_and_accumulates_exact_ids(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/heads/main");
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["ref_0"]),
        "the first branch is an exact retained id, not a label"
    );
    assert!(
        cx.debug_bounds("find-branch-option-refs/heads/side")
            .is_some(),
        "checking one branch keeps the list open"
    );
    click(cx, "find-branch-option-refs/heads/side");
    assert!(
        cx.debug_bounds("find-branch-option-refs/heads/main")
            .is_some(),
        "the checked branch is still listed while the reload runs"
    );
    // The page that publishes the first request is also when the second queued
    // checkbox binds; the combined selection is applied exactly once.
    publish_scoped(&state, &fixture_refs(), "next", cx);
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["next_0", "next_1"]),
        "both checked branches bind to IDs from the replacement page"
    );
    click(cx, "find-branch-option-refs/heads/main");
    publish(&state, &fixture_refs(), cx);
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["ref_1"]),
        "unchecking removes only that exact branch"
    );
    click(cx, "find-branch-done");
    assert!(cx.debug_bounds("find-branch-active-selection").is_some());
}

#[gpui::test]
fn valid_glob_is_added_and_invalid_glob_reports_inline(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    click(cx, "find-branch-toggle");
    enter_glob(cx, "release/*");
    assert_eq!(
        selection(&state, cx),
        local_release_glob(),
        "a valid pattern is sent to core"
    );
    assert!(cx.debug_bounds("find-branch-glob-0").is_some());

    enter_glob(cx, "[");
    assert!(
        cx.debug_bounds("find-branch-glob-error").is_some(),
        "an invalid pattern reports in place"
    );
    assert_eq!(
        selection(&state, cx),
        local_release_glob(),
        "an invalid pattern never changes the request"
    );
}

fn local_release_glob() -> GraphSelectionRequest {
    GraphSelectionRequest::Branches {
        ref_ids: Vec::new(),
        names: Vec::new(),
        globs: vec!["refs/heads/release/*".to_string()],
    }
}

fn enter_glob(cx: &mut VisualTestContext, pattern: &str) {
    click(cx, "find-branch-glob-input");
    cx.simulate_input(pattern);
    click(cx, "find-branch-glob-add");
}

#[gpui::test]
fn branch_globs_filter_real_git_history_in_the_requested_namespace(cx: &mut TestAppContext) {
    let (temp, session, jobs, state, _find, cx) = mount_real_fixture(cx);
    let repo = temp.0.join("repo");
    let home = temp.0.join("home");
    git(&repo, &home, &["branch", "release/1", "HEAD~1"]);
    git(
        &repo,
        &home,
        &["update-ref", "refs/remotes/origin/release/2", "HEAD~2"],
    );
    let repo_id = state.read_with(cx, |state, _| state.repo_session().unwrap().repo_id.clone());
    click(cx, "find-branch-toggle");
    for (pattern, root) in [
        ("release/*", "HEAD~1"),
        ("refs/remotes/origin/release/[[:digit:]]", "HEAD~2"),
    ] {
        enter_glob(cx, pattern);
        publish_real_page(&state, &session, &repo_id, cx);
        let actual = state.read_with(cx, |state, _| {
            state
                .graph()
                .unwrap()
                .commits
                .iter()
                .map(|row| row.hash.clone())
                .collect::<Vec<_>>()
        });
        let expected = git(&repo, &home, &["rev-list", root]);
        assert_eq!(
            actual,
            expected.lines().collect::<Vec<_>>(),
            "history for {pattern}"
        );
        click(cx, "find-branch-glob-0");
    }
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn branch_search_narrows_the_paged_list(cx: &mut TestAppContext) {
    let mut refs = Vec::new();
    for index in 0..5_000 {
        let raw = format!("refs/heads/branch-{index:04}");
        refs.push(native(
            raw.as_bytes(),
            &format!("branch-{index:04}"),
            RefType::Head,
            FIRST,
        ));
    }
    let (state, _find, cx) = mount_fixture(cx, &refs);
    click(cx, "find-branch-toggle");
    assert!(cx.debug_bounds("find-branch-page").is_some());
    assert!(
        cx.debug_bounds("find-branch-option-refs/heads/branch-4999")
            .is_none(),
        "a 5000-branch catalog is paged, not fully painted"
    );

    let input = cx.debug_bounds("find-branch-search").expect("search input");
    cx.simulate_click(
        point(input.origin.x + px(6.0), input.origin.y + px(10.0)),
        Modifiers::none(),
    );
    cx.simulate_input("branch-4999");
    cx.run_until_parked();
    click(cx, "find-branch-option-refs/heads/branch-4999");
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["ref_4999"]),
        "the searched branch is selected by its retained identity"
    );
}

#[gpui::test]
fn external_request_changes_are_reflected_in_the_toolbar(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    state.update(cx, |state, cx| {
        state.set_graph_request(
            GraphRequest {
                selection: GraphSelectionRequest::Branches {
                    ref_ids: vec!["ref_1".to_string()],
                    names: Vec::new(),
                    globs: Vec::new(),
                },
                options: state.graph_request().options.clone(),
            },
            cx,
        );
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("find-branch-active-selection").is_some(),
        "a request made elsewhere shows as a live selection"
    );
    click(cx, "find-branch-toggle");
    assert!(
        cx.debug_bounds("find-branch-option-head").is_some(),
        "the menu shows the externally selected state"
    );
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["ref_1"]),
        "the toolbar reflects the live shared request"
    );
    click(cx, "find-branch-done");

    state.update(cx, |state, cx| state.refresh_now(cx));
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("find-branch-active-selection").is_some(),
        "an invalidation keeps the last complete filter visible while loading"
    );
}

fn set_selection(
    state: &Entity<AppState>,
    selection: GraphSelectionRequest,
    cx: &mut VisualTestContext,
) {
    state.update(cx, |state, cx| {
        let options = state.graph_request().options.clone();
        state.set_graph_request(GraphRequest { selection, options }, cx);
    });
    cx.run_until_parked();
}

#[gpui::test]
fn external_named_and_exact_criteria_survive_checkbox_edits(cx: &mut TestAppContext) {
    let refs = fixture_refs();
    let (state, _find, cx) = mount_fixture(cx, &refs);
    let named = |ids: &[&str]| GraphSelectionRequest::Branches {
        ref_ids: ids.iter().map(|id| (*id).to_owned()).collect(),
        names: vec!["side".into()],
        globs: vec![],
    };
    set_selection(&state, named(&[]), cx);
    assert!(cx.debug_bounds("find-branch-active-selection").is_some());
    publish_scoped(&state, &refs, "named", cx);
    set_selection(&state, named(&["named_0"]), cx);
    publish_scoped(&state, &refs, "mixed", cx);

    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/remotes/origin/main");
    assert_eq!(selection(&state, cx), named(&["mixed_0", "mixed_2"]));
    publish_scoped(&state, &refs, "edited", cx);
    click(cx, "find-branch-option-refs/heads/side");
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["edited_0", "edited_2"]),
        "unchecking a named branch removes only its named criterion"
    );
}

#[gpui::test]
fn external_request_supersedes_the_queued_picker_edit(cx: &mut TestAppContext) {
    let refs = fixture_refs();
    let (state, _find, cx) = mount_fixture(cx, &refs);
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/heads/main");
    click(cx, "find-branch-option-refs/heads/side");
    set_selection(&state, GraphSelectionRequest::Head, cx);
    publish_scoped(&state, &refs, "head", cx);
    assert_eq!(selection(&state, cx), GraphSelectionRequest::Head);
    click(cx, "find-branch-option-refs/heads/side");
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["head_1"]),
        "the next edit starts from the external request, not the discarded queue"
    );
}

#[gpui::test]
fn unchanged_exact_selection_rebind_keeps_the_picker_page(cx: &mut TestAppContext) {
    let mut refs = fixture_refs();
    for index in 0..BRANCH_PAGE_SIZE {
        let name = format!("branch-{index:02}");
        let raw = format!("refs/heads/{name}");
        refs.push(native(raw.as_bytes(), &name, RefType::Head, FIRST));
    }
    let (state, _find, cx) = mount_fixture(cx, &refs);
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-page-next");
    let main = cx
        .debug_bounds("find-branch-option-refs/heads/main")
        .expect("main starts the second page");
    click(cx, "find-branch-option-refs/heads/main");
    publish_scoped(&state, &refs, "replacement", cx);
    assert_eq!(selection(&state, cx), branch_ids(&["replacement_0"]));
    // GPUI's test frame retains the debug-bounds map across repaints, so a
    // missing selector is not proof of which page is painted. Clicking the
    // retained main row at its recorded position is: a reset page would show
    // branch-00 there and select it instead of clearing main.
    cx.simulate_click(
        point(main.origin.x + px(4.0), main.origin.y + px(10.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(
        selection(&state, cx),
        GraphSelectionRequest::All,
        "the rebind keeps the second page with main as its first row"
    );
}

#[gpui::test]
fn mounted_branch_checkboxes_tab_and_toggle_with_space_and_enter(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-search");
    cx.simulate_keystrokes("tab");
    cx.simulate_keystrokes("space");
    assert_eq!(selection(&state, cx), branch_ids(&["ref_0"]));
    cx.simulate_keystrokes("enter");
    assert_eq!(
        selection(&state, cx),
        GraphSelectionRequest::All,
        "the focused checkbox remains usable after repaint"
    );
}

#[gpui::test]
fn refresh_button_reloads_the_current_request(cx: &mut TestAppContext) {
    let (_temp, session, jobs, state, _find, cx) = mount_real_fixture(cx);
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    assert!(state.read_with(cx, |state, _| state.graph().is_some()));
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        0
    );
    click(cx, "find-refresh");
    assert!(
        state.read_with(cx, |state, _| state.graph_revision()) > revision,
        "Refresh starts a new graph read"
    );
    assert!(
        state.read_with(cx, |state, _| state.graph().is_some()),
        "a retained-page refresh keeps the visible page while it reads"
    );
    assert!(state.read_with(cx, |state, _| state.graph_stale()));
    settle(cx, Duration::from_secs(15), |cx| {
        state.read_with(cx, |state, _| (!state.graph_stale()).then_some(()))
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.refresh_read_count()),
        1,
        "Refresh performs exactly one retained-page read"
    );
    assert!(
        state.read_with(cx, |state, _| state.graph().is_some()),
        "the refreshed page is published"
    );
    jobs.join_after_exit();
    session.shutdown();
}

#[gpui::test]
fn zero_branch_empty_repository_keeps_the_filter_usable(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &[]);
    assert!(cx.debug_bounds("find-branch-active-all").is_some());
    click(cx, "find-branch-toggle");
    assert!(cx.debug_bounds("find-branch-option-all").is_some());
    assert!(cx.debug_bounds("find-branch-option-head").is_some());
    assert!(
        cx.debug_bounds("find-branch-empty").is_some(),
        "a zero-branch repository explains why the list is empty"
    );
    click(cx, "find-branch-option-head");
    assert_eq!(selection(&state, cx), GraphSelectionRequest::Head);
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-all");
    assert_eq!(selection(&state, cx), GraphSelectionRequest::All);
}

#[gpui::test]
fn exact_selection_made_while_loading_is_applied_on_publication(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    // Drop the captured catalog but keep the last complete ref list, exactly
    // like the ordinary invalidation before a replacement page publishes. The
    // retained-page Refresh command keeps the catalog, so this exercises the
    // queue through the same public invalidation a first read uses.
    state.update(cx, |state, cx| state.refresh_graph(cx));
    cx.run_until_parked();
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/heads/main");
    assert_eq!(
        selection(&state, cx),
        GraphSelectionRequest::All,
        "no retained catalog is available yet, so the request waits"
    );

    publish(&state, &fixture_refs(), cx);
    assert_eq!(
        selection(&state, cx),
        branch_ids(&["ref_0"]),
        "the queued exact selection binds when the page arrives"
    );
}

#[gpui::test]
fn queued_selection_is_dropped_when_the_repository_changes(cx: &mut TestAppContext) {
    let (state, _find, cx) = mount_fixture(cx, &fixture_refs());
    // No retained catalog while a replacement page is pending.
    state.update(cx, |state, cx| state.refresh_graph(cx));
    cx.run_until_parked();
    click(cx, "find-branch-toggle");
    click(cx, "find-branch-option-refs/heads/main");
    click(cx, "find-branch-done");
    assert!(
        cx.debug_bounds("find-branch-active-selection").is_some(),
        "the checkbox updates immediately even while the catalog is pending"
    );
    assert_eq!(
        selection(&state, cx),
        GraphSelectionRequest::All,
        "the exact selection waits for a catalog instead of using a label"
    );

    state.update(cx, |state, cx| {
        state.open_session_repo("other".into(), "repo_other".into(), None, cx)
    });
    cx.run_until_parked();
    publish_scoped(&state, &fixture_refs(), "other", cx);
    assert_eq!(
        selection(&state, cx),
        GraphSelectionRequest::All,
        "a ref id from the previous repository must never bind to the new one"
    );
    assert!(
        cx.debug_bounds("find-branch-active-all").is_some(),
        "the queued filter is dropped with the repository epoch and All is shown"
    );
}
