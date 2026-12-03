//! Headless T13 coverage for sidebar organization.
//!
//! This target includes the feature-owned source directly, like the existing
//! project-tree harness, and exercises the real panel state machine through a
//! deterministic in-memory backend plus one real core-backed fresh environment.

mod app_state {
    pub use treering::app_state::*;
}

mod data {
    pub use treering::data::*;
}

mod jobs {
    pub use treering::jobs::*;
}

mod view {
    pub use treering::view::*;
}

mod widgets {
    pub use treering::widgets::*;
}

#[path = "../src/features/project_tree/mod.rs"]
mod project_tree;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{
    AppContext as _, Entity, Modifiers, MouseButton, TestAppContext, VisualTestContext, point, px,
};
use treering_core::types::{
    AddProjectResult, AppError, ErrorCode, ProjectInfo, ProjectSnapshot, ProjectStatus,
    ProjectTree, RepoKey, RepoName, RepoNamesResult, RepositoryNode, ScanInfo, ScanReason,
    ScanState,
};

use crate::app_state::AppState;
use crate::jobs::Jobs;
use project_tree::{
    PickLease, ProjectTreeBackend, ProjectTreePanel, ScanControl, ScanKey, ScanRequest,
};

static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-sidebar-more-{}-{}-{label}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn repo_key(path: &str) -> RepoKey {
    use std::os::unix::ffi::OsStrExt;
    let bytes = std::path::Path::new(path).as_os_str().as_bytes();
    let hex = bytes
        .iter()
        .flat_map(|byte| {
            let digits = b"0123456789abcdef";
            [
                digits[(byte >> 4) as usize] as char,
                digits[(byte & 0x0f) as usize] as char,
            ]
        })
        .collect::<String>();
    RepoKey::new(&hex).unwrap()
}

fn scan(state: ScanState) -> ScanInfo {
    ScanInfo {
        generation: 1,
        state,
        max_depth: Some(1),
        cached_count: 1,
        reason: match state {
            ScanState::Partial => Some(ScanReason::TimeLimit),
            ScanState::Cancelled => Some(ScanReason::Cancelled),
            _ => None,
        },
    }
}

fn project(id: &str, name: &str, path: &str, alias: Option<&str>, expanded: bool) -> ProjectInfo {
    ProjectInfo {
        project_id: id.to_string(),
        display_name: name.to_string(),
        display_path: path.to_string(),
        path_encoding: treering_core::types::PathEncoding::Utf8,
        alias: alias.map(str::to_string),
        expanded,
        status: ProjectStatus::Available,
        tree_revision: 1,
        scan: scan(ScanState::Complete),
    }
}

fn node(id: &str, path: &str, name: &str, relative: &str, hidden: bool) -> RepositoryNode {
    RepositoryNode {
        repository_id: id.to_string(),
        repo_key: repo_key(path),
        display_name: name.to_string(),
        display_path: path.to_string(),
        relative_path: relative.to_string(),
        path_encoding: treering_core::types::PathEncoding::Utf8,
        is_project_root: relative == ".",
        hidden,
    }
}

fn list(projects: Vec<ProjectInfo>) -> ProjectSnapshot {
    ProjectSnapshot {
        list: treering_core::types::ProjectList {
            revision: 1,
            projects,
            active_repo_id: None,
            active_repo_key: None,
            active_project_ids: Vec::new(),
            last_drop: None,
            migration: treering_core::types::MigrationReport {
                source: treering_core::types::MigrationSource::None,
                entries: Vec::new(),
            },
            warnings: Vec::new(),
        },
        tree: None,
    }
}

struct Store {
    projects: Vec<ProjectInfo>,
    trees: HashMap<String, Vec<RepositoryNode>>,
    sorts: BTreeMap<String, project_tree::RepoSort>,
    revision: u64,
}

/// Deterministic backend that stores order/alias/hide/sort state in shared
/// memory, so a remount models an application restart.
struct Fake {
    store: Arc<Mutex<Store>>,
    read_only: bool,
    confirmed_names: bool,
    initial_tree: AtomicBool,
    scan_returns_tree: AtomicBool,
    fail_reorder: AtomicBool,
    reorders: AtomicUsize,
    hides: AtomicUsize,
    sort_writes: AtomicUsize,
    scans: AtomicUsize,
    cancelled_scans: AtomicUsize,
    scan_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    tree_loads: AtomicUsize,
    opens: AtomicUsize,
    alias_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    hide_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    hide_reply_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    stale_hide_reply: AtomicBool,
    sort_read_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    fail_sort_read: AtomicBool,
    open_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    reorder_gate: Mutex<Option<(Sender<()>, Receiver<()>)>>,
}

fn pass_gate(gate: &Mutex<Option<(Sender<()>, Receiver<()>)>>) {
    let held = gate
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    if let Some((started, release)) = held {
        let _ = started.send(());
        let _ = release.recv_timeout(Duration::from_secs(10));
    }
}

impl Fake {
    fn store() -> Arc<Mutex<Store>> {
        let projects = vec![
            project("project_b", "Beta", "/fixture/beta", None, true),
            project(
                "project_a",
                "Alpha",
                "/fixture/alpha",
                Some("Main alias"),
                true,
            ),
        ];
        let mut trees = HashMap::new();
        trees.insert(
            "project_b".to_string(),
            vec![
                node("repo_b1", "/fixture/beta/zzz", "zeta", "zeta", false),
                node("repo_b2", "/fixture/beta/aaa", "alpha", "alpha", false),
                node("repo_b4", "/fixture/beta/mmm", "middle", "middle", false),
                node("repo_b3", "/fixture/beta/secret", "secret", "secret", true),
            ],
        );
        trees.insert(
            "project_a".to_string(),
            vec![
                node(
                    "repo_a1",
                    "/fixture/alpha/second",
                    "second",
                    "second",
                    false,
                ),
                node("repo_a2", "/fixture/alpha/first", "first", "first", false),
            ],
        );
        Arc::new(Mutex::new(Store {
            projects,
            trees,
            sorts: BTreeMap::new(),
            revision: 1,
        }))
    }

    fn instance(store: Arc<Mutex<Store>>) -> Arc<Fake> {
        Arc::new(Self::values(store))
    }

    fn backend(store: Arc<Mutex<Store>>) -> Arc<dyn ProjectTreeBackend> {
        Self::instance(store)
    }

    fn backend_with_confirmed_names(store: Arc<Mutex<Store>>) -> Arc<dyn ProjectTreeBackend> {
        Arc::new(Self {
            confirmed_names: true,
            ..Self::values(store)
        })
    }

    fn backend_read_only(store: Arc<Mutex<Store>>) -> Arc<dyn ProjectTreeBackend> {
        Arc::new(Self {
            read_only: true,
            ..Self::values(store)
        })
    }

    fn values(store: Arc<Mutex<Store>>) -> Self {
        Self {
            store,
            read_only: false,
            confirmed_names: false,
            initial_tree: AtomicBool::new(true),
            scan_returns_tree: AtomicBool::new(false),
            fail_reorder: AtomicBool::new(false),
            reorders: AtomicUsize::new(0),
            hides: AtomicUsize::new(0),
            sort_writes: AtomicUsize::new(0),
            scans: AtomicUsize::new(0),
            cancelled_scans: AtomicUsize::new(0),
            scan_gate: Mutex::new(None),
            tree_loads: AtomicUsize::new(0),
            opens: AtomicUsize::new(0),
            alias_gate: Mutex::new(None),
            hide_gate: Mutex::new(None),
            hide_reply_gate: Mutex::new(None),
            stale_hide_reply: AtomicBool::new(false),
            sort_read_gate: Mutex::new(None),
            fail_sort_read: AtomicBool::new(false),
            open_gate: Mutex::new(None),
            reorder_gate: Mutex::new(None),
        }
    }

    fn snapshot_with(&self, project_id: Option<&str>) -> Result<ProjectSnapshot, AppError> {
        let store = self.store.lock().unwrap();
        let mut snapshot = list(store.projects.clone());
        snapshot.list.revision = store.revision;
        if let Some(project_id) = project_id {
            if let Some(tree) = store.trees.get(project_id) {
                // Core publishes a tree at the project's own tree revision; a
                // fixture must not advance unrelated projects or adoption would
                // evict the subtrees an earlier load installed.
                let revision = snapshot
                    .list
                    .projects
                    .iter()
                    .find(|project| project.project_id == project_id)
                    .map(|project| project.tree_revision)
                    .unwrap_or(store.revision);
                snapshot.tree = Some(ProjectTree {
                    project_id: project_id.to_string(),
                    revision,
                    generation: 1,
                    repositories: tree.clone(),
                    warnings: Vec::new(),
                });
            }
        }
        Ok(snapshot)
    }

    fn bump(store: &mut Store) {
        store.revision += 1;
    }

    /// Advance only the project whose tree content changed, matching core.
    fn bump_tree(store: &mut Store, project_id: &str) {
        Self::bump(store);
        if let Some(project) = store
            .projects
            .iter_mut()
            .find(|project| project.project_id == project_id)
        {
            project.tree_revision = store.revision;
        }
    }
}

impl ProjectTreeBackend for Fake {
    fn initialize(&self) -> Result<ProjectSnapshot, AppError> {
        // The first project's cached tree is published with the initial
        // snapshot, mirroring a core bootstrap that already has cached leaves.
        if self.initial_tree.load(Ordering::SeqCst) {
            self.snapshot_with(Some("project_b"))
        } else {
            self.snapshot_with(None)
        }
    }

