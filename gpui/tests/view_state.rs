//! Headless acceptance for T16: each repository remembers its graph filter,
//! option overrides, hidden remotes, column widths and file view.
//!
//! Every fixture is a real temporary Git repository with an isolated
//! application-data directory. The restart/read-only cases isolate the process
//! where the writer lock must be released.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{Entity, Modifiers, TestAppContext, VisualTestContext};
use treering::app_state::{AppState, GraphSelectionRequest};

use treering::jobs::Jobs;
use treering::session::CoreSession;
use treering::view::WindowView;
use treering_core::types::{
    FileViewType, Override, RepoCommitOrdering, SavedBranchFilter, SavedFilterMode,
    ViewColumnWidths, ViewStatePatch,
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
static TEST_LOCK: Mutex<()> = Mutex::new(());

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-view-state-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct JoinWorkers(Jobs);

impl Drop for JoinWorkers {
    fn drop(&mut self) {
        self.0.join_after_exit();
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

fn init_repo(root: &Path, home: &Path) {
    fs::create_dir_all(root).unwrap();
    git(root, home, &["init", "-q", "-b", "main"]);
    fs::write(root.join("main.txt"), b"main\n").unwrap();
    git(root, home, &["add", "main.txt"]);
    git(root, home, &["commit", "-q", "-m", "main root"]);
}

/// A branch whose root is unrelated to main, so a graph limited to it contains
/// exactly one commit and cannot hide a leak from the all-branches default.
fn add_orphan_branch(root: &Path, home: &Path, branch: &str) -> String {
    git(root, home, &["checkout", "--orphan", branch]);
    git(root, home, &["rm", "-q", "-rf", "."]);
    fs::write(root.join(format!("{branch}.txt")), b"orphan\n").unwrap();
    git(root, home, &["add", "-A"]);
    git(root, home, &["commit", "-q", "-m", &format!("{branch} root")]);
    let oid = git(root, home, &["rev-parse", "HEAD"]);
    git(root, home, &["checkout", "-q", "main"]);
    oid
}

fn open_registered(session: &CoreSession, root: &Path) -> (String, String, String) {
    let service = session.service();
    let project_id = match service.add_selected(&service.begin_picker().unwrap(), root).unwrap() {
        treering_core::types::AddProjectResult::Added { project_id, .. } => project_id,
        treering_core::types::AddProjectResult::Cancelled {} => panic!("fixture picker cancelled"),
    };
    let list = {
        let lease = service.begin_project_operation().unwrap();
        service.list_projects(&lease, None).unwrap()
    };
    let project = list
        .list
        .projects
        .iter()
        .find(|project| project.project_id == project_id)
        .expect("registered project");
    let scan = service
        .begin_tree_scan(&treering_core::types::RefreshProjectTreeRequest {
            request_id: "view-state-scan".into(),
            project_id: project_id.clone(),
            expected_generation: project.scan.generation,
        })
        .unwrap();
    let snapshot = service.refresh_project_tree(scan).unwrap();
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
    let opened = service
        .open_project(&service.begin_open(&project_id, &repository_id).unwrap())
        .unwrap();
    (opened.repo.repo_id, project_id, repository_id)
}

fn reopen(session: &CoreSession, project_id: &str, repository_id: &str) -> String {
    session
        .service()
        .open_project(
            &session
                .service()
                .begin_open(project_id, repository_id)
                .unwrap(),
        )
        .unwrap()
        .repo
        .repo_id
}

fn pump(cx: &mut VisualTestContext) {
    cx.executor().advance_clock(Duration::from_millis(20));
    cx.run_until_parked();
}

fn wait_until(
    cx: &mut VisualTestContext,
    label: &str,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {label}");
        pump(cx);
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn wait_graph(state: &Entity<AppState>, cx: &mut VisualTestContext) {
    wait_until(cx, "graph page", |cx| {
        state.read_with(cx, |state, _| {
            state.graph().is_some() && state.core_graph().is_some()
        })
    });
}

fn mount(
    cx: &mut TestAppContext,
    session: Arc<CoreSession>,
    jobs: Jobs,
) -> (Entity<AppState>, Entity<treering::graph::GraphView>, &mut VisualTestContext) {
    let (window, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_launch_with_session(None, session, jobs, window, cx)
    });
    let state = window.read_with(cx, |view, _| view.state());
    let graph = window.read_with(cx, |view, _| view.graph());
    (state, graph, cx)
}

fn repo_key(root: &Path) -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    use std::os::unix::ffi::OsStrExt;
    let bytes = root.as_os_str().as_bytes();
    let mut key = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

fn raw_hex(raw: &[u8]) -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    let mut out = String::with_capacity(raw.len() * 2);
    for byte in raw {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn state_dir_entries(data: &Path) -> Vec<String> {
    let mut entries: Vec<String> = fs::read_dir(data)
        .map(|entries| {
            entries
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    entries
}

/// Parent/child runner for the restart case: the writer lock belongs to the
/// child process, so the parent can launch a fresh process against the same
/// isolated data directory after the first phase exits.
fn run_child(test_name: &str, home: &Path, data: &Path, phase: &str, env: &[(&str, String)]) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test_name, "--nocapture"])
        .env("HOME", home)
        .env("TREERING_VIEW_STATE_PHASE", phase)
        .env("TREERING_VIEW_STATE_DATA", data)
        .env("TREERING_VIEW_STATE_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("TEST_GIT", git_binary());
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().expect("launch isolated view-state child");
    assert!(
        output.status.success(),
        "view-state child phase {phase} failed ({})\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn restart_restores_exact_filter_columns_file_view_and_one_first_read() {
    const TEST_NAME: &str =
        "restart_restores_exact_filter_columns_file_view_and_one_first_read";
    if let Some(phase) = std::env::var_os("TREERING_VIEW_STATE_PHASE") {
        let phase = phase.to_string_lossy().into_owned();
        let _home = PathBuf::from(std::env::var_os("TREERING_VIEW_STATE_HOME").unwrap());
        let data = PathBuf::from(std::env::var_os("TREERING_VIEW_STATE_DATA").unwrap());
        let root = PathBuf::from(std::env::var_os("TREERING_VIEW_STATE_REPO").unwrap());
        let session = CoreSession::open_in(data.clone()).expect("child session");
        let jobs = Jobs::default();
        let _workers = JoinWorkers(jobs.clone());
        let (repo_id, project_id, repository_id) = open_registered(&session, &root);
        let mut cx = TestAppContext::single();
        let (state, graph, cx) = mount(&mut cx, session.clone(), jobs);
        state.update(cx, |state, cx| {
            state.open_session_repo(root.clone(), repo_id, None, cx)
        });
        wait_graph(&state, cx);
        assert_eq!(state.read_with(cx, |state, _| state.view_restore_count()), 1);

        if phase == "save" {
            let branch = std::env::var("TREERING_VIEW_STATE_BRANCH").unwrap();
            let raw = format!("refs/heads/{branch}").into_bytes();
            state.update(cx, |state, cx| {
                let epoch = state.repo_epoch();
                state.note_view_filter(
                    SavedBranchFilter {
                        mode: SavedFilterMode::Branches,
                        refs: vec![raw],
                        globs: Vec::new(),
                    },
                    cx,
                );
                assert!(state.note_view_columns(
                    epoch,
                    ViewColumnWidths {
                        author: 200,
                        date: 140,
                        hash: 110,
                    },
                    cx,
                ));
                state.note_view_file_view(epoch, FileViewType::List, cx);
                state.note_view_options(
                    ViewStatePatch {
                        show_tags: Some(Override::Disabled),
                        commit_ordering: Some(RepoCommitOrdering::Topo),
                        ..ViewStatePatch::default()
                    },
                    cx,
                );
            });
            // All four edits must coalesce into one or more ordered saves whose
            // final record contains every field.
            wait_until(cx, "saved view", |cx| {
                state.read_with(cx, |state, _| state.view_save_count()) > 0
                    && data.join("repo-states.json").exists()
            });
            let contents = fs::read_to_string(data.join("repo-states.json")).unwrap();
            assert!(contents.contains("\"branchMode\":\"branches\""));
            assert!(contents.contains(&raw_hex(&format!("refs/heads/{branch}").into_bytes())));
            assert!(contents.contains("\"author\":200"));
            assert!(contents.contains("\"showTags\":\"disabled\""));
            assert!(contents.contains("\"commitOrdering\":\"topo\""));
            assert!(!contents.contains("\"corrupt-"));
            return;
        }

        // Restore phase: same data directory, new process, no writer overlap.
        assert_eq!(phase, "restore");
        let oid = std::env::var("TREERING_VIEW_STATE_OID").unwrap();
        assert_eq!(state.read_with(cx, |state, _| state.view_restore_count()), 1);
        assert_eq!(
            state.read_with(cx, |state, _| state.graph_read_count()),
            1,
            "restoring a saved view must not add a seed or second graph read"
        );
        state.read_with(cx, |state, _| {
            let view = state.repository_view();
            assert_eq!(view.branch_filter.mode, SavedFilterMode::Branches);
            assert_eq!(view.branch_filter.refs.len(), 1);
            assert!(view.branch_filter.refs[0].starts_with(b"refs/heads/"));
            assert_eq!(view.columns, ViewColumnWidths { author: 200, date: 140, hash: 110 });
            assert_eq!(view.file_view, FileViewType::List);
            assert_eq!(state.effective_file_view(), FileViewType::List);
            assert!(!state.graph_request().options.show_tags);
            assert_eq!(state.graph_request().options.order, treering_core::types::GraphOrder::Topo);
            assert_eq!(
                state.graph().unwrap().commits.iter().map(|commit| commit.hash.as_str()).collect::<Vec<_>>(),
                vec![oid.as_str()],
                "the first read must already use the saved branch filter"
            );
        });

        let column_widths = state.read_with(cx, |state, _| state.view_columns());
        assert_eq!(column_widths, ViewColumnWidths { author: 200, date: 140, hash: 110 });
        let graph_columns = graph.read_with(cx, |graph, _| graph.column_widths());
        assert_eq!(graph_columns.author, 200.0);
        assert_eq!(graph_columns.date, 140.0);
        assert_eq!(graph_columns.hash, 110.0);
        // The view was restored, not written back: a read-only restore never
        // starts a save.
        assert_eq!(state.read_with(cx, |state, _| state.view_save_count()), 0);
        let _ = (project_id, repository_id);
        return;
    }

    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("restart");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    let orphan_oid = add_orphan_branch(&root, &home, "isolated");
    let repo_env = root.display().to_string();
    let branch_env = "isolated".to_string();
    let oid_env = orphan_oid;
    run_child(
        TEST_NAME,
        &home,
        &data,
        "save",
        &[
            ("TREERING_VIEW_STATE_REPO", repo_env.clone()),
            ("TREERING_VIEW_STATE_BRANCH", branch_env),
            ("TREERING_VIEW_STATE_OID", oid_env.clone()),
        ],
    );
    let contents = fs::read_to_string(data.join("repo-states.json")).unwrap();
    assert!(contents.contains(&raw_hex(b"refs/heads/isolated")));
    run_child(
        TEST_NAME,
        &home,
        &data,
        "restore",
        &[
            ("TREERING_VIEW_STATE_REPO", repo_env),
            ("TREERING_VIEW_STATE_OID", oid_env),
        ],
    );
}

#[gpui::test]
fn ab_switch_keeps_pending_edits_and_each_repository_saves_its_own_view(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("ab");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let a = temp.0.join("repo-a");
    let b = temp.0.join("repo-b");
    init_repo(&a, &home);
    init_repo(&b, &home);
    let a_orphan = add_orphan_branch(&a, &home, "only-a");
    add_orphan_branch(&b, &home, "only-b");
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (_, a_project, a_repo) = open_registered(&session, &a);
    let (b_id, b_project, b_repo) = open_registered(&session, &b);
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(a.clone(), reopen(&session, &a_project, &a_repo), None, cx)
    });
    wait_graph(&state, cx);

    let a_filter = SavedBranchFilter {
        mode: SavedFilterMode::Branches,
        refs: vec![b"refs/heads/only-a".to_vec()],
        globs: Vec::new(),
    };
    let a_columns = ViewColumnWidths { author: 210, date: 100, hash: 80 };
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        state.note_view_filter(a_filter.clone(), cx);
        state.note_view_columns(epoch, a_columns, cx);
    });
    // Switch before the 500 ms debounce fires. A's timer and pending slot must
    // survive the switch.
    state.update(cx, |state, cx| {
        state.open_session_repo(b.clone(), reopen(&session, &b_project, &b_repo), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/only-b".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
        state.note_view_columns(
            epoch,
            ViewColumnWidths { author: 100, date: 220, hash: 70 },
            cx,
        );
    });
    // Back to A before either save may finish: the in-memory pending edits must
    // overlay the older stored record.
    state.update(cx, |state, cx| {
        state.open_session_repo(a.clone(), reopen(&session, &a_project, &a_repo), None, cx)
    });
    wait_graph(&state, cx);
    state.read_with(cx, |state, _| {
        let view = state.repository_view();
        assert_eq!(view.branch_filter.mode, SavedFilterMode::Branches);
        assert_eq!(view.branch_filter.refs, vec![b"refs/heads/only-a".to_vec()]);
        assert_eq!(view.columns, a_columns);
    });

    wait_until(cx, "both debounced saves", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) >= 2
            && data.join("repo-states.json").exists()
    });
    // Both records must exist with their own values; A's later save must not
    // have written B's filter (or the reverse).
    let contents = fs::read_to_string(data.join("repo-states.json")).unwrap();
    assert!(contents.contains(&raw_hex(b"refs/heads/only-a")));
    assert!(contents.contains(&raw_hex(b"refs/heads/only-b")));
    let a_key = repo_key(&a);
    let b_key = repo_key(&b);
    let contents = fs::read_to_string(data.join("repo-states.json")).unwrap();
    assert!(contents.contains(&format!("\"{a_key}\"")));
    assert!(contents.contains(&format!("\"{b_key}\"")));
    // Reopening B shows B's own columns, never A's.
    state.update(cx, |state, cx| {
        state.open_session_repo(b.clone(), reopen(&session, &b_project, &b_repo), None, cx)
    });
    wait_graph(&state, cx);
    state.read_with(cx, |state, _| {
        assert_eq!(
            state.repository_view().columns,
            ViewColumnWidths { author: 100, date: 220, hash: 70 }
        );
    });
    let _ = a_orphan;
    let _ = b_id;
    let _ = b_repo;
}