    fn snapshot(&self) -> Result<ProjectSnapshot, AppError> {
        self.snapshot_with(None)
    }

    fn tree(&self, project_id: &str) -> Result<ProjectSnapshot, AppError> {
        self.tree_loads.fetch_add(1, Ordering::SeqCst);
        self.snapshot_with(Some(project_id))
    }

    fn open_project(
        &self,
        _project_id: &str,
        _repository_id: &str,
        _cancel: treering_core::exec::CancelToken,
    ) -> Result<
        Option<(
            Arc<treering_core::service::Service>,
            treering_core::service::PreparedProjectOpen,
        )>,
        AppError,
    > {
        self.opens.fetch_add(1, Ordering::SeqCst);
        pass_gate(&self.open_gate);
        Ok(None)
    }

    fn begin_picker(self: Arc<Self>) -> Result<Box<dyn PickLease>, AppError> {
        Err(unsupported())
    }

    fn add_path(&self, _path: PathBuf) -> Result<AddProjectResult, AppError> {
        Err(unsupported())
    }

    fn scan(
        &self,
        request: ScanRequest,
        _control: Arc<ScanControl>,
        cancel: treering_core::exec::CancelToken,
    ) -> Result<ProjectSnapshot, AppError> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        pass_gate(&self.scan_gate);
        if cancel.is_cancelled() {
            self.cancelled_scans.fetch_add(1, Ordering::SeqCst);
        }
        if self.scan_returns_tree.load(Ordering::SeqCst) {
            self.snapshot_with(Some(request.project_id()))
        } else {
            self.snapshot_with(None)
        }
    }

    fn cancel(&self, _key: &ScanKey) -> Result<bool, AppError> {
        Ok(false)
    }

    fn names(&self, keys: &[RepoKey]) -> Result<RepoNamesResult, AppError> {
        let revision = self.store.lock().unwrap().revision;
        let confirmed =
            |path: &str, name: &str| (repo_key(path).as_str().to_string(), name.to_string());
        let confirmed_names: Vec<(String, String)> = if self.confirmed_names {
            // Deliberately different from both the filesystem names and the
            // path order so a test can tell which key sorting used.
            vec![
                confirmed("/fixture/beta/zzz", "AlphaConfirmed"),
                confirmed("/fixture/beta/aaa", "Mike"),
                confirmed("/fixture/beta/mmm", "Zulu"),
            ]
        } else {
            Vec::new()
        };
        Ok(RepoNamesResult {
            project_revision: revision,
            bindings: Vec::new(),
            names: keys
                .iter()
                .map(|repo_key| RepoName {
                    repo_key: repo_key.clone(),
                    name: confirmed_names
                        .iter()
                        .find(|(key, _)| key == repo_key.as_str())
                        .map(|(_, name)| name.clone()),
                })
                .collect(),
            warnings: Vec::new(),
        })
    }

    fn drop_paths(&self, _paths: Vec<PathBuf>) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported())
    }

    fn update_expanded(
        &self,
        project_id: &str,
        expanded: bool,
    ) -> Result<ProjectSnapshot, AppError> {
        let mut store = self.store.lock().unwrap();
        let project = store
            .projects
            .iter_mut()
            .find(|project| project.project_id == project_id)
            .ok_or_else(unsupported)?;
        project.expanded = expanded;
        Self::bump(&mut store);
        drop(store);
        self.snapshot_with(None)
    }

    fn remove_project(&self, _project_id: &str) -> Result<ProjectSnapshot, AppError> {
        Err(unsupported())
    }

    fn scan_depth(&self) -> Result<u8, AppError> {
        Ok(3)
    }

    fn set_scan_depth(&self, depth: u8) -> Result<u8, AppError> {
        Ok(depth)
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn reorder_projects(&self, order: &[String]) -> Result<ProjectSnapshot, AppError> {
        if self.read_only {
            return Err(unsupported());
        }
        let mut store = self.store.lock().unwrap();
        if order.len() != store.projects.len()
            || order.iter().any(|id| {
                !store
                    .projects
                    .iter()
                    .any(|project| &project.project_id == id)
            })
        {
            return Err(unsupported());
        }
        let mut reordered = Vec::with_capacity(store.projects.len());
        for id in order {
            reordered.push(
                store
                    .projects
                    .iter()
                    .find(|project| &project.project_id == id)
                    .cloned()
                    .unwrap(),
            );
        }
        store.projects = reordered;
        Self::bump(&mut store);
        self.reorders.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.snapshot_with(None)
    }

    fn reorder_repositories(
        &self,
        project_id: &str,
        order: &[String],
    ) -> Result<ProjectSnapshot, AppError> {
        pass_gate(&self.reorder_gate);
        if self.fail_reorder.load(Ordering::SeqCst) {
            return Err(AppError::new(
                "",
                ErrorCode::StorageFailed,
                "fixture reorder rejected",
                true,
            ));
        }
        if self.read_only {
            return Err(unsupported());
        }
        let mut store = self.store.lock().unwrap();
        let repositories = store.trees.get_mut(project_id).ok_or_else(unsupported)?;
        if order.len() != repositories.len()
            || order
                .iter()
                .any(|id| !repositories.iter().any(|node| &node.repository_id == id))
        {
            return Err(unsupported());
        }
        let mut reordered = Vec::with_capacity(repositories.len());
        for id in order {
            reordered.push(
                repositories
                    .iter()
                    .find(|node| &node.repository_id == id)
                    .cloned()
                    .unwrap(),
            );
        }
        *repositories = reordered;
        Self::bump_tree(&mut store, project_id);
        self.reorders.fetch_add(1, Ordering::SeqCst);
        drop(store);
        self.snapshot_with(Some(project_id))
    }

    fn update_alias(
        &self,
        project_id: &str,
        alias: Option<String>,
    ) -> Result<ProjectSnapshot, AppError> {
        pass_gate(&self.alias_gate);
        if self.read_only {
            return Err(unsupported());
        }
        let mut store = self.store.lock().unwrap();
        let project = store
            .projects
            .iter_mut()
            .find(|project| project.project_id == project_id)
            .ok_or_else(unsupported)?;
        project.alias = alias;
        Self::bump(&mut store);
        drop(store);
        self.snapshot_with(None)
    }

    fn set_repository_hidden(
        &self,
        project_id: &str,
        repository_id: &str,
        hidden: bool,
    ) -> Result<ProjectSnapshot, AppError> {
        pass_gate(&self.hide_gate);
        if self.read_only {
            return Err(unsupported());
        }
        let mut store = self.store.lock().unwrap();
        let repositories = store.trees.get_mut(project_id).ok_or_else(unsupported)?;
        let repository = repositories
            .iter_mut()
            .find(|node| node.repository_id == repository_id)
            .ok_or_else(unsupported)?;
        repository.hidden = hidden;
        Self::bump_tree(&mut store, project_id);
        self.hides.fetch_add(1, Ordering::SeqCst);
        drop(store);
        pass_gate(&self.hide_reply_gate);
        if self.stale_hide_reply.load(Ordering::SeqCst) {
            return Err(AppError::new("", ErrorCode::StaleRequest, "Active repository changed", true));
        }
        self.snapshot_with(Some(project_id))
    }

    fn sidebar_sorts(&self) -> Result<BTreeMap<String, project_tree::RepoSort>, AppError> {
        pass_gate(&self.sort_read_gate);
        if self.fail_sort_read.load(Ordering::SeqCst) {
            return Err(AppError::new("", ErrorCode::StorageFailed, "Sidecar unreadable", true));
        }
        Ok(self.store.lock().unwrap().sorts.clone())
    }

    fn set_sidebar_sort(
        &self,
        project_path: &str,
        sort: project_tree::RepoSort,
    ) -> Result<(), AppError> {
        if self.read_only {
            return Err(unsupported());
        }
        self.store
            .lock()
            .unwrap()
            .sorts
            .insert(project_path.to_string(), sort);
        self.sort_writes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn unsupported() -> AppError {
    AppError::new("", ErrorCode::InvalidRequest, "fixture unsupported", false)
}

fn state_for(cx: &mut TestAppContext) -> Entity<AppState> {
    cx.new(|cx| AppState::new("initial".into(), Jobs::default(), cx))
}

fn mount_panel<'a>(
    cx: &'a mut TestAppContext,
    state: Entity<AppState>,
    backend: Arc<dyn ProjectTreeBackend>,
) -> (Entity<ProjectTreePanel>, &'a mut VisualTestContext) {
    cx.add_window_view(move |_, cx| ProjectTreePanel::new(state, Some(backend), cx))
}

fn leaked(selector: String) -> &'static str {
    Box::leak(selector.into_boxed_str())
}