#[gpui::test]
fn save_failure_keeps_dirty_values_and_attributes_the_error_to_its_repository(
    cx: &mut TestAppContext,
) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("save-failure");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (repo_id, _, _) = open_registered(&session, &root);
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), repo_id, None, cx)
    });
    wait_graph(&state, cx);

    // A directory where the store file should be makes the write fail while the
    // restored handle remains valid and the in-memory value must survive.
    let store_path = data.join("repo-states.json");
    fs::create_dir_all(&store_path).unwrap();
    let columns = ViewColumnWidths { author: 300, date: 90, hash: 60 };
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        state.note_view_columns(epoch, columns, cx);
    });
    wait_until(cx, "view save failure status", |cx| {
        state
            .read_with(cx, |state, _| state.status().map(|status| status.text.clone()))
            .is_some_and(|text| text.contains("was not saved"))
    });
    state.read_with(cx, |state, _| {
        let status = state.status().unwrap().text.clone();
        assert!(status.contains("repo"), "error must name its repository: {status}");
        assert_eq!(state.view_columns(), columns, "dirty values must stay in memory");
        assert!(!state.repository_view().branch_filter.refs.is_empty()
            || state.repository_view().branch_filter.mode == SavedFilterMode::All);
    });
    // Remove the blocker and make one new edit. The failed patch merges with the
    // new one and the retry persists both fields.
    fs::remove_dir_all(&store_path).unwrap();
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        state.note_view_file_view(epoch, FileViewType::List, cx);
    });
    wait_until(cx, "retried save", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) >= 2
            && store_path.is_file()
    });
    let contents = fs::read_to_string(&store_path).unwrap();
    assert!(contents.contains("\"author\":300"), "{contents}");
    assert!(contents.contains("\"fileView\":\"list\""), "{contents}");
}

#[gpui::test]
fn corrupt_view_data_uses_defaults_with_a_warning(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("corrupt");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    add_orphan_branch(&root, &home, "other");
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (repo_id, _, _) = open_registered(&session, &root);
    let store_path = data.join("repo-states.json");
    fs::write(&store_path, b"not json").unwrap();
    let before = fs::read(&store_path).unwrap();
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), repo_id, None, cx)
    });
    wait_graph(&state, cx);
    wait_until(cx, "corrupt view warning", |cx| {
        state
            .read_with(cx, |state, _| state.status().map(|status| status.text.clone()))
            .is_some_and(|text| text.contains("不可用") || text.contains("视图"))
    });
    state.read_with(cx, |state, _| {
        assert_eq!(state.repository_view().branch_filter.mode, SavedFilterMode::All);
        assert_eq!(state.view_columns(), ViewColumnWidths::default());
        assert_eq!(state.effective_file_view(), FileViewType::Tree);
    });
    // A read must not quarantine, repair or rewrite the invalid bytes.
    assert_eq!(fs::read(&store_path).unwrap(), before);
    assert!(!state_dir_entries(&data).iter().any(|name| name.contains(".corrupt-")));
}

#[gpui::test]
fn read_only_restore_and_edits_never_touch_the_store(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("read-only");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    let owner = CoreSession::open_in(data.clone()).unwrap();
    open_registered(&owner, &root);
    let before = state_dir_entries(&data);
    let reader = CoreSession::open_in(data.clone()).unwrap();
    assert_eq!(reader.storage_mode(), treering::session::StorageMode::ReadOnly);
    // The first tree read materializes the browse-only store's cache, then the
    // read-only open resolves the already registered root.
    // The read-only window performs its own scan into the in-memory cache first
    // (the same seam the mounted sidebar uses), then opens the cached root.
    let snapshot = reader
        .service()
        .read_only_snapshot(None)
        .expect("read-only project list");
    let project_id = snapshot
        .list
        .projects
        .first()
        .expect("saved project")
        .project_id
        .clone();
    let snapshot = reader
        .service()
        .read_only_scan(
            &project_id,
            &treering_core::git::ReadCancellation::new(),
        )
        .expect("read-only project scan");
    let repository_id = snapshot
        .tree
        .as_ref()
        .expect("saved tree")
        .repositories
        .iter()
        .find(|repository| repository.is_project_root)
        .expect("saved repository")
        .repository_id
        .clone();
    let opened = reader
        .service()
        .open_project(
            &reader
                .service()
                .begin_open(&project_id, &repository_id)
                .expect("read-only open lease"),
        )
        .expect("read-only open of a registered repository");
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (state, _graph, cx) = mount(cx, Arc::clone(&reader), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), opened.repo.repo_id, None, cx)
    });
    wait_graph(&state, cx);
    let initial_status = state.read_with(cx, |state, _| state.status().map(|status| status.text.clone()));
    assert!(initial_status.is_none(), "unexpected restore status: {initial_status:?}");
    assert!(!data.join("repo-states.json").exists());
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        state.note_view_columns(
            epoch,
            ViewColumnWidths { author: 260, date: 130, hash: 100 },
            cx,
        );
        state.note_view_file_view(epoch, FileViewType::List, cx);
    });
    // Wait past the 500 ms debounce: a read-only edit must stay in memory.
    wait_until(cx, "read-only debounce", |cx| {
        cx.executor().advance_clock(Duration::from_millis(600));
        cx.run_until_parked();
        true
    });
    state.read_with(cx, |state, _| {
        assert_eq!(state.view_save_count(), 0);
        assert_eq!(state.view_columns(), ViewColumnWidths { author: 260, date: 130, hash: 100 });
        assert_eq!(state.effective_file_view(), FileViewType::List);
    });
    assert_eq!(state_dir_entries(&data), before, "read-only edits must not write");
    assert!(!data.join("repo-states.json").exists());
    owner.shutdown();
    reader.shutdown();
}