fn redraw(cx: &mut VisualTestContext) {
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug selector {selector}"));
    cx.simulate_click(
        point(
            bounds.origin.x + px(4.0),
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    redraw(cx);
}

fn right_click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug selector {selector}"));
    cx.simulate_mouse_down(
        point(
            bounds.origin.x + px(4.0),
            bounds.origin.y + bounds.size.height / 2.0,
        ),
        MouseButton::Right,
        Modifiers::none(),
    );
    redraw(cx);
}

/// Move a left-button drag from one row's hitbox to another. GPUI starts a
/// drag after a pointer move beyond its threshold, then resolves the drop on
/// mouse-up over a hovered drop target.
fn drag(
    cx: &mut VisualTestContext,
    from: gpui::Bounds<gpui::Pixels>,
    to: gpui::Bounds<gpui::Pixels>,
) {
    cx.simulate_mouse_down(
        point(from.origin.x + px(8.0), from.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(from.origin.x + px(8.0), from.origin.y + px(16.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
}

fn body_focused(cx: &mut VisualTestContext, panel: &Entity<ProjectTreePanel>) -> bool {
    let focus = panel.read_with(cx, |panel, _| panel.body_focus_handle());
    cx.update(|window, _| focus.is_focused(window))
}

fn wait_for(
    cx: &mut VisualTestContext,
    panel: &Entity<ProjectTreePanel>,
    predicate: impl FnMut(&ProjectTreePanel) -> bool,
) {
    wait_for_stage(cx, panel, "unspecified", predicate);
}

/// `wait_for` names the stage so a hosted failure identifies the exact gate.
fn wait_for_stage(
    cx: &mut VisualTestContext,
    panel: &Entity<ProjectTreePanel>,
    stage: &'static str,
    mut predicate: impl FnMut(&ProjectTreePanel) -> bool,
) {
    for _ in 0..6000 {
        if panel.read_with(cx, |panel, _| predicate(panel)) {
            redraw(cx);
            return;
        }
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        redraw(cx);
        std::thread::sleep(Duration::from_millis(1));
    }
    panic!("panel condition was not reached: {stage}");
}

fn load(cx: &mut VisualTestContext, panel: &Entity<ProjectTreePanel>) {
    wait_for(cx, panel, |panel| panel.is_initialized());
}

#[gpui::test]
fn search_filters_projects_and_repositories_case_insensitively(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    click(cx, "treering-sidebar-search");
    cx.simulate_input("ALPHA");
    wait_for(cx, &panel, |panel| panel.query() == "ALPHA");

    assert!(
        cx.debug_bounds("treering-project-tree-project-project_a")
            .is_some()
    );
    assert!(
        cx.debug_bounds("treering-project-tree-project-project_b")
            .is_some()
    );
    assert!(
        cx.debug_bounds("treering-project-tree-repo-project_b-repo_b2")
            .is_some()
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        vec!["repo_b2".to_string()],
        "non-matching repositories must be filtered out"
    );

    cx.simulate_keystrokes("escape");
    wait_for(cx, &panel, |panel| panel.query().is_empty());
    assert!(
        cx.debug_bounds("treering-project-tree-repo-project_b-repo_b1")
            .is_some(),
        "Escape must restore the full tree"
    );
    assert!(
        cx.debug_bounds("treering-sidebar-search").is_some(),
        "the search field must stay mounted after Escape"
    );

    // A hidden row is still searchable: the group opens for the match and
    // Escape returns it to its stored collapsed state.
    click(cx, "treering-sidebar-search");
    cx.simulate_input("secret");
    wait_for(cx, &panel, |panel| panel.query() == "secret");
    assert!(
        cx.debug_bounds("treering-project-tree-hidden-group-project_b")
            .is_some()
    );
    assert!(
        cx.debug_bounds("treering-project-tree-hidden-repo-project_b-repo_b3")
            .is_some()
    );
    cx.simulate_keystrokes("escape");
    wait_for(cx, &panel, |panel| panel.query().is_empty());
    assert!(
        panel.read_with(cx, |panel, _| {
            !panel
                .visible_row_keys()
                .iter()
                .any(|key| key.starts_with("hidden-repo:"))
        }),
        "clearing the filter must not leave the hidden group force-expanded"
    );
}

#[gpui::test]
fn search_matches_paths_and_keeps_full_identities(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    click(cx, "treering-sidebar-search");
    cx.simulate_input("beta/aaa");
    wait_for(cx, &panel, |panel| panel.query() == "beta/aaa");
    assert!(
        cx.debug_bounds("treering-project-tree-repo-project_b-repo_b2")
            .is_some()
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        vec!["repo_b2".to_string()]
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_project_ids()),
        vec!["project_b".to_string()],
        "a path-only match must not show unrelated projects"
    );
}

#[gpui::test]
fn alt_arrows_reorder_projects_and_survive_restart(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store.clone());
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);

    right_click(cx, "treering-project-tree-project-project_b");
    wait_for(cx, &panel, |panel| {
        panel.selected_row_is_project("project_b")
    });
    cx.simulate_keystrokes("alt-up");
    wait_for(cx, &panel, |panel| {
        panel
            .project_order()
            .first()
            .is_some_and(|id| id == "project_b")
    });
    wait_for(cx, &panel, |panel| panel.state_settled());

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(panel);
    drop(backend);

    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.project_order()),
        vec!["project_b".to_string(), "project_a".to_string()],
        "project order must survive a restart"
    );
}

#[gpui::test]
fn dragged_project_orders_between_rows_and_persists(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store.clone());
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    let from = cx
        .debug_bounds("treering-project-tree-project-project_a")
        .expect("source project");
    let to = cx
        .debug_bounds("treering-project-tree-project-project_b")
        .expect("target project");
    cx.simulate_mouse_down(
        point(from.origin.x + px(8.0), from.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(from.origin.x + px(8.0), from.origin.y + px(16.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .project_order()
                .first()
                .is_some_and(|id| id == "project_a")
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.project_order()),
        vec!["project_a".to_string(), "project_b".to_string()],
        "dropping a project onto a row inserts it at that row's position"
    );

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(panel);
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.project_order()),
        vec!["project_a".to_string(), "project_b".to_string()],
        "the dragged project order must survive a restart"
    );
}

#[gpui::test]
fn dragged_repository_orders_manual_and_survives_restart(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store.clone());
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    // Drag handlers only mount after the sidebar has read the sort file and
    // can render the Manual repository rows. Drag on the init signal alone
    // races that delivery.
    wait_for_stage(cx, &panel, "repository drag readiness", |panel| {
        panel.repository_drag_ready("project_b")
    });

    let from = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b2")
        .expect("source repository");
    let to = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b1")
        .expect("target repository");
    drag(cx, from, to);
    wait_for_stage(cx, &panel, "dragged repository order settled", |panel| {
        panel.state_settled()
            && panel
                .visible_repository_ids("project_b")
                .first()
                .is_some_and(|id| id == "repo_b2")
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.repository_sort("project_b")),
        project_tree::RepoSort::Manual,
        "dragging is a Manual-mode operation"
    );

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(panel);

    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    wait_for_stage(cx, &panel, "restarted repository rows", |panel| {
        !panel.visible_repository_ids("project_b").is_empty()
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        vec![
            "repo_b2".to_string(),
            "repo_b1".to_string(),
            "repo_b4".to_string()
        ],
        "the manual repository order must survive a restart"
    );
}

/// Regression: a drag that starts before the sidebar has delivered the sort
/// file used to be a silent no-op, and the test then waited for an order that
/// never arrived. Only the readiness gate that mirrors the render-time
/// `sorting == Manual` condition may arm the drag.
#[gpui::test]
fn dragged_repository_waits_for_a_loaded_manual_mode_before_it_can_start(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store.clone());
    let (reading, release) = hold_gate(&backend.sort_read_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    reading.recv_timeout(Duration::from_secs(3)).unwrap();

    assert!(
        !panel.read_with(cx, |panel, _| panel.repository_drag_ready("project_b")),
        "rows must not be draggable while the sort mode is still unknown"
    );
    let from = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b2")
        .expect("source repository");
    let to = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b1")
        .expect("target repository");
    drag(cx, from, to);
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(
        backend.reorders.load(Ordering::SeqCst),
        0,
        "a drag before the sort mode arrives must not reorder repositories"
    );
    assert!(
        panel.read_with(cx, |panel, _| !panel.sorts_loaded()),
        "the refused drag must not invent a Manual mode"
    );

    release.send(()).unwrap();
    wait_for_stage(cx, &panel, "sort mode delivered", |panel| {
        panel.repository_drag_ready("project_b")
    });
    let from = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b2")
        .expect("source repository");
    let to = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b1")
        .expect("target repository");
    drag(cx, from, to);
    wait_for_stage(cx, &panel, "regression drag settled", |panel| {
        panel.state_settled()
            && panel
                .visible_repository_ids("project_b")
                .first()
                .is_some_and(|id| id == "repo_b2")
    });
    assert_eq!(backend.reorders.load(Ordering::SeqCst), 1);
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        vec![
            "repo_b2".to_string(),
            "repo_b1".to_string(),
            "repo_b4".to_string()
        ]
    );
}

#[gpui::test]
fn name_and_full_path_sorting_use_only_confirmed_names(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend_with_confirmed_names(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        panel.names_settled()
            && panel
                .visible_repository_names("project_b")
                .contains(&"Zulu".to_string())
    });

    // In Name mode the rows change order but keep their full identities.
    let before = panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b"));
    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-sort-name-project_b");
    wait_for(cx, &panel, |panel| {
        panel.repository_sort("project_b") == project_tree::RepoSort::Name
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        before,
        "Name sorting is a view over the same full identities"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_names("project_b")),
        vec![
            "AlphaConfirmed".to_string(),
            "Mike".to_string(),
            "Zulu".to_string()
        ],
        "Name sorting must use confirmed names, not the filesystem order"
    );
    wait_for(cx, &panel, |panel| panel.state_settled());

    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-sort-full-path-project_b");
    wait_for(cx, &panel, |panel| {
        panel.repository_sort("project_b") == project_tree::RepoSort::FullPath
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_names("project_b")),
        vec![
            "Mike".to_string(),
            "Zulu".to_string(),
            "AlphaConfirmed".to_string()
        ],
        "full path sorting orders by the absolute display path (/aaa, /mmm, /zzz)"
    );
}