#[gpui::test]
fn vanished_saved_refs_warn_and_keep_survivors_or_default(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("vanished");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let a = temp.0.join("repo-a");
    let b = temp.0.join("repo-b");
    init_repo(&a, &home);
    init_repo(&b, &home);
    add_orphan_branch(&b, &home, "b-only");
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (_, a_project, a_repo) = open_registered(&session, &a);
    let (_, b_project, b_repo) = open_registered(&session, &b);
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(a.clone(), reopen(&session, &a_project, &a_repo), None, cx)
    });
    wait_graph(&state, cx);
    // Persist a filter with one surviving and one vanished full identity.
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![
                    b"refs/heads/main".to_vec(),
                    b"refs/heads/vanished".to_vec(),
                ],
                globs: Vec::new(),
            },
            cx,
        );
    });
    // Switch away and back so the saved record drives the next first read.
    state.update(cx, |state, cx| {
        state.open_session_repo(b.clone(), reopen(&session, &b_project, &b_repo), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.open_session_repo(a.clone(), reopen(&session, &a_project, &a_repo), None, cx)
    });
    wait_graph(&state, cx);
    wait_until(cx, "vanished ref warning", |cx| {
        state
            .read_with(cx, |state, _| state.status().map(|status| status.text.clone()))
            .is_some_and(|text| text.contains("已不存在"))
    });
    state.read_with(cx, |state, _| {
        let view = state.repository_view();
        assert_eq!(view.branch_filter.refs, vec![b"refs/heads/main".to_vec()]);
        match &state.graph_request().selection {
            GraphSelectionRequest::Branches { ref_ids, .. } => assert!(!ref_ids.is_empty()),
            other => panic!("expected a retained branch filter, got {other:?}"),
        }
    });

    // A filter whose only identity vanished falls back to all branches, with a
    // distinct warning; it never sends saved bytes as Git arguments.
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/vanished".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
    });
    state.update(cx, |state, cx| {
        state.open_session_repo(b.clone(), reopen(&session, &b_project, &b_repo), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.open_session_repo(a.clone(), reopen(&session, &a_project, &a_repo), None, cx)
    });
    wait_graph(&state, cx);
    wait_until(cx, "empty filter fallback warning", |cx| {
        state
            .read_with(cx, |state, _| state.status().map(|status| status.text.clone()))
            .is_some_and(|text| text.contains("已显示全部分支"))
    });
    state.read_with(cx, |state, _| {
        assert_eq!(state.graph_request().selection, GraphSelectionRequest::All);
    });
}

#[gpui::test]
fn non_ascii_full_ref_identity_round_trips_losslessly(cx: &mut TestAppContext) {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("non-utf8");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    let head = git(&root, &home, &["rev-parse", "HEAD"]);
    let raw_ref = "refs/heads/café".as_bytes().to_vec();
    let output = Command::new(git_binary())
        .current_dir(&root)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", &home)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            OsString::from("update-ref"),
            OsString::from_vec(raw_ref.clone()),
            OsString::from(&head),
        ])
        .output()
        .expect("create non-utf8 ref");
    assert!(
        output.status.success(),
        "non-utf8 ref creation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (_, project, repository) = open_registered(&session, &root);
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), reopen(&session, &project, &repository), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![raw_ref.clone()],
                globs: Vec::new(),
            },
            cx,
        );
    });
    wait_until(cx, "non-utf8 save", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > 0
            && data.join("repo-states.json").exists()
    });
    let contents = fs::read_to_string(data.join("repo-states.json")).unwrap();
    assert!(contents.contains(&raw_hex(&raw_ref)), "{contents}");

    // Reopen the same repository: the exact bytes, not a replacement character,
    // must come back as the effective filter.
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), reopen(&session, &project, &repository), None, cx)
    });
    wait_graph(&state, cx);
    state.read_with(cx, |state, _| {
        assert_eq!(state.repository_view().branch_filter.refs, vec![raw_ref.clone()]);
        match &state.graph_request().selection {
            GraphSelectionRequest::Branches { ref_ids, .. } => assert!(!ref_ids.is_empty()),
            other => panic!("expected restored branch filter, got {other:?}"),
        }
    });
}

#[gpui::test]
fn fresh_repository_defaults_do_not_create_a_view_store(cx: &mut TestAppContext) {
    let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let temp = TempRoot::new("fresh");
    let home = temp.0.join("home");
    let data = temp.0.join("data");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&data).unwrap();
    let root = temp.0.join("repo");
    init_repo(&root, &home);
    let session = CoreSession::open_in(data.clone()).unwrap();
    let jobs = Jobs::default();
    let _workers = JoinWorkers(jobs.clone());
    let (repo_id, _, _) = open_registered(&session, &root);
    let (state, _graph, cx) = mount(cx, session.clone(), jobs);
    state.update(cx, |state, cx| {
        state.open_session_repo(root.clone(), repo_id, None, cx)
    });
    wait_graph(&state, cx);
    state.read_with(cx, |state, _| {
        assert_eq!(state.repository_view(), treering_core::types::SavedRepoView::default());
        assert_eq!(state.graph_read_count(), 1);
        assert_eq!(state.view_restore_count(), 1);
        assert_eq!(state.view_save_count(), 0);
    });
    assert!(!data.join("repo-states.json").exists(), "a restore must not write defaults");
}

/// One temporary session-backed fixture used by the restore-race cases. The
/// helper keeps the lock, temp root and worker guard alive for the test.
struct RestoreFixture {
    _lock: std::sync::MutexGuard<'static, ()>,
    _temp: TempRoot,
    home: PathBuf,
    data: PathBuf,
    root: PathBuf,
    session: Arc<CoreSession>,
    jobs: Jobs,
    _workers: JoinWorkers,
    repo_id: String,
    project_id: String,
    repository_id: String,
    orphan: String,
}

impl RestoreFixture {
    fn new(label: &str, branch: &str) -> Self {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let temp = TempRoot::new(label);
        let home = temp.0.join("home");
        let data = temp.0.join("data");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&data).unwrap();
        let root = temp.0.join("repo");
        init_repo(&root, &home);
        let orphan = add_orphan_branch(&root, &home, branch);
        let session = CoreSession::open_in(data.clone()).unwrap();
        let jobs = Jobs::default();
        let _workers = JoinWorkers(jobs.clone());
        let (repo_id, project_id, repository_id) = open_registered(&session, &root);
        Self {
            _lock,
            _temp: temp,
            home,
            data,
            root,
            session,
            jobs,
            _workers,
            repo_id,
            project_id,
            repository_id,
            orphan,
        }
    }

    fn reopen(&self) -> String {
        reopen(&self.session, &self.project_id, &self.repository_id)
    }
}