#[gpui::test]
fn repository_rows_reorder_with_alt_arrows_in_manual_mode(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store.clone());
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend);
    load(cx, &panel);

    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    wait_for(cx, &panel, |panel| {
        panel.selected_row_is_repository("project_b", "repo_b2")
    });
    cx.simulate_keystrokes("alt-up");
    wait_for(cx, &panel, |panel| {
        panel
            .visible_repository_ids("project_b")
            .first()
            .is_some_and(|id| id == "repo_b2")
    });
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.repository_sort("project_b")),
        project_tree::RepoSort::Manual,
        "Alt+arrow must stay in Manual mode"
    );

    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(panel);
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        !panel.visible_repository_ids("project_b").is_empty()
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        vec![
            "repo_b2".to_string(),
            "repo_b1".to_string(),
            "repo_b4".to_string()
        ],
        "the keyboard repository order must survive a restart"
    );
}

#[gpui::test]
fn hiding_moves_a_repository_into_the_hidden_group_and_restore_brings_it_back(
    cx: &mut TestAppContext,
) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend);
    load(cx, &panel);

    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    wait_for(cx, &panel, |panel| {
        panel
            .hidden_repository_ids("project_b")
            .contains(&"repo_b2".to_string())
    });
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert!(
        cx.debug_bounds("treering-project-tree-hidden-group-project_b")
            .is_some(),
        "a hidden group must appear"
    );
    click(cx, "treering-project-tree-hidden-group-project_b");
    wait_for(cx, &panel, |panel| panel.hidden_group_expanded("project_b"));
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.hidden_group_total("project_b")),
        2,
        "the group count includes the pre-existing and newly hidden repositories"
    );
    assert!(
        cx.debug_bounds("treering-project-tree-hidden-repo-project_b-repo_b2")
            .is_some()
    );

    // A hidden row must not open even if an old action still targets it.
    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test("project_b", "repo_b2", cx);
    });
    cx.run_until_parked();
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        PathBuf::from("initial"),
        "a hidden repository must never open"
    );

    click(cx, "treering-project-tree-restore-project_b-repo_b2");
    wait_for(cx, &panel, |panel| {
        !panel
            .hidden_repository_ids("project_b")
            .contains(&"repo_b2".to_string())
    });
    wait_for(cx, &panel, |panel| panel.state_settled());
}

#[gpui::test]
fn rename_sets_an_alias_and_clearing_it_restores_the_folder_name(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-rename-project_b");
    assert!(
        !body_focused(cx, &panel),
        "opening Rename must put focus in the alias field"
    );
    // The editor starts with the current display name "Beta"; clear it and
    // type a replacement.
    cx.simulate_keystrokes("backspace backspace backspace backspace");
    cx.simulate_input("Preferred");
    cx.simulate_keystrokes("enter");
    wait_for(cx, &panel, |panel| {
        panel
            .alias("project_b")
            .is_some_and(|alias| alias == "Preferred")
    });
    wait_for(cx, &panel, |panel| panel.state_settled());

    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-rename-project_b");
    // "Preferred" is 9 characters; clearing the field commits None.
    cx.simulate_keystrokes(
        "backspace backspace backspace backspace backspace backspace backspace backspace backspace enter",
    );
    wait_for(cx, &panel, |panel| panel.alias("project_b").is_none());
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert!(
        body_focused(cx, &panel),
        "saving an alias must return keyboard focus to the row list"
    );
    assert!(
        panel.read_with(cx, |panel, _| !panel.alias_editor_open()),
        "the alias editor must close after the save settles"
    );
}

#[gpui::test]
fn keyboard_navigation_moves_over_visible_rows_and_opens_repositories(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend);
    load(cx, &panel);

    click(cx, "treering-sidebar-search");
    cx.simulate_keystrokes("escape");
    assert!(
        body_focused(cx, &panel),
        "Escape from an empty search must move focus to the row list"
    );
    cx.simulate_keystrokes("down right down");
    wait_for(cx, &panel, |panel| {
        panel.selected_row_is_repository("project_b", "repo_b1")
    });
    cx.simulate_keystrokes("enter");
    wait_for(cx, &panel, |panel| {
        panel.pending_open_repository_for_test().is_none()
    });
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        PathBuf::from("/fixture/beta/zzz"),
        "Enter must open the exact repository selected by the keyboard"
    );
    assert!(body_focused(cx, &panel), "focus must stay in the sidebar");
}

#[gpui::test]
fn filtered_navigation_keeps_exact_repository_identity(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    click(cx, "treering-sidebar-search");
    cx.simulate_input("zeta");
    wait_for(cx, &panel, |panel| panel.query() == "zeta");
    click(cx, "treering-project-tree-body");
    cx.simulate_keystrokes("down down");
    wait_for(cx, &panel, |panel| {
        panel.selected_row_is_repository("project_b", "repo_b1")
    });
    assert!(
        panel.read_with(cx, |panel, _| {
            panel.selected_row_is_repository("project_b", "repo_b1")
        }),
        "the filtered view must retain the full repository identity"
    );
}

#[gpui::test]
fn read_only_sidebars_offer_search_but_refuse_organization_writes(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::backend_read_only(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);

    assert!(
        cx.debug_bounds("treering-sidebar-search").is_some(),
        "read-only browsing must still allow filtering"
    );
    // A read-only project menu explains that changes are disabled and never
    // paints the rename or sort actions.
    right_click(cx, "treering-project-tree-project-project_b");
    assert!(
        cx.debug_bounds("treering-project-tree-rename-project_b")
            .is_none(),
        "a read-only window must not offer rename"
    );
    assert!(
        cx.debug_bounds("treering-project-tree-sort-name-project_b")
            .is_none(),
        "a read-only window must not offer sort changes"
    );
    // A read-only repository menu must not offer hiding.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    assert!(
        cx.debug_bounds("treering-project-tree-hide-repo_b2")
            .is_none(),
        "a read-only window must not hide repositories"
    );
    // Keyboard reordering is refused without changing the store.
    click(cx, "treering-project-tree-project-project_b");
    cx.simulate_keystrokes("alt-up");
    cx.run_until_parked();
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.project_order()),
        vec!["project_b".to_string(), "project_a".to_string()],
        "read-only organization must not change project order"
    );
}

const FRESH_HOME_ENV: &str = "TREERING_SIDEBAR_FRESH_HOME";
const FRESH_TEST: &str = "fresh_environment_shows_search_without_persistence";