fn click_selector(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx
        .debug_bounds(selector)
        .unwrap_or_else(|| panic!("missing debug selector {selector}"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

fn wait_selector(cx: &mut VisualTestContext, selector: &'static str) {
    wait_until(cx, selector, |cx| cx.debug_bounds(selector).is_some());
}

#[gpui::test]
fn restore_keeps_a_toolbar_option_click_while_the_store_read_is_running(
    cx: &mut TestAppContext,
) {
    let fixture = RestoreFixture::new("restore-option-edit", "isolated");
    git(&fixture.root, &fixture.home, &["tag", "isolated-tag", &fixture.orphan]);
    let (state, graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/isolated".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
        state.note_view_options(
            ViewStatePatch {
                show_tags: Some(Override::Enabled),
                ..ViewStatePatch::default()
            },
            cx,
        );
    });
    wait_until(cx, "saved filter and option override", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > 0
            && fixture.data.join("repo-states.json").exists()
    });
    let saves_before = state.read_with(cx, |state, _| state.view_save_count());
    let reads_before = state.read_with(cx, |state, _| state.graph_read_count());
    assert!(fixture.session.preferences().rows.show_tags);

    // Hold the next restore worker before its store read. The edit below lands
    // strictly after the read began and strictly before its result is adopted.
    let gate = state.update(cx, |state, _| state.install_view_restore_gate());
    state.update(cx, |state, cx| {
        state.open_session_repo(
            fixture.root.clone(),
            fixture.reopen(),
            None,
            cx,
        )
    });
    gate.wait_until_reached();
    click_selector(cx, "find-tags-on");
    gate.open();
    wait_graph(&state, cx);
    assert!(
        fixture.session.preferences().rows.show_tags,
        "the toolbar click must not write global preferences"
    );
    wait_until(cx, "option edit saved after restore", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > saves_before
            && fs::read_to_string(fixture.data.join("repo-states.json"))
                .is_ok_and(|contents| contents.contains("\"showTags\":\"disabled\""))
    });

    state.read_with(cx, |state, _| {
        assert_eq!(state.view_restore_count(), 2);
        assert_eq!(state.graph_read_count(), reads_before + 1);
        assert_eq!(
            state.repository_view().branch_filter.refs,
            vec![b"refs/heads/isolated".to_vec()],
            "the saved filter survives the concurrent option edit"
        );
        assert_eq!(
            state.repository_view().show_tags,
            Override::Disabled,
            "the edit made during restore is the newest value"
        );
        assert!(
            !state.graph_request().options.show_tags,
            "the read request must use the effective option, not the stale pre-restore copy"
        );
        assert!(!state.effective_graph_options().show_tags);
        assert!(!state.core_graph().unwrap().commits.iter()
            .flat_map(|commit| &commit.labels)
            .any(|label| label.name == "isolated-tag"));
        assert_eq!(
            state.graph().unwrap().commits.iter().map(|commit| commit.hash.as_str()).collect::<Vec<_>>(),
            vec![fixture.orphan.as_str()],
            "the first read already uses the saved branch filter"
        );
    });
    let contents = fs::read_to_string(fixture.data.join("repo-states.json")).unwrap();
    assert!(contents.contains(&raw_hex(b"refs/heads/isolated")), "{contents}");
    let columns = graph.read_with(cx, |graph, _| graph.column_widths());
    assert_eq!(columns.author, 150.0);
}

#[gpui::test]
fn restore_keeps_a_filter_edit_that_arrives_while_the_store_read_is_running(
    cx: &mut TestAppContext,
) {
    let fixture = RestoreFixture::new("restore-filter-edit", "isolated");
    let (state, _graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/isolated".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
    });
    wait_until(cx, "saved isolated filter", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > 0
            && fixture.data.join("repo-states.json").exists()
    });

    let gate = state.update(cx, |state, _| state.install_view_restore_gate());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.reopen(), None, cx)
    });
    gate.wait_until_reached();
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/main".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
    });
    gate.open();
    wait_graph(&state, cx);

    state.read_with(cx, |state, _| {
        assert_eq!(state.view_restore_count(), 2);
        assert_eq!(
            state.repository_view().branch_filter.refs,
            vec![b"refs/heads/main".to_vec()],
            "the newer filter edit wins over the value captured for the restore"
        );
        match &state.graph_request().selection {
            GraphSelectionRequest::Branches { .. } => {}
            other => panic!("expected a restored branch selection, got {other:?}"),
        }
        assert_eq!(
            state.requested_raw_refs(),
            &[b"refs/heads/main".to_vec()],
            "the read resolves the newest exact identity"
        );
        let graph = state.graph().unwrap();
        let commits = graph.commits.iter().map(|commit| commit.hash.as_str()).collect::<Vec<_>>();
        assert!(
            !commits.contains(&fixture.orphan.as_str()),
            "the page must not be built from the older isolated filter: {commits:?}"
        );
    });
}

#[gpui::test]
fn toolbar_refresh_during_restore_waits_for_it_and_keeps_the_pending_columns(
    cx: &mut TestAppContext,
) {
    let fixture = RestoreFixture::new("restore-refresh", "isolated");
    let (state, graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_filter(
            SavedBranchFilter {
                mode: SavedFilterMode::Branches,
                refs: vec![b"refs/heads/isolated".to_vec()],
                globs: Vec::new(),
            },
            cx,
        );
    });
    wait_until(cx, "saved isolated filter", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > 0
            && fixture.data.join("repo-states.json").exists()
    });

    let gate = state.update(cx, |state, _| state.install_view_restore_gate());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.reopen(), None, cx)
    });
    gate.wait_until_reached();
    let pending_columns = ViewColumnWidths { author: 220, date: 111, hash: 95 };
    state.update(cx, |state, cx| {
        let epoch = state.repo_epoch();
        assert!(state.note_view_columns(epoch, pending_columns, cx));
        // The find toolbar's Refresh command: a new revision replaces the
        // claimed read while the same repository's restore is still running.
        state.refresh_graph(cx);
    });
    gate.open();
    wait_graph(&state, cx);

    state.read_with(cx, |state, _| {
        assert_eq!(state.view_restore_count(), 2, "each open restores once");
        assert_eq!(
            state.repository_view().columns,
            pending_columns,
            "the columns edit made during the restore is preserved"
        );
        assert_eq!(
            state.repository_view().branch_filter.refs,
            vec![b"refs/heads/isolated".to_vec()],
            "the saved filter is not discarded by the refresh revision"
        );
        let graph = state.graph().unwrap();
        let commits = graph.commits.iter().map(|commit| commit.hash.as_str()).collect::<Vec<_>>();
        assert_eq!(
            commits,
            vec![fixture.orphan.as_str()],
            "the post-refresh read is the restored saved-filter page"
        );
        assert!(state.graph_read_count() >= 3);
    });
    let columns = graph.read_with(cx, |graph, _| graph.column_widths());
    assert_eq!(columns.author, 220.0);
    assert_eq!(columns.date, 111.0);
    assert_eq!(columns.hash, 95.0);
}

#[gpui::test]
fn session_backed_file_view_toggle_does_not_change_the_global_default(
    cx: &mut TestAppContext,
) {
    let fixture = RestoreFixture::new("details-file-view", "unused");
    let (state, _graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    let global_before = fixture.session.preferences().details.file_view;
    assert_eq!(global_before, treering_core::types::FileView::Tree);

    state.update(cx, |state, cx| {
        let revision = state.graph_revision();
        assert!(state.select_row(revision, 0, cx));
    });
    wait_selector(cx, "detail-view-toggle");
    click_selector(cx, "detail-view-toggle");
    wait_until(cx, "repository file view recorded", |cx| {
        state.read_with(cx, |state, _| {
            state.repository_view().file_view == treering_core::types::FileViewType::List
        })
    });
    wait_until(cx, "repository file view saved", |cx| {
        state.read_with(cx, |state, _| state.view_save_count()) > 0
            && fixture.data.join("repo-states.json").exists()
    });

    let global_after = fixture.session.preferences().details.file_view;
    assert_eq!(
        global_after,
        treering_core::types::FileView::Tree,
        "a session-backed repository must not rewrite the global default"
    );
    let stored = fixture.session.reload_preferences().expect("reload preferences");
    assert_eq!(
        stored.preferences.details.file_view,
        treering_core::types::FileView::Tree,
        "the global preference file keeps its default"
    );
    assert_eq!(
        state.read_with(cx, |state, _| state.effective_file_view()),
        treering_core::types::FileViewType::List,
        "the repository override is what this repository shows"
    );
    let contents = fs::read_to_string(fixture.data.join("repo-states.json")).unwrap();
    assert!(contents.contains("\"fileView\":\"list\""), "{contents}");
}

#[gpui::test]
fn stale_details_file_view_click_after_rebinding_is_ignored(cx: &mut TestAppContext) {
    use gpui::prelude::*;
    use std::{cell::Cell, rc::Rc};

    struct RebindOnRelease {
        view: Entity<WindowView>,
        next_repo_id: Rc<Cell<Option<String>>>,
    }
    impl Render for RebindOnRelease {
        fn render(&mut self, _: &mut gpui::Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
            let state = self.view.read(cx).state();
            let next_repo_id = self.next_repo_id.clone();
            gpui::div().size_full().child(self.view.clone()).child(
                gpui::canvas(|_, _, _| (), move |_, (), window, _| {
                    window.on_mouse_event(move |_: &gpui::MouseUpEvent, phase, _, cx| {
                        if phase == gpui::DispatchPhase::Capture
                            && let Some(repo_id) = next_repo_id.take()
                        {
                            state.update(cx, |state, cx| {
                                let path = state.requested_path().to_path_buf();
                                state.open_session_repo(path, repo_id, None, cx);
                            });
                        }
                    });
                }).absolute().size_full(),
            )
        }
    }

    let fixture = RestoreFixture::new("details-stale-file-view", "unused");
    let next_repo_id = Rc::new(Cell::new(None));
    let (window, cx) = cx.add_window_view(|window, cx| RebindOnRelease {
        view: cx.new(|cx| WindowView::new_launch_with_session(
            None, fixture.session.clone(), fixture.jobs.clone(), window, cx,
        )),
        next_repo_id: next_repo_id.clone(),
    });
    let state = window.read_with(cx, |root, cx| root.view.read(cx).state());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    wait_selector(cx, "detail-view-toggle");
    let gate = state.update(cx, |state, _| state.install_view_restore_gate());
    let epoch = state.read_with(cx, |state, _| state.repo_epoch());
    next_repo_id.set(Some(fixture.reopen()));
    // Capture rebinds the repository; the old frame's click then bubbles in
    // the same dispatch, before GPUI can replace the painted hit target.
    click_selector(cx, "detail-view-toggle");
    gate.open();
    wait_graph(&state, cx);
    wait_selector(cx, "detail-view-toggle");
    state.read_with(cx, |state, _| {
        assert_ne!(state.repo_epoch(), epoch, "the click rebinds before it bubbles");
        assert_eq!(state.repository_view().file_view, FileViewType::Default);
        assert_eq!(state.effective_file_view(), FileViewType::Tree);
        assert_eq!(state.view_save_count(), 0);
    });
    assert_eq!(
        fixture.session.preferences().details.file_view,
        treering_core::types::FileView::Tree,
    );
}

#[gpui::test]
fn find_branch_picker_uses_the_repository_remote_override(cx: &mut TestAppContext) {
    let fixture = RestoreFixture::new("find-picker-remotes", "unused");
    // A remote-tracking ref makes the picker have something to hide.
    let head = git(&fixture.root, &fixture.home, &["rev-parse", "HEAD"]);
    git(
        &fixture.root,
        &fixture.home,
        &["update-ref", "refs/remotes/origin/main", &head],
    );
    let (state, _graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_options(
            ViewStatePatch {
                show_remote_branches: Some(Override::Disabled),
                ..ViewStatePatch::default()
            },
            cx,
        );
    });
    wait_until(cx, "hidden remote override", |cx| {
        state.read_with(cx, |state, _| {
            !state.effective_graph_options().show_remote_branches
        })
    });
    wait_graph(&state, cx);

    click_selector(cx, "find-branch-toggle");
    assert!(
        cx.debug_bounds("find-branch-option-refs/heads/main").is_some(),
        "the local branch stays listed"
    );
    assert!(
        cx.debug_bounds("find-branch-option-refs/remotes/origin/main").is_none(),
        "the picker must honor the repository's showRemoteBranches override"
    );
}