#[gpui::test]
fn fresh_environment_shows_search_without_persistence(cx: &mut TestAppContext) {
    // A genuinely fresh profile needs a temporary HOME and application data
    // directory with nothing saved. Re-exec this test with the isolated
    // environment so the parent process (and parallel tests) never see a
    // changed HOME. This mirrors the existing mounted-sidebar child harness.
    if std::env::var_os(FRESH_HOME_ENV).is_none() {
        let home = TempDir::new("fresh-home");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", FRESH_TEST])
            .env(FRESH_HOME_ENV, &home.path)
            .env("HOME", &home.path)
            .env("XDG_DATA_HOME", home.path.join("xdg-data"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "fresh sidebar child: {stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let home = PathBuf::from(std::env::var_os(FRESH_HOME_ENV).unwrap());
    assert_eq!(
        home.parent(),
        Some(
            std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .as_path()
        ),
        "the child HOME must be a canonical temporary directory"
    );
    assert_eq!(
        std::env::var_os("HOME").as_deref(),
        Some(home.as_os_str()),
        "the child HOME must be the isolated temporary directory"
    );
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .expect("child XDG_DATA_HOME")
        .join("io.github.bigtomcat6.treering");
    assert!(data.starts_with(&home));
    assert!(
        !data.exists(),
        "a fresh environment starts with no application data directory"
    );

    let backend = Arc::new(project_tree::CoreBackend::new(data.clone()));
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    assert!(
        cx.debug_bounds("treering-sidebar-search").is_some(),
        "a fresh environment must still offer search"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.project_count()),
        0,
        "a fresh environment has no projects"
    );
    click(cx, "treering-sidebar-search");
    cx.simulate_input("nothing");
    cx.simulate_keystrokes("escape");
    assert!(panel.read_with(cx, |panel, _| panel.query().is_empty()));
    assert!(
        !data.join("sidebar-v1").exists(),
        "searching a fresh environment must not write preference storage"
    );
}

fn fixture_git(dir: &std::path::Path, args: &[&str]) -> String {
    let executable = std::env::var_os("TEST_GIT").unwrap_or_else(|| "git".into());
    let output = std::process::Command::new(executable)
        .current_dir(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("HOME", dir)
        .env("XDG_CONFIG_HOME", dir.join(".config"))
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

fn init_fixture_repo(path: &std::path::Path, label: &str) {
    std::fs::create_dir_all(path).unwrap();
    fixture_git(path, &["init", "-q", "-b", "main"]);
    std::fs::write(path.join("tracked.txt"), b"one\n").unwrap();
    fixture_git(path, &["add", "tracked.txt"]);
    fixture_git(
        path,
        &["-c", "commit.gpgsign=false", "commit", "-q", "-m", label],
    );
}

#[gpui::test]
fn real_core_persists_order_alias_hide_and_sort_across_restart(cx: &mut TestAppContext) {
    let temp = TempDir::new("core-persist");
    let data = temp.path.join("data");
    let beta = temp.path.join("beta");
    let alpha = temp.path.join("alpha");
    init_fixture_repo(&beta.join("one"), "one");
    init_fixture_repo(&beta.join("two"), "two");
    init_fixture_repo(&alpha, "alpha");

    // Register both folders through one real service; the panel will load the
    // saved list on mount. Registration is not the subject of this test, so a
    // worker-backed backend is not needed.
    {
        let registration = project_tree::CoreBackend::new(data.clone());
        registration.add_path(beta.clone()).expect("add beta");
        registration.add_path(alpha.clone()).expect("add alpha");
    }

    let backend: Arc<dyn ProjectTreeBackend> =
        Arc::new(project_tree::CoreBackend::new(data.clone()));
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend.clone());
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        panel.state_settled() && panel.project_count() == 2
    });
    let beta_id = panel.read_with(cx, |panel, _| {
        panel.project_id_by_name("beta").expect("beta project id")
    });
    wait_for(cx, &panel, |panel| {
        !panel.visible_repository_ids(&beta_id).is_empty()
            && !panel
                .visible_repository_ids(&panel.project_id_by_name("alpha").expect("alpha project"))
                .is_empty()
    });
    let alpha_id = panel.read_with(cx, |panel, _| {
        panel.project_id_by_name("alpha").expect("alpha project id")
    });
    assert_ne!(beta_id, alpha_id);

    // Move beta above alpha with the keyboard and wait for the real store save.
    right_click(
        cx,
        leaked(format!("treering-project-tree-project-{beta_id}")),
    );
    wait_for(cx, &panel, |panel| panel.selected_row_is_project(&beta_id));
    cx.simulate_keystrokes("alt-up");
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .project_order()
                .first()
                .is_some_and(|id| id == &beta_id)
    });

    // Rename beta, then hide one of its repositories.
    right_click(
        cx,
        leaked(format!("treering-project-tree-project-{beta_id}")),
    );
    click(
        cx,
        leaked(format!("treering-project-tree-rename-{beta_id}")),
    );
    cx.simulate_keystrokes("backspace backspace backspace backspace");
    cx.simulate_input("Renamed");
    cx.simulate_keystrokes("enter");
    wait_for(cx, &panel, |panel| {
        panel.alias(&beta_id).as_deref() == Some("Renamed")
    });
    wait_for(cx, &panel, |panel| panel.state_settled());

    let repository_id = panel.read_with(cx, |panel, _| {
        panel
            .visible_repository_ids(&beta_id)
            .into_iter()
            .next()
            .expect("beta repository")
    });
    let repository_key = panel.read_with(cx, |panel, _| {
        panel
            .repository_key(&beta_id, &repository_id)
            .expect("repository key")
    });
    right_click(
        cx,
        leaked(format!(
            "treering-project-tree-repo-{beta_id}-{repository_id}"
        )),
    );
    click(
        cx,
        leaked(format!("treering-project-tree-hide-{repository_id}")),
    );
    wait_for(cx, &panel, |panel| {
        panel
            .hidden_repository_ids(&beta_id)
            .contains(&repository_id)
    });
    wait_for(cx, &panel, |panel| panel.state_settled());

    // Persist the Name sort mode in the feature-owned sidebar file.
    right_click(
        cx,
        leaked(format!("treering-project-tree-project-{beta_id}")),
    );
    click(
        cx,
        leaked(format!("treering-project-tree-sort-name-{beta_id}")),
    );
    wait_for(cx, &panel, |panel| {
        panel.repository_sort(&beta_id) == project_tree::RepoSort::Name
    });
    wait_for(cx, &panel, |panel| panel.state_settled());

    // Restart: a new backend over the same data directory must load all four.
    // Core project ids are per-process, so restart identity is the stored root
    // (visible here through its display name).
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    drop(panel);
    drop(backend);

    let backend = Arc::new(project_tree::CoreBackend::new(data));
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend);
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        panel.state_settled() && panel.project_count() == 2
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel
            .project_display_order()
            .first()
            .cloned()),
        Some("Renamed".to_string()),
        "the stored project order and alias must survive a real restart"
    );
    let beta_id = panel.read_with(cx, |panel, _| {
        panel.project_id_by_name("beta").expect("reloaded beta")
    });
    wait_for(cx, &panel, |panel| {
        !panel.visible_repository_ids(&beta_id).is_empty()
    });
    assert!(
        panel.read_with(cx, |panel, _| panel
            .hidden_repository_keys(&beta_id)
            .contains(&repository_key)),
        "the hidden flag must survive a real restart"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.repository_sort(&beta_id)),
        project_tree::RepoSort::Name,
        "the per-project repository sort must survive a real restart"
    );
}

// ---------------------------------------------------------------------------
// Review-fix coverage: serialized sidebar writes, hide/open coherence, search
// inventory discovery, Manual-only reordering, and bounded preference storage.
// ---------------------------------------------------------------------------

fn hold_gate(
    gate: &Mutex<Option<(Sender<()>, Receiver<()>)>>,
) -> (Receiver<()>, Sender<()>) {
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *gate.lock().unwrap_or_else(|poison| poison.into_inner()) =
        Some((started_tx, release_rx));
    (started_rx, release_tx)
}

#[gpui::test]
fn alias_commit_waits_for_an_in_flight_hide_and_settles_the_same_editor(
    cx: &mut TestAppContext,
) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let fake = backend.clone();
    let (started, release) = hold_gate(&fake.hide_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);

    // Start a hide that stays blocked inside the worker.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    started
        .recv_timeout(Duration::from_secs(3))
        .expect("hide worker reached its gate");
    assert!(
        panel.read_with(cx, |panel, _| panel.state_inflight_for_test()),
        "the hide owns the shared state slot"
    );

    // A rename committed while the hide is in flight must be refused, not
    // replace the hide callback and wedge both operations.
    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-rename-project_b");
    cx.simulate_keystrokes("backspace backspace backspace backspace");
    cx.simulate_input("Blocked");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(
        panel.read_with(cx, |panel, _| panel.alias_editor_open()),
        "the refused rename must keep its editor open for a later retry"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.alias("project_b")),
        None,
        "a refused rename must not reach the backend"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel.state_inflight_for_test()),
        "the hide must still own the shared state slot"
    );

    // Releasing the hide settles it and only then frees the slot.
    release.send(()).unwrap();
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .hidden_repository_ids("project_b")
                .contains(&"repo_b2".to_string())
    });
    assert!(
        panel.read_with(cx, |panel, _| panel.alias_editor_open()),
        "the originating editor is still open after the hide settles"
    );

    // Retrying the same open editor now succeeds and settles its own callback.
    click(cx, "treering-project-tree-alias-save-project_b");
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel.alias("project_b").is_some_and(|alias| alias == "Blocked")
    });
    assert!(
        panel.read_with(cx, |panel, _| !panel.alias_editor_open()),
        "the originating editor must close after its own save settles"
    );
}

#[gpui::test]
fn hide_alias_reverse_arrival_order_settles_without_wedging(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let fake = backend.clone();
    let (started, release) = hold_gate(&fake.alias_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);

    // Start an alias save that stays blocked inside the worker.
    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-rename-project_b");
    cx.simulate_keystrokes("backspace backspace backspace backspace");
    cx.simulate_input("Saved");
    cx.simulate_keystrokes("enter");
    started
        .recv_timeout(Duration::from_secs(3))
        .expect("alias worker reached its gate");
    assert!(
        panel.read_with(cx, |panel, _| panel.state_inflight_for_test()),
        "the alias save owns the shared state slot"
    );

    // A hide requested while the alias is saving must be refused; otherwise
    // it would replace the alias callback and wedge the slot.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    let hide_bounds = cx
        .debug_bounds("treering-project-tree-hide-repo_b2")
        .expect("hide action");
    cx.simulate_click(
        point(
            hide_bounds.origin.x + px(4.0),
            hide_bounds.origin.y + hide_bounds.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    redraw(cx);
    assert!(
        panel.read_with(cx, |panel, _| panel.hidden_repository_ids("project_b")
            .iter()
            .all(|id| id != "repo_b2")),
        "a hide must not run while the alias save owns the slot"
    );

    release.send(()).unwrap();
    wait_for(cx, &panel, |panel| {
        panel.state_settled() && panel.alias("project_b").is_some_and(|alias| alias == "Saved")
    });
    assert!(
        panel.read_with(cx, |panel, _| !panel.alias_editor_open()),
        "the originating alias editor settles"
    );

    // The refused hide can now run.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .hidden_repository_ids("project_b")
                .contains(&"repo_b2".to_string())
    });
}

#[gpui::test]
fn hide_cancels_a_blocked_open_of_the_same_repository(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let fake = backend.clone();
    let (started, release) = hold_gate(&fake.open_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend.clone());
    load(cx, &panel);

    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test("project_b", "repo_b2", cx);
    });
    started
        .recv_timeout(Duration::from_secs(3))
        .expect("open worker reached its gate");
    assert_eq!(
        panel.read_with(cx, |panel, _| panel
            .pending_open_repository_for_test()),
        Some(("project_b".to_string(), "repo_b2".to_string()))
    );

    // Hiding the same row while its open is still in flight must cancel only
    // that exact pending open instead of letting it publish later.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .hidden_repository_ids("project_b")
                .contains(&"repo_b2".to_string())
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel
            .pending_open_repository_for_test()),
        None,
        "hiding the target cancels the matching pending open"
    );

    release.send(()).unwrap();
    for _ in 0..40 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        PathBuf::from("initial"),
        "a canceled open must not publish after the row became hidden"
    );
    assert!(
        panel.read_with(cx, |panel, _| {
            let hidden = panel.hidden_repository_ids("project_b");
            hidden.contains(&"repo_b2".to_string()) && hidden.contains(&"repo_b3".to_string())
        }),
        "the row stays hidden"
    );
}

#[gpui::test]
fn hide_leaves_an_unrelated_blocked_open_untouched(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let fake = backend.clone();
    let (started, release) = hold_gate(&fake.open_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend.clone());
    load(cx, &panel);

    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test("project_b", "repo_b1", cx);
    });
    started
        .recv_timeout(Duration::from_secs(3))
        .expect("open worker reached its gate");

    // Hiding a different row must leave the unrelated pending open intact.
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel
                .hidden_repository_ids("project_b")
                .contains(&"repo_b2".to_string())
    });
    assert_eq!(
        panel.read_with(cx, |panel, _| panel
            .pending_open_repository_for_test()),
        Some(("project_b".to_string(), "repo_b1".to_string())),
        "an unrelated open keeps its pending identity"
    );

    release.send(()).unwrap();
    wait_for(cx, &panel, |panel| {
        panel.pending_open_repository_for_test().is_none()
    });
    redraw(cx);
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        PathBuf::from("/fixture/beta/zzz"),
        "the unrelated open still publishes"
    );
}

#[gpui::test]
fn hiding_the_currently_requested_repository_is_refused(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend.clone());
    load(cx, &panel);

    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test("project_b", "repo_b1", cx);
    });
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        PathBuf::from("/fixture/beta/zzz")
    );

    right_click(cx, "treering-project-tree-repo-project_b-repo_b1");
    click(cx, "treering-project-tree-hide-repo_b1");
    cx.run_until_parked();
    assert_eq!(
        panel.read_with(cx, |panel, _| panel
            .hidden_repository_ids("project_b")),
        vec!["repo_b3".to_string()],
        "the displayed repository must not be hidden from under the open reader"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel
            .notice_text_for_test()
            .is_some_and(|text| text.contains("currently open"))),
        "the refusal must explain that the open repository is the reason"
    );
}

#[gpui::test]
fn real_core_rechecks_hidden_state_before_the_open_binding(cx: &mut TestAppContext) {
    use treering_core::service::project_tree_test_support::{active_snapshot, before_open};

    let temp = TempDir::new("core-hidden-open");
    let data = temp.path.join("data");
    let beta = temp.path.join("beta");
    init_fixture_repo(&beta.join("one"), "one");
    init_fixture_repo(&beta.join("two"), "two");
    {
        let registration = project_tree::CoreBackend::new(data.clone());
        registration.add_path(beta.clone()).expect("add beta");
    }
    let backend = Arc::new(project_tree::CoreBackend::new(data.clone()));
    let service = backend.service_for_test();
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend.clone());
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        panel.state_settled() && panel.project_count() == 1
    });
    let beta_id = panel.read_with(cx, |panel, _| {
        panel.project_id_by_name("beta").expect("beta project")
    });
    wait_for(cx, &panel, |panel| {
        panel.visible_repository_ids(&beta_id).len() >= 2
    });

    // Open one leaf so the registry has a known previous binding.
    let first = panel.read_with(cx, |panel, _| {
        panel.visible_repository_ids(&beta_id)[0].clone()
    });
    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test(&beta_id, &first, cx);
    });
    wait_for(cx, &panel, |panel| {
        panel.pending_open_repository_for_test().is_none()
    });
    let first_scope = active_snapshot(&service).expect("active snapshot");
    assert!(first_scope.0.is_some(), "the first leaf is the active binding");

    // Block the next worker before its lease, then hide the target row while
    // it is waiting. Core admission must reject it and keep the old binding.
    let second = panel.read_with(cx, |panel, _| {
        panel
            .visible_repository_ids(&beta_id)
            .into_iter()
            .find(|id| *id != first)
            .expect("second leaf")
    });
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    before_open(&service, move || {
        let _ = entered_tx.send(());
        let _ = release_rx.recv_timeout(Duration::from_secs(5));
    });
    panel.update(cx, |panel, cx| {
        panel.open_repository_for_test(&beta_id, &second, cx);
    });
    entered_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("second open reached the pre-lease gate");

    right_click(
        cx,
        leaked(format!(
            "treering-project-tree-repo-{beta_id}-{second}"
        )),
    );
    click(cx, leaked(format!("treering-project-tree-hide-{second}")));
    wait_for(cx, &panel, |panel| {
        panel.state_settled()
            && panel.hidden_repository_ids(&beta_id).contains(&second)
    });

    release_tx.send(()).unwrap();
    wait_for(cx, &panel, |panel| panel.state_settled());
    for _ in 0..80 {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    let after = active_snapshot(&service).expect("active snapshot after hide");
    assert_eq!(
        after.1, first_scope.1,
        "a hidden target must not replace the admitted registry binding"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.requested_path().to_path_buf()),
        first_scope.0.unwrap(),
        "the view stays on the previously open repository"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.pending_open_repository_for_test()),
        None,
        "the canceled pending open is cleared"
    );
}

#[gpui::test]
fn search_requests_collapsed_cached_inventories_without_changing_expansion(
    cx: &mut TestAppContext,
) {
    let store = Fake::store();
    // Collapse both projects so their cached trees are not part of the
    // initial snapshot, modelling a restart where only expanded projects
    // were loaded.
    {
        let mut state = store.lock().unwrap();
        for project in state.projects.iter_mut() {
            project.expanded = false;
        }
        Fake::bump(&mut state);
    }
    let backend = Fake::instance(store);
    let fake = backend.clone();
    fake.initial_tree.store(false, Ordering::SeqCst);
    fake.scan_returns_tree.store(true, Ordering::SeqCst);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    wait_for(cx, &panel, |panel| {
        panel.state_settled() && panel.is_initialized()
    });
    assert!(
        panel.read_with(cx, |panel, _| panel
            .visible_repository_ids("project_b"))
            .is_empty(),
        "a collapsed project starts without loaded leaf rows"
    );

    // Typing a query that should match a collapsed project's repositories
    // requests that project's missing inventory without expanding it.
    click(cx, "treering-sidebar-search");
    cx.simulate_input("second");
    for _ in 0..6000 {
        let state = panel.read_with(cx, |panel, _| {
            (
                panel.query().to_string(),
                panel.visible_repository_ids("project_a"),
                panel.inventory_state_for_test(),
                panel.notice_text_for_test(),
            )
        });
        if state.0 == "second" && state.1.contains(&"repo_a1".to_string()) {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        redraw(cx);
        std::thread::sleep(Duration::from_millis(1));
    }
    let probe = panel.read_with(cx, |panel, _| {
        (
            panel.query().to_string(),
            panel.visible_repository_ids("project_a"),
            panel.inventory_state_for_test(),
            panel.notice_text_for_test(),
        )
    });
    assert!(
        probe.0 == "second" && probe.1.contains(&"repo_a1".to_string()),
        "search did not discover the collapsed inventory: {probe:?}"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel
            .visible_repository_names("project_a"))
            .contains(&"second".to_string()),
        "the matching collapsed project's inventory is requested off the UI thread"
    );
    assert!(
        fake.tree_loads.load(Ordering::SeqCst) >= 1,
        "the panel must request the missing cached inventory through the job path"
    );
    assert!(
        !panel.read_with(cx, |panel, _| panel
            .is_expanded_for_test("project_a")),
        "search discovery must not persist or change expansion"
    );

    cx.simulate_keystrokes("escape");
    wait_for(cx, &panel, |panel| panel.query().is_empty());
    assert!(
        !panel.read_with(cx, |panel, _| panel
            .is_expanded_for_test("project_a")),
        "clearing the query must not leave the project expanded"
    );
    assert!(
        !panel.read_with(cx, |panel, _| panel
            .visible_row_keys())
            .iter()
            .any(|row| row.starts_with("repo:project_a:")),
        "the collapsed row hides its loaded inventory again after the query clears"
    );
}

#[gpui::test]
fn search_discovers_hidden_rows_in_matching_collapsed_projects(cx: &mut TestAppContext) {
    let store = Fake::store();
    {
        let mut state = store.lock().unwrap();
        for project in state.projects.iter_mut() {
            project.expanded = false;
        }
        Fake::bump(&mut state);
    }
    let backend = Fake::instance(store);
    let fake = backend.clone();
    fake.initial_tree.store(false, Ordering::SeqCst);
    fake.scan_returns_tree.store(true, Ordering::SeqCst);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    wait_for(cx, &panel, |panel| panel.state_settled());

    click(cx, "treering-sidebar-search");
    cx.simulate_input("secret");
    // The inventory arrives asynchronously; inspect actual panel state instead
    // of assuming it already landed when the query observer runs.
    for _ in 0..6000 {
        if panel.read_with(cx, |panel, _| {
            panel.query() == "secret"
                && panel
                    .hidden_repository_ids("project_b")
                    .contains(&"repo_b3".to_string())
        }) {
            break;
        }
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        redraw(cx);
        std::thread::sleep(Duration::from_millis(1));
    }
    let probe = panel.read_with(cx, |panel, _| {
        (
            panel.query().to_string(),
            panel.inventory_state_for_test(),
            panel.hidden_repository_ids("project_b"),
            panel.visible_row_keys(),
            panel.notice_text_for_test(),
        )
    });
    assert!(
        probe.0 == "secret" && probe.2.contains(&"repo_b3".to_string()),
        "the hidden inventory did not load for the active query: {probe:?}"
    );
    assert!(
        panel.read_with(cx, |panel, _| panel
            .visible_row_keys())
            .iter()
            .any(|row| row == "hidden-repo:project_b:repo_b3"),
        "a matching hidden repository inside a collapsed project is discovered"
    );
}