#[gpui::test]
fn graph_row_planning_uses_the_repository_stash_override(cx: &mut TestAppContext) {
    use treering::data::{LoadedGraph, repo_graph_from_result};
    use treering_core::types::LoadGraphRequest;

    let fixture = RestoreFixture::new("rows-stash", "unused");
    fs::write(fixture.root.join("stash-me.txt"), b"stash me\n").unwrap();
    git(
        &fixture.root,
        &fixture.home,
        &["stash", "push", "-u", "-m", "wip stash"],
    );
    let stash_oid = git(&fixture.root, &fixture.home, &["rev-parse", "refs/stash"]);
    let (state, graph, cx) = mount(cx, fixture.session.clone(), fixture.jobs.clone());
    state.update(cx, |state, cx| {
        state.open_session_repo(fixture.root.clone(), fixture.repo_id.clone(), None, cx)
    });
    wait_graph(&state, cx);
    state.update(cx, |state, cx| {
        state.note_view_options(
            ViewStatePatch {
                show_stashes: Some(Override::Disabled),
                ..ViewStatePatch::default()
            },
            cx,
        );
    });
    wait_until(cx, "hidden stash override", |cx| {
        state.read_with(cx, |state, _| {
            !state.effective_graph_options().show_stashes
        })
    });
    wait_graph(&state, cx);

    // A fixture page loaded with the global default still carries the stash
    // commit. The row planner must honor the repository override and omit it.
    let request = state.read_with(cx, |state, _| {
        let mut options = state.graph_request().options.clone();
        options.show_stashes = true;
        (state.repo_session().map(|repo| repo.repo_id.clone()), options)
    });
    let (Some(repo_id), options) = request else {
        panic!("session-backed fixture");
    };
    let page = fixture
        .session
        .load_graph(
            LoadGraphRequest::Load {
                request_id: "rows-stash-page".into(),
                repo_id: repo_id.clone(),
                selection: treering_core::types::GraphSelection::All,
                options,
                count: 50,
            },
            Default::default(),
        )
        .expect("stash fixture page");
    assert!(
        page.commits.iter().any(|commit| commit.stash.is_some()),
        "the published page does carry the stash commit"
    );
    let refs = fixture
        .session
        .retained_native_refs(&repo_id, &page.query_id)
        .expect("fixture refs");
    let path_label = fixture.root.display().to_string();
    let view = repo_graph_from_result(&page, &refs, &path_label, false).expect("projection");
    let revision = state.read_with(cx, |state, _| state.graph_revision());
    state.update(cx, |state, cx| {
        assert!(state.publish_session_graph(
            revision,
            LoadedGraph {
                view,
                result: Arc::new(page),
                native_refs: refs,
            },
            cx,
        ));
    });
    wait_until(cx, "rows planned without stash", |cx| {
        graph.read_with(cx, |graph, _| {
            !graph
                .rows()
                .iter()
                .any(|row| matches!(row, treering::graph::rows::DisplayRow::Stash { .. }))
        })
    });
    state.read_with(cx, |state, _| {
        assert!(
            !state.effective_graph_options().show_stashes,
            "the effective option is the disabled repository override"
        );
    });

    // Enabling the override is the newest edit; the planner must now include
    // the stash row from the same page once the ordinary reload republishes.
    state.update(cx, |state, cx| {
        state.note_view_options(
            ViewStatePatch {
                show_stashes: Some(Override::Enabled),
                ..ViewStatePatch::default()
            },
            cx,
        );
    });
    wait_graph(&state, cx);
    wait_until(cx, "rows planned with stash", |cx| {
        graph.read_with(cx, |graph, _| {
            graph
                .rows()
                .iter()
                .any(|row| matches!(row, treering::graph::rows::DisplayRow::Stash { .. }))
        })
    });
    assert!(
        state.read_with(cx, |state, _| state.effective_graph_options().show_stashes),
        "the enabled override is effective"
    );
    let _ = stash_oid;
}