#[gpui::test]
fn repository_reorder_is_refused_in_derived_sort_modes_without_a_mode_write(
    cx: &mut TestAppContext,
) {
    let store = Fake::store();
    let backend = Fake::instance(store);
    let fake = backend.clone();
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    wait_for(cx, &panel, |panel| panel.state_settled());

    for expected in [project_tree::RepoSort::Name] {
        right_click(cx, "treering-project-tree-project-project_b");
        click(cx, "treering-project-tree-sort-name-project_b");
        wait_for(cx, &panel, |panel| {
            panel.repository_sort("project_b") == expected && panel.state_settled()
        });
        let before = panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b"));
        let writes = fake.sort_writes.load(Ordering::SeqCst);
        assert!(
            writes > 0,
            "the explicit sort transition still writes the mode file"
        );

        // Select the repository row, then try to reorder it. Name is a
        // derived view, not an order, so this must be refused.
        right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
        wait_for(cx, &panel, |panel| {
            panel.selected_row_is_repository("project_b", "repo_b2")
        });
        cx.simulate_keystrokes("alt-up");
        wait_for(cx, &panel, |panel| panel.state_settled());
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
            before,
            "a derived sort mode must not produce a different repository order"
        );
        assert_eq!(
            panel.read_with(cx, |panel, _| panel.repository_sort("project_b")),
            expected,
            "the derived mode is unchanged"
        );
        assert_eq!(
            fake.sort_writes.load(Ordering::SeqCst),
            writes,
            "refused reorder must not rewrite the stored mode"
        );
        assert!(
            panel.read_with(cx, |panel, _| panel
                .notice_text_for_test()
                .is_some_and(|text| text.contains("Manual"))),
            "the refusal must explain that reordering needs Manual mode"
        );
    }

    // Dragging in derived mode is refused the same way.
    right_click(cx, "treering-project-tree-project-project_b");
    click(cx, "treering-project-tree-sort-full-path-project_b");
    wait_for(cx, &panel, |panel| {
        panel.repository_sort("project_b") == project_tree::RepoSort::FullPath && panel.state_settled()
    });
    let before = panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b"));
    let from = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b2")
        .expect("source repository");
    let to = cx
        .debug_bounds("treering-project-tree-repo-project_b-repo_b1")
        .expect("target repository");
    cx.simulate_mouse_down(
        point(from.origin.x + px(8.0), from.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(from.origin.x + px(8.0), from.origin.y + px(16.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_move(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        Some(MouseButton::Left),
        Modifiers::none(),
    );
    cx.simulate_mouse_up(
        point(to.origin.x + px(8.0), to.origin.y + px(8.0)),
        MouseButton::Left,
        Modifiers::none(),
    );
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.visible_repository_ids("project_b")),
        before,
        "a drag in a derived mode must not reorder rows"
    );
    assert_eq!(
        panel.read_with(cx, |panel, _| panel.repository_sort("project_b")),
        project_tree::RepoSort::FullPath,
        "the drag must not silently switch to Manual"
    );
}

const SIDEBAR_PREFERENCES_MAX_BYTES: usize = 256 * 1024;

#[gpui::test]
fn rereview_oversized_save_preserves_the_preceding_valid_document(_cx: &mut TestAppContext) {
    let temp = TempDir::new("prefs-write-limit");
    let data = &temp.path;
    let path = sidebar_file(data);
    let base = document(&[("/fixture/alpha", "name"), ("/fixture/beta", "fullPath"), ("", "name")]);
    let pad = "x".repeat((SIDEBAR_PREFERENCES_MAX_BYTES - base.len()) / 2);
    let original = document(&[("/fixture/alpha", "name"), ("/fixture/beta", "fullPath"), (&pad, "name")]);
    assert!(original.len() >= SIDEBAR_PREFERENCES_MAX_BYTES - 1);
    std::fs::write(&path, &original).unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    assert_eq!(backend.sidebar_sorts().unwrap().len(), 3);
    let result = backend.set_sidebar_sort("/fixture/beta", project_tree::RepoSort::FullPath);
    assert!(result.is_ok(), "an unchanged document at the limit is valid");
    let before = std::fs::read(&path).unwrap();
    let result = backend.set_sidebar_sort("/fixture/alpha", project_tree::RepoSort::Manual);
    assert!(result.is_err(), "even a mode change that grows the file must obey the limit");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert_eq!(backend.sidebar_sorts().unwrap()["/fixture/beta"], project_tree::RepoSort::FullPath);
}

#[gpui::test]
fn rereview_cooperating_sidecar_writers_exclude_each_other(_cx: &mut TestAppContext) {
    let temp = TempDir::new("prefs-cooperating-writers");
    let backend = Arc::new(project_tree::CoreBackend::new(temp.path.clone()));
    let other = backend.clone();
    let (reply, attempt) = std::sync::mpsc::channel();
    project_tree::set_sidebar_before_commit_for_test(move |_| {
        std::thread::spawn(move || {
            reply.send(other.set_sidebar_sort("/fixture/beta", project_tree::RepoSort::FullPath)).unwrap();
        }).join().unwrap();
    });
    let first = backend.set_sidebar_sort("/fixture/alpha", project_tree::RepoSort::Name);
    assert_eq!(attempt.recv().unwrap().unwrap_err().code, ErrorCode::Busy);
    first.expect("the writer holding the transaction lock wins");
    backend.set_sidebar_sort("/fixture/beta", project_tree::RepoSort::FullPath).unwrap();
    let modes = backend.sidebar_sorts().unwrap();
    assert_eq!(modes["/fixture/alpha"], project_tree::RepoSort::Name);
    assert_eq!(modes["/fixture/beta"], project_tree::RepoSort::FullPath);
}

#[gpui::test]
fn rereview_search_discovers_uncached_visible_and_hidden_repositories_after_core_restart(cx: &mut TestAppContext) {
    let temp = TempDir::new("restart-search");
    let data = temp.path.join("data");
    let root = temp.path.join("project");
    init_fixture_repo(&root.join("match-visible"), "visible");
    init_fixture_repo(&root.join("match-hidden"), "hidden");
    {
        let backend = project_tree::CoreBackend::new(data.clone());
        let AddProjectResult::Added { project_id, snapshot, .. } = backend.add_path(root).unwrap() else {
            panic!("project registration did not add the fixture");
        };
        let service = backend.service_for_test();
        let lease = service.begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
            request_id: "scan_fixture".into(),
            project_id: project_id.clone(),
            expected_generation: snapshot.list.projects[0].scan.generation,
        }).unwrap();
        let tree = service.refresh_project_tree(lease).unwrap().tree.unwrap();
        let hidden = tree.repositories.iter().find(|repo| repo.relative_path == "match-hidden").unwrap();
        backend.set_repository_hidden(&project_id, &hidden.repository_id, true).unwrap();
        backend.update_expanded(&project_id, false).unwrap();
    }

    let backend = Arc::new(project_tree::CoreBackend::new(data));
    let projects = backend.initialize().unwrap().list.projects;
    assert_eq!(projects.len(), 1);
    assert!(!projects[0].expanded);
    assert_eq!(projects[0].scan.cached_count, 0, "a real restart must start without inventory");
    let id = &projects[0].project_id;
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    click(cx, "treering-sidebar-search");
    cx.simulate_input("match-");
    wait_for(cx, &panel, |panel| {
        let rows = panel.visible_row_keys();
        rows.iter().any(|row| row.starts_with(&format!("repo:{id}:")))
            && rows.iter().any(|row| row.starts_with(&format!("hidden-repo:{id}:")))
    });
    assert_eq!(panel.read_with(cx, |panel, _| panel.visible_repository_names(id)), ["match-visible"]);
    cx.simulate_input("hidden");
    wait_for(cx, &panel, |panel| panel.query() == "match-hidden");
    assert!(panel.read_with(cx, |panel, _| panel.visible_repository_names(id)).is_empty());
    assert!(panel.read_with(cx, |panel, _| panel.visible_row_keys()).iter().any(|row| row.starts_with("hidden-repo:")));
    cx.simulate_keystrokes("escape");
    wait_for(cx, &panel, |panel| panel.query().is_empty());
    assert!(!backend.snapshot().unwrap().list.projects[0].expanded, "search must not persist expansion");
}

#[gpui::test]
fn rereview_hide_reconciles_a_committed_change_after_an_unrelated_open(cx: &mut TestAppContext) {
    let store = Fake::store();
    let backend = Fake::instance(store.clone());
    backend.stale_hide_reply.store(true, Ordering::SeqCst);
    let (opening, release_open) = hold_gate(&backend.open_gate);
    let (committed, release_hide) = hold_gate(&backend.hide_reply_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state.clone(), backend);
    load(cx, &panel);
    panel.update(cx, |panel, cx| panel.open_repository_for_test("project_b", "repo_b1", cx));
    opening.recv_timeout(Duration::from_secs(3)).unwrap();
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    click(cx, "treering-project-tree-hide-repo_b2");
    committed.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(store.lock().unwrap().trees["project_b"].iter().any(|row| row.repository_id == "repo_b2" && row.hidden));
    release_open.send(()).unwrap();
    wait_for(cx, &panel, |panel| panel.pending_open_repository_for_test().is_none());
    assert_eq!(state.read_with(cx, |state, _| state.requested_path().to_path_buf()), PathBuf::from("/fixture/beta/zzz"));
    release_hide.send(()).unwrap();
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert!(panel.read_with(cx, |panel, _| panel.hidden_repository_ids("project_b")).contains(&"repo_b2".to_string()), "the UI must re-read the committed hidden flag after the stale reply");
}

#[gpui::test]
fn rereview_clearing_search_cancels_only_its_serial_inventory_work(cx: &mut TestAppContext) {
    let store = Fake::store();
    for project in &mut store.lock().unwrap().projects {
        project.expanded = false;
        project.scan = scan(ScanState::Unscanned);
        project.scan.cached_count = 0;
    }
    let backend = Arc::new(Fake {
        read_only: true,
        ..Fake::values(store)
    });
    backend.initial_tree.store(false, Ordering::SeqCst);
    let (started, release) = hold_gate(&backend.scan_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    click(cx, "treering-sidebar-search");
    cx.simulate_input("first");
    started.recv_timeout(Duration::from_secs(3)).unwrap();
    cx.simulate_input("x");
    wait_for(cx, &panel, |panel| panel.query() == "firstx");
    assert_eq!(backend.scans.load(Ordering::SeqCst), 1);
    assert_eq!(panel.read_with(cx, |panel, _| panel.scan_queue_len_for_test()), 1);
    cx.simulate_keystrokes("escape");
    wait_for(cx, &panel, |panel| panel.query().is_empty());
    assert_eq!(panel.read_with(cx, |panel, _| panel.scan_queue_len_for_test()), 0);
    release.send(()).unwrap();
    wait_for(cx, &panel, |_| backend.cancelled_scans.load(Ordering::SeqCst) == 1);
    assert_eq!(backend.scans.load(Ordering::SeqCst), 1);
}

#[gpui::test]
fn rereview_reorder_refuses_unknown_and_failed_mode_loads(cx: &mut TestAppContext) {
    let backend = Fake::instance(Fake::store());
    backend.fail_sort_read.store(true, Ordering::SeqCst);
    let (reading, release) = hold_gate(&backend.sort_read_gate);
    let state = state_for(cx);
    let (panel, cx) = mount_panel(cx, state, backend.clone());
    load(cx, &panel);
    reading.recv_timeout(Duration::from_secs(3)).unwrap();
    right_click(cx, "treering-project-tree-repo-project_b-repo_b2");
    cx.simulate_keystrokes("alt-up");
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(backend.reorders.load(Ordering::SeqCst), 0, "a pending mode load is not Manual");
    release.send(()).unwrap();
    wait_for(cx, &panel, |panel| panel.notice_text_for_test().is_some_and(|text| text.contains("Sidecar unreadable")));
    let from = cx.debug_bounds("treering-project-tree-repo-project_b-repo_b2").unwrap();
    let to = cx.debug_bounds("treering-project-tree-repo-project_b-repo_b1").unwrap();
    let mouse = |bounds: gpui::Bounds<gpui::Pixels>, y| point(bounds.origin.x + px(8.0), bounds.origin.y + px(y));
    cx.simulate_mouse_down(mouse(from, 8.0), MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_move(mouse(from, 16.0), Some(MouseButton::Left), Modifiers::none());
    cx.simulate_mouse_move(mouse(to, 8.0), Some(MouseButton::Left), Modifiers::none());
    cx.simulate_mouse_up(mouse(to, 8.0), MouseButton::Left, Modifiers::none());
    wait_for(cx, &panel, |panel| panel.state_settled());
    assert_eq!(backend.reorders.load(Ordering::SeqCst), 0, "an unreadable mode must not enable drag reordering");
}

fn sidebar_file(data: &std::path::Path) -> PathBuf {
    data.join("sidebar-v1")
}

fn hex_key(path: &str) -> String {
    use std::os::unix::ffi::OsStrExt;
    std::path::Path::new(path)
        .as_os_str()
        .as_bytes()
        .iter()
        .flat_map(|byte| {
            let digits = b"0123456789abcdef";
            [
                digits[(byte >> 4) as usize] as char,
                digits[(byte & 0x0f) as usize] as char,
            ]
        })
        .collect()
}

fn document(entries: &[(&str, &str)]) -> String {
    let mut text = String::from("treering-sidebar-v1\n");
    for (key, mode) in entries {
        text.push_str(&format!("sort\t{}\t{}\n", hex_key(key), mode));
    }
    text
}

#[gpui::test]
fn sidebar_preferences_absent_file_reads_as_empty(_cx: &mut TestAppContext) {
    let temp = TempDir::new("prefs-missing");
    let data = temp.path.join("data");
    let backend = project_tree::CoreBackend::new(data.clone());
    assert!(
        backend.sidebar_sorts().expect("missing file is empty").is_empty(),
        "only a missing sidebar-v1 defaults to empty"
    );
}

#[gpui::test]
fn sidebar_preferences_malformed_file_stays_authoritative_and_save_is_refused(
    _cx: &mut TestAppContext,
) {
    let temp = TempDir::new("prefs-malformed");
    let data = temp.path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let path = sidebar_file(&data);
    let original = "not-a-sidebar-file\n";
    std::fs::write(&path, original).unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    assert!(
        backend.sidebar_sorts().is_err(),
        "a malformed file must surface an error, not a silent empty map"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "a failed read must not rewrite or truncate the user's file"
    );

    let result = backend.set_sidebar_sort("/fixture/beta", project_tree::RepoSort::Name);
    assert!(
        result.is_err(),
        "an unrelated mode save must not overwrite a malformed file"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "the malformed preference file is preserved byte for byte"
    );
}

#[gpui::test]
fn sidebar_preferences_read_is_bounded_and_rejects_oversized_documents(
    _cx: &mut TestAppContext,
) {
    let temp = TempDir::new("prefs-oversized");
    let data = temp.path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let path = sidebar_file(&data);
    let mut oversized = document(&[("/fixture/beta", "manual")]);
    while oversized.len() <= SIDEBAR_PREFERENCES_MAX_BYTES {
        oversized.push('#');
    }
    std::fs::write(&path, &oversized).unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    assert!(
        backend.sidebar_sorts().is_err(),
        "an oversized preference file is rejected instead of being read whole"
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        oversized.len() as u64,
        "the oversized file is left untouched"
    );
}

#[gpui::test]
fn sidebar_preferences_write_preserves_existing_entries(_cx: &mut TestAppContext) {
    let temp = TempDir::new("prefs-preserve");
    let data = temp.path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let path = sidebar_file(&data);
    std::fs::write(
        &path,
        document(&[("/fixture/alpha", "fullPath"), ("/fixture/beta", "name")]),
    )
    .unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    backend
        .set_sidebar_sort("/fixture/beta/child", project_tree::RepoSort::Manual)
        .expect("valid save");
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains(&format!("sort\t{}\tfullPath", hex_key("/fixture/alpha"))));
    assert!(text.contains(&format!("sort\t{}\tname", hex_key("/fixture/beta"))));
    assert!(text.contains(&format!("sort\t{}\tmanual", hex_key("/fixture/beta/child"))));
    assert!(text.starts_with("treering-sidebar-v1\n"));
}

#[gpui::test]
fn sidebar_preferences_read_ignores_symlinks_and_rejects_unreadable_entries(
    _cx: &mut TestAppContext,
) {
    use std::os::unix::fs::symlink;
    let temp = TempDir::new("prefs-symlink");
    let data = temp.path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let outside = temp.path.join("outside");
    std::fs::write(&outside, document(&[("/fixture/alpha", "name")])).unwrap();
    let path = sidebar_file(&data);
    symlink(&outside, &path).unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    assert!(
        backend.sidebar_sorts().is_err(),
        "a symlink must not be followed as the preference file"
    );
    assert_eq!(
        std::fs::read_to_string(&outside).unwrap(),
        document(&[("/fixture/alpha", "name")]),
        "the symlink target is never read or rewritten"
    );
}

#[gpui::test]
fn sidebar_preferences_write_refuses_a_concurrent_external_change(
    _cx: &mut TestAppContext,
) {
    let temp = TempDir::new("prefs-race");
    let data = temp.path.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let path = sidebar_file(&data);
    std::fs::write(
        &path,
        document(&[("/fixture/alpha", "name"), ("/fixture/beta", "manual")]),
    )
    .unwrap();
    let backend = project_tree::CoreBackend::new(data.clone());
    let concurrent = document(&[("/fixture/alpha", "fullPath"), ("/fixture/beta", "manual")]);
    // Model another editor replacing the file between this save's read and
    // its rename. The destination no longer matches what was read.
    let rewrite = concurrent.clone();
    let rewrite_path = path.clone();
    project_tree::set_sidebar_before_commit_for_test(move |_| {
        std::fs::write(&rewrite_path, &rewrite).unwrap();
    });
    let result = backend.set_sidebar_sort("/fixture/delta", project_tree::RepoSort::Name);
    assert!(
        result.is_err(),
        "a save must not clobber a file changed after its read"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        concurrent,
        "the concurrent file is preserved"
    );
    assert!(
        !std::fs::read_dir(&data)
            .unwrap()
            .any(|entry| entry.unwrap().file_name().to_string_lossy().contains(".tmp-")),
        "a refused save removes its temp file"
    );
}
