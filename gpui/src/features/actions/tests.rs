//! Headless real-Git acceptance for the actions feature.
//!
//! Every fixture is an exclusive temporary directory owned by this test binary.
//! No operation ever runs against a user repository. The fixture Git commands
//! use the same isolated home/config the service receives through
//! `UserEnv::for_test`, so hooks, filters and user config cannot leak in.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use treering_core::exec::{CancelToken, UserEnv};
use treering_core::types::{ActionStatus, HeadKind, ResetMode, TagType};
use gpui::{
    AppContext as _, Entity, IntoElement, Modifiers, MouseButton, Render, TestAppContext, div,
    point, prelude::*, px,
};

use crate::app_state::{AppState, ContextTarget};
use crate::data::load_repo;
use crate::graph::ROW_HEIGHT;
use crate::jobs::Jobs;
use crate::view::WindowView;

use super::controller::{ActionsController, Phase};
use super::copy;
use super::engine::{ActionEngine, ActionEnvironment, LocalAction, LocalTarget};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn git_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("TEST_GIT") {
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute() && path.is_file(),
            "TEST_GIT must be absolute"
        );
        return std::fs::canonicalize(path).unwrap();
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("git");
            if candidate.is_file() {
                return std::fs::canonicalize(candidate).unwrap();
            }
        }
    }
    panic!("git executable not found");
}

fn path_value(path: &Path) -> std::ffi::OsString {
    let mut values = vec![
        path.to_path_buf(),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ];
    values.extend(
        std::env::var_os("PATH")
            .into_iter()
            .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>()),
    );
    let mut unique = Vec::new();
    for value in values {
        if !unique.contains(&value) {
            unique.push(value);
        }
    }
    std::env::join_paths(unique).unwrap()
}

struct Fixture {
    root: PathBuf,
    repo: PathBuf,
    home: PathBuf,
    global_config: PathBuf,
    git: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = loop {
            let candidate = std::env::temp_dir().join(format!(
                "treering-actions-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            match std::fs::create_dir(&candidate) {
                Ok(()) => break std::fs::canonicalize(candidate).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("fixture root: {error}"),
            }
        };
        let repo = root.join("repo");
        let home = root.join("home");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        let global_config = home.join("gitconfig");
        std::fs::write(
            &global_config,
            b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n",
        )
        .unwrap();
        let fixture = Self {
            root,
            repo,
            home,
            global_config,
            git: git_binary(),
        };
        fixture.git(&["init", "-q", "--initial-branch=main"]);
        fixture
    }

    fn git_command(&self) -> Command {
        let mut command = Command::new(&self.git);
        assert!(self.repo.starts_with(&self.root));
        command
            .current_dir(&self.repo)
            .env_clear()
            .env("HOME", &self.home)
            .env("PATH", path_value(self.git.parent().unwrap()))
            .env("GIT_CONFIG_GLOBAL", &self.global_config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Fixture")
            .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
            .env("GIT_COMMITTER_NAME", "Fixture")
            .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid");
        command
    }

    fn git(&self, args: &[&str]) -> String {
        let output = self.git_command().args(args).output().unwrap();
        assert!(
            output.status.success(),
            "fixture git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn write(&self, path: &str, contents: &[u8]) {
        let path = self.repo.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, contents).unwrap();
    }

    fn commit_file(&self, path: &str, contents: &[u8], message: &str) -> String {
        self.write(path, contents);
        self.git(&["add", path]);
        self.git(&["commit", "-q", "-m", message]);
        self.oid("HEAD")
    }

    fn oid(&self, reference: &str) -> String {
        self.git(&["rev-parse", reference])
    }

    fn peeled_oid(&self, reference: &str) -> String {
        self.git(&["rev-parse", &format!("{reference}^{{commit}}")])
    }

    fn symbolic_ref(&self) -> String {
        self.git(&["rev-parse", "--abbrev-ref", "HEAD"])
    }

    fn ref_exists(&self, reference: &str) -> bool {
        let status = self
            .git_command()
            .args(["show-ref", "--verify", "--quiet", reference])
            .status()
            .unwrap();
        status.success()
    }

    fn branch(&self, name: &str) {
        self.git(&["branch", name]);
    }

    fn switch(&self, name: &str) {
        self.git(&["switch", "-q", name]);
    }

    fn switch_create(&self, name: &str) {
        self.git(&["switch", "-q", "-c", name]);
    }

    fn remote_ref(&self, raw: &str, oid: &str) {
        self.git(&["update-ref", raw, oid]);
    }

    fn executable(&self, path: &str, body: &[u8]) {
        use std::os::unix::fs::PermissionsExt;
        use std::process::Stdio;
        let path = self.repo.join(path);
        assert!(path.starts_with(&self.root));
        let input = path.with_extension("fixture-input");
        let errors = path.with_extension("fixture-errors");
        std::fs::write(&input, body).unwrap();
        let status = Command::new("/bin/sh")
            .arg("-c")
            .arg("if [ -p /dev/stdin ]; then echo 'fixture stdin must be a regular file, not a pipe' >&2; exit 1; fi\n/bin/cat > \"$1\"")
            .arg("fixture-executable")
            .arg(&path)
            .stdin(Stdio::from(std::fs::File::open(&input).unwrap()))
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&errors).unwrap()))
            .status()
            .unwrap();
        let stderr = std::fs::read(&errors).unwrap_or_default();
        std::fs::remove_file(&input).unwrap();
        std::fs::remove_file(&errors).unwrap();
        assert!(
            status.success(),
            "fixture executable writer failed: {}",
            String::from_utf8_lossy(&stderr)
        );
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

struct Harness {
    state: Entity<AppState>,
    controller: Entity<ActionsController>,
    engine: Arc<ActionEngine>,
}

impl Harness {
    fn new(fixture: &Fixture, cx: &mut TestAppContext) -> Self {
        let graph = load_repo(&fixture.repo, 1_000).expect("load fixture graph");
        let path = fixture.repo.clone();
        let state = cx.new(|cx| {
            let mut state = AppState::new(path, Jobs::default(), cx);
            let revision = state.graph_revision();
            state.publish_graph(revision, Arc::new(graph), cx);
            state
        });
        let environment = ActionEnvironment {
            user_env: UserEnv::for_test(&fixture.home, &fixture.global_config, &fixture.git),
            data_root: fixture.root.clone(),
        };
        let engine = Arc::new(ActionEngine::new(environment, cx.executor().clone()));
        let controller =
            cx.new(|cx| ActionsController::new_with_engine(state.clone(), engine.clone(), cx));
        Self {
            state,
            controller,
            engine,
        }
    }

    fn commit_target(&self, oid: &str, cx: &TestAppContext) -> ContextTarget {
        let (repo_epoch, graph_revision) = self
            .state
            .read_with(cx, |state, _| (state.repo_epoch(), state.graph_revision()));
        ContextTarget {
            repo_epoch,
            graph_revision,
            target: crate::app_state::RowTarget::Commit { oid: oid.to_owned() },
            raw_ref: None,
            position: point(px(10.0), px(10.0)),
        }
    }

    fn ref_target(&self, raw: &[u8], oid: &str, cx: &TestAppContext) -> ContextTarget {
        ContextTarget {
            raw_ref: Some(raw.to_vec()),
            ..self.commit_target(oid, cx)
        }
    }

    fn start(
        &self,
        target: ContextTarget,
        intent: LocalAction,
        cx: &mut TestAppContext,
    ) -> Result<(), ()> {
        self.controller.update(cx, |controller, cx| {
            controller.start_for_test(target, intent, cx)
        })
    }

    fn prepare(
        &self,
        target: ContextTarget,
        cx: &mut TestAppContext,
    ) -> std::sync::Arc<super::engine::PreparedAction> {
        self.controller
            .read_with(cx, |controller, cx| controller.prepared_for_test(target, cx))
            .expect("prepare authority")
    }

    fn start_prepared(
        &self,
        prepared: std::sync::Arc<super::engine::PreparedAction>,
        intent: LocalAction,
        cx: &mut TestAppContext,
    ) -> Result<(), ()> {
        self.controller.update(cx, |controller, cx| {
            controller.start_prepared_for_test(prepared, intent, cx)
        })
    }

    fn settle(&self, cx: &mut TestAppContext) -> Phase {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            cx.executor().advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            let phase = self
                .controller
                .read_with(cx, |controller, _| controller.phase());
            if phase != Phase::Running && phase != Phase::Cancelling {
                return phase;
            }
            assert!(
                Instant::now() < deadline,
                "action did not settle; phase {phase:?}"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn graph_revision(&self, cx: &TestAppContext) -> u64 {
        self.state.read_with(cx, |state, _| state.graph_revision())
    }

    fn result_status(&self, cx: &TestAppContext) -> Option<ActionStatus> {
        self.controller.read_with(cx, |controller, _| {
            controller.result().map(|result| result.status)
        })
    }
}

fn block_before_run(engine: &ActionEngine) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let release = Arc::new(Mutex::new(release_rx));
    engine.set_before_run_hook(Some(Arc::new(move || {
        let _ = entered_tx.send(());
        let _ = release.lock().unwrap().recv();
    })));
    (entered_rx, release_tx)
}

fn wait_entered(entered: &mpsc::Receiver<()>) {
    entered
        .recv_timeout(Duration::from_secs(20))
        .expect("action worker must reach the pre-write gate");
}

fn cancel_at_admission(engine: &ActionEngine) -> mpsc::Receiver<()> {
    let (entered_tx, entered_rx) = mpsc::channel();
    engine.set_before_admit_hook(Some(Arc::new(move |cancel: &CancelToken| {
        cancel.cancel();
        let _ = entered_tx.send(());
    })));
    entered_rx
}

#[gpui::test]
fn commit_and_ref_menus_use_only_the_approved_first_batch(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let head = fixture.oid("HEAD");
    let target = harness.commit_target(&head, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(target, cx)
    });
    let labels = harness
        .controller
        .read_with(cx, |controller, _| controller.menu_labels());
    assert_eq!(
        labels,
        vec![
            copy::MENU_CHECKOUT_COMMIT,
            copy::MENU_CREATE_BRANCH,
            copy::MENU_ADD_TAG,
            copy::MENU_MERGE,
            copy::MENU_REBASE,
            copy::MENU_CHERRY_PICK,
            copy::MENU_REVERT,
            copy::MENU_RESET,
            copy::MENU_DROP_COMMIT,
            copy::MENU_COPY_COMMIT_HASH,
            copy::MENU_COPY_SHORT_HASH,
            copy::MENU_COPY_SUBJECT,
        ]
    );

    let feature_target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(feature_target, cx)
    });
    let labels = harness
        .controller
        .read_with(cx, |controller, _| controller.menu_labels());
    assert_eq!(
        labels,
        vec![
            copy::MENU_CHECKOUT,
            copy::MENU_RENAME,
            copy::MENU_DELETE,
            copy::MENU_MERGE,
            copy::MENU_REBASE,
            copy::MENU_COPY_BRANCH_NAME,
            copy::MENU_SELECT_IN_FILTER,
        ]
    );
}

#[gpui::test]
fn checkout_commit_and_branches_succeed_on_real_git(cx: &mut TestAppContext) {
    // Detached checkout.
    {
        let fixture = Fixture::new();
        let first = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.commit_file("a.txt", b"two\n", "two");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&first, cx);
        harness
            .start(
                target,
                LocalAction::CheckoutCommit { oid: first.clone() },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert_eq!(fixture.symbolic_ref(), "HEAD");
        assert_eq!(fixture.oid("HEAD"), first);
    }

    // Local branch checkout.
    {
        let fixture = Fixture::new();
        fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("feature");
        let harness = Harness::new(&fixture, cx);
        let oid = fixture.oid("refs/heads/feature");
        let target = harness.ref_target(b"refs/heads/feature", &oid, cx);
        let revision = harness.graph_revision(cx);
        harness
            .start(
                target,
                LocalAction::CheckoutBranch {
                    raw_ref: b"refs/heads/feature".to_vec(),
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(fixture.symbolic_ref(), "feature");
        assert_eq!(
            harness.graph_revision(cx),
            revision + 1,
            "a successful write must request a graph refresh"
        );
    }

    // Remote-tracking checkout creates the local tracking branch without a network call.
    {
        let fixture = Fixture::new();
        let oid = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.git(&[
            "remote",
            "add",
            "origin",
            "https://example.invalid/origin.git",
        ]);
        fixture.remote_ref("refs/remotes/origin/remote-feature", &oid);
        let harness = Harness::new(&fixture, cx);
        let target = harness.ref_target(b"refs/remotes/origin/remote-feature", &oid, cx);
        harness
            .start(
                target,
                LocalAction::CheckoutRemoteBranch {
                    raw_ref: b"refs/remotes/origin/remote-feature".to_vec(),
                    branch_name: "remote-feature".to_owned(),
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(fixture.symbolic_ref(), "remote-feature");
        assert_eq!(fixture.oid("refs/heads/remote-feature"), oid);
    }
}

#[gpui::test]
fn branch_create_rename_delete_succeed_on_real_git(cx: &mut TestAppContext) {
    // Create with checkout.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&head, cx);
        harness
            .start(
                target,
                LocalAction::CreateBranch {
                    target_oid: head.clone(),
                    name: "created".to_owned(),
                    checkout: true,
                    force: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(fixture.symbolic_ref(), "created");
        assert_eq!(fixture.oid("refs/heads/created"), head);
    }

    // Rename (including HEAD moving with it).
    {
        let fixture = Fixture::new();
        fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("old-name");
        fixture.switch("old-name");
        let harness = Harness::new(&fixture, cx);
        let oid = fixture.oid("refs/heads/old-name");
        let target = harness.ref_target(b"refs/heads/old-name", &oid, cx);
        harness
            .start(
                target,
                LocalAction::RenameBranch {
                    raw_ref: b"refs/heads/old-name".to_vec(),
                    new_name: "new-name".to_owned(),
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(fixture.symbolic_ref(), "new-name");
        assert_eq!(fixture.oid("refs/heads/new-name"), oid);
        assert!(!fixture.ref_exists("refs/heads/old-name"));
    }

    // Delete a fully merged non-current branch.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("gone");
        let harness = Harness::new(&fixture, cx);
        let target = harness.ref_target(b"refs/heads/gone", &head, cx);
        harness
            .start(
                target,
                LocalAction::DeleteBranch {
                    raw_ref: b"refs/heads/gone".to_vec(),
                    force: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert!(!fixture.ref_exists("refs/heads/gone"));
    }
}

#[gpui::test]
fn merge_rebase_cherry_pick_revert_reset_succeed_on_real_git(cx: &mut TestAppContext) {
    // Merge with a real merge commit.
    {
        let fixture = Fixture::new();
        fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("feature");
        fixture.switch("feature");
        fixture.commit_file("feature.txt", b"feature\n", "feature");
        fixture.switch("main");
        fixture.commit_file("a.txt", b"two\n", "two");
        let harness = Harness::new(&fixture, cx);
        let oid = fixture.oid("refs/heads/feature");
        let target = harness.ref_target(b"refs/heads/feature", &oid, cx);
        harness
            .start(
                target,
                LocalAction::Merge {
                    target: LocalTarget::Ref(b"refs/heads/feature".to_vec()),
                    no_fast_forward: true,
                    squash: false,
                    no_commit: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert_eq!(
            fixture
                .git(&["show", "-s", "--format=%P", "HEAD"])
                .split_whitespace()
                .count(),
            2
        );
    }

    // Rebase topic onto the new main tip.
    {
        let fixture = Fixture::new();
        fixture.commit_file("base.txt", b"base\n", "base");
        fixture.switch_create("topic");
        fixture.commit_file("topic.txt", b"topic\n", "topic");
        fixture.switch("main");
        let main = fixture.commit_file("main.txt", b"main\n", "main");
        fixture.switch("topic");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&main, cx);
        harness
            .start(
                target,
                LocalAction::Rebase {
                    target: LocalTarget::Commit(main.clone()),
                    ignore_date: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert_eq!(fixture.git(&["rev-parse", "HEAD^"]), main);
        assert_eq!(fixture.symbolic_ref(), "topic");
    }

    // Cherry-pick a side commit onto main.
    {
        let fixture = Fixture::new();
        fixture.commit_file("base.txt", b"base\n", "base");
        fixture.switch_create("side");
        let side = fixture.commit_file("side.txt", b"side\n", "side");
        fixture.switch("main");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&side, cx);
        harness
            .start(
                target,
                LocalAction::CherryPick {
                    oid: side.clone(),
                    parent_index: None,
                    record_origin: false,
                    no_commit: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert_eq!(fixture.git(&["show", "-s", "--format=%s", "HEAD"]), "side");
        assert!(fixture.repo.join("side.txt").is_file());
    }

    // Revert the tip commit and observe the inverse change.
    {
        let fixture = Fixture::new();
        fixture.commit_file("base.txt", b"base\n", "base");
        let change = fixture.commit_file("revert.txt", b"present\n", "change");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&change, cx);
        harness
            .start(
                target,
                LocalAction::Revert {
                    oid: change,
                    parent_index: None,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert!(!fixture.repo.join("revert.txt").is_file());
        assert_eq!(
            fixture.git(&["show", "-s", "--format=%s", "HEAD"]),
            "Revert \"change\""
        );
    }

    // Mixed reset moves HEAD and keeps the worktree file.
    {
        let fixture = Fixture::new();
        let first = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.commit_file("b.txt", b"two\n", "two");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&first, cx);
        harness
            .start(
                target,
                LocalAction::ResetBranch {
                    oid: first.clone(),
                    mode: ResetMode::Mixed,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert_eq!(fixture.oid("HEAD"), first);
        assert!(fixture.repo.join("b.txt").is_file());
        assert_eq!(fixture.git(&["status", "--porcelain", "b.txt"]), "?? b.txt");
    }
}

#[gpui::test]
fn tag_create_and_delete_succeed_on_real_git(cx: &mut TestAppContext) {
    // Annotated tag creation.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        let harness = Harness::new(&fixture, cx);
        let target = harness.commit_target(&head, cx);
        harness
            .start(
                target,
                LocalAction::AddTag {
                    target_oid: head.clone(),
                    name: "v1".to_owned(),
                    tag_type: TagType::Annotated,
                    message: "release".to_owned(),
                    force: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(fixture.git(&["cat-file", "-t", "refs/tags/v1"]), "tag");
        assert_eq!(fixture.peeled_oid("refs/tags/v1"), head);
    }

    // Tag deletion.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.git(&["tag", "-a", "old", "-m", "old"]);
        let harness = Harness::new(&fixture, cx);
        let tag_oid = fixture.peeled_oid("refs/tags/old");
        let target = harness.ref_target(b"refs/tags/old", &tag_oid, cx);
        harness
            .start(
                target,
                LocalAction::DeleteTag {
                    raw_ref: b"refs/tags/old".to_vec(),
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
        assert!(!fixture.ref_exists("refs/tags/old"));
        assert_eq!(fixture.oid("HEAD"), head);
    }
}

#[gpui::test]
fn cancel_before_write_leaves_the_repository_unchanged(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let (entered, release) = block_before_run(&harness.engine);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness
        .start(
            target,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    wait_entered(&entered);
    harness
        .controller
        .update(cx, |controller, cx| controller.cancel_for_test(cx));
    release.send(()).unwrap();
    assert_eq!(harness.settle(cx), Phase::Result);
    let result = harness
        .controller
        .read_with(cx, |controller, _| controller.result().cloned())
        .expect("cancelled result");
    assert_eq!(result.status, ActionStatus::Cancelled);
    assert_eq!(fixture.symbolic_ref(), "main");
    assert_eq!(fixture.oid("HEAD"), head);
}

#[gpui::test]
fn second_write_is_rejected_while_the_first_is_running(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let (entered, release) = block_before_run(&harness.engine);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness
        .start(
            target.clone(),
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    wait_entered(&entered);
    let second = harness.start(
        target,
        LocalAction::CheckoutBranch {
            raw_ref: b"refs/heads/main".to_vec(),
        },
        cx,
    );
    assert!(second.is_err(), "a second write must be rejected");
    assert_eq!(
        harness
            .controller
            .read_with(cx, |controller, _| controller.phase()),
        Phase::Running
    );
    assert!(
        harness
            .controller
            .read_with(cx, |controller, _| controller
                .error()
                .unwrap_or_default()
                .to_string())
            .contains(copy::BLOCKED)
    );
    release.send(()).unwrap();
    let phase = harness.settle(cx);
    let status = harness.result_status(cx);
    let error = harness
        .controller
        .read_with(cx, |controller, _| controller.error().map(str::to_string));
    assert_eq!(phase, Phase::Result, "status={status:?} error={error:?}");
    assert_eq!(status, Some(ActionStatus::Succeeded), "error={error:?}");
    assert_eq!(fixture.symbolic_ref(), "feature");
}

#[gpui::test]
fn failure_and_partial_success_are_visible(cx: &mut TestAppContext) {
    // A merge conflict is a trusted failed result, not a silent success.
    {
        let fixture = Fixture::new();
        fixture.commit_file("a.txt", b"base\n", "base");
        fixture.branch("side");
        fixture.switch("side");
        fixture.commit_file("a.txt", b"side\n", "side");
        fixture.switch("main");
        fixture.commit_file("a.txt", b"main\n", "main");
        let harness = Harness::new(&fixture, cx);
        let oid = fixture.oid("refs/heads/side");
        let target = harness.ref_target(b"refs/heads/side", &oid, cx);
        harness
            .start(
                target,
                LocalAction::Merge {
                    target: LocalTarget::Ref(b"refs/heads/side".to_vec()),
                    no_fast_forward: true,
                    squash: false,
                    no_commit: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        assert_eq!(harness.result_status(cx), Some(ActionStatus::Failed));
        let result = harness
            .controller
            .read_with(cx, |controller, _| controller.result().cloned())
            .unwrap();
        assert!(
            result
                .steps
                .iter()
                .any(|step| step.status == treering_core::types::StepStatus::Failed)
        );
        assert!(
            fixture
                .git(&["status", "--porcelain"])
                .lines()
                .any(|line| line.starts_with("UU"))
        );
    }

    // A squash merge succeeds, then the commit step fails: the result must say partial.
    {
        let fixture = Fixture::new();
        fixture.commit_file("base.txt", b"base\n", "base");
        fixture.branch("side");
        fixture.switch("side");
        fixture.commit_file("side.txt", b"side\n", "side");
        fixture.switch("main");
        fixture.commit_file("main.txt", b"main\n", "main");
        fixture.executable(".git/hooks/pre-commit", b"#!/bin/sh\nexit 1\n");
        let harness = Harness::new(&fixture, cx);
        let oid = fixture.oid("refs/heads/side");
        let target = harness.ref_target(b"refs/heads/side", &oid, cx);
        harness
            .start(
                target,
                LocalAction::Merge {
                    target: LocalTarget::Ref(b"refs/heads/side".to_vec()),
                    no_fast_forward: false,
                    squash: true,
                    no_commit: false,
                },
                cx,
            )
            .unwrap();
        assert_eq!(harness.settle(cx), Phase::Result);
        let result = harness
            .controller
            .read_with(cx, |controller, _| controller.result().cloned())
            .unwrap();
        assert_eq!(result.status, ActionStatus::Failed);
        assert_eq!(
            result.steps[0].status,
            treering_core::types::StepStatus::Succeeded
        );
        assert_eq!(
            result.steps[1].status,
            treering_core::types::StepStatus::Failed
        );
        assert_eq!(
            copy::action_summary(&result),
            "操作部分完成，部分步骤失败。"
        );
    }
}

#[gpui::test]
fn force_delete_is_a_fresh_explicit_request(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("base.txt", b"base\n", "base");
    fixture.switch_create("unmerged");
    fixture.commit_file("unmerged.txt", b"unmerged\n", "unmerged");
    fixture.switch("main");
    let harness = Harness::new(&fixture, cx);
    let oid = fixture.oid("refs/heads/unmerged");
    let target = harness.ref_target(b"refs/heads/unmerged", &oid, cx);
    harness
        .start(
            target,
            LocalAction::DeleteBranch {
                raw_ref: b"refs/heads/unmerged".to_vec(),
                force: false,
            },
            cx,
        )
        .unwrap();
    assert_eq!(harness.settle(cx), Phase::ConfirmForce);
    assert_eq!(
        harness.controller.read_with(cx, |controller, _| controller
            .confirm_branch()
            .map(str::to_string)),
        Some("unmerged".to_owned())
    );
    assert!(fixture.ref_exists("refs/heads/unmerged"));
    harness
        .controller
        .update(cx, |controller, cx| controller.confirm_force_for_test(cx));
    assert_eq!(harness.settle(cx), Phase::Result);
    assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
    assert!(!fixture.ref_exists("refs/heads/unmerged"));
}

struct ActionsRoot {
    controller: Entity<ActionsController>,
}

impl Render for ActionsRoot {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div().size_full().child(self.controller.clone())
    }
}

#[gpui::test]
fn mounted_overlay_opens_a_context_menu_and_renders_the_action_dialog(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"one\n", "one");
    let graph = load_repo(&fixture.repo, 1_000).unwrap();
    let (window_view, cx) = cx.add_window_view(|window, cx| {
        WindowView::new_loaded(fixture.repo.clone(), graph, Jobs::default(), window, cx)
    });
    let _ = window_view;
    let list = cx.debug_bounds("treering-list").expect("graph list must render");
    cx.simulate_mouse_down(
        point(
            list.origin.x + px(300.0),
            list.origin.y + px(ROW_HEIGHT / 2.0),
        ),
        MouseButton::Right,
        Modifiers::none(),
    );
    cx.run_until_parked();
    let deadline = Instant::now() + Duration::from_secs(15);
    while cx.debug_bounds("treering-action-menu").is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert!(
        cx.debug_bounds("treering-action-menu").is_some(),
        "right-clicking a commit row must open the action menu"
    );
    let create = cx
        .debug_bounds("treering-action-item-1")
        .expect("create-branch menu entry must render");
    cx.simulate_click(
        point(
            create.origin.x + create.size.width / 2.0,
            create.origin.y + create.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("treering-action-dialog").is_some());
    assert!(cx.debug_bounds("treering-action-title-创建分支").is_some());
    assert!(cx.debug_bounds("treering-action-text").is_some());
}

#[gpui::test]
fn dialog_cancel_closes_the_sheet(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(&fixture, cx);
    let head = fixture.oid("HEAD");
    let target = harness.commit_target(&head, cx);
    let (window, cx) = cx.add_window_view(|_, _| ActionsRoot {
        controller: harness.controller.clone(),
    });
    let _ = window;
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(target, cx)
    });
    cx.run_until_parked();
    let create = cx
        .debug_bounds("treering-action-item-1")
        .expect("create-branch menu entry must render");
    cx.simulate_click(
        point(
            create.origin.x + create.size.width / 2.0,
            create.origin.y + create.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(
        harness
            .controller
            .read_with(cx, |controller, _| controller.dialog_open())
    );
    let cancel = cx
        .debug_bounds("treering-action-cancel")
        .expect("cancel button must render");
    cx.simulate_click(
        point(
            cancel.origin.x + cancel.size.width / 2.0,
            cancel.origin.y + cancel.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert!(
        !harness
            .controller
            .read_with(cx, |controller, _| controller.dialog_open())
    );
    assert_eq!(
        harness
            .controller
            .read_with(cx, |controller, _| controller.phase()),
        Phase::Idle
    );
}

#[gpui::test]
fn ref_moved_before_preparation_is_rejected_without_a_confirmation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let old = fixture.commit_file("base.txt", b"base\n", "base");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let target = harness.ref_target(b"refs/heads/feature", &old, cx);
    // Move the ref after the UI graph captured it. Preparation must refuse the
    // stale target before any dialog/confirmation is shown.
    fixture.switch("feature");
    fixture.commit_file("moved.txt", b"moved\n", "moved");
    fixture.switch("main");
    assert!(
        harness
            .start(
                target,
                LocalAction::CheckoutBranch {
                    raw_ref: b"refs/heads/feature".to_vec(),
                },
                cx,
            )
            .is_err(),
        "preparation must reject the moved target"
    );
    assert!(
        harness
            .controller
            .read_with(cx, |controller, _| controller
                .error()
                .unwrap_or_default()
                .to_string())
            .contains("仓库已变化")
    );
    assert_eq!(fixture.symbolic_ref(), "main");
    assert_eq!(fixture.oid("HEAD"), old);
}

#[gpui::test]
fn preview_preparation_never_requires_worktree_status(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(&fixture, cx);
    let options = harness.state.read_with(cx, |state, _| state.graph_query().options.clone());
    assert!(options.show_uncommitted, "the browser query may show worktree rows");
    // A dirty worktree would make a status read return an uncommitted summary.
    // The history-only action preview must not perform that read.
    std::fs::write(fixture.repo.join("a.txt"), b"dirty\n").unwrap();
    let prepared = harness
        .engine
        .prepare(
            &fixture.repo,
            &options,
            &harness.commit_target(&head, cx),
            None,
            None,
            Default::default(),
        )
        .expect("action preview must not read worktree status");
    assert!(prepared.graph.uncommitted.is_none(), "preview must not read worktree status");
    assert!(prepared.graph.commits.iter().any(|commit| commit.hash == head));
}

#[gpui::test]
fn ref_moved_after_preparation_is_rejected_before_write(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let old = fixture.commit_file("base.txt", b"base\n", "base");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let prepared = harness.prepare(
        harness.ref_target(b"refs/heads/feature", &old, cx),
        cx,
    );
    fixture.switch("feature");
    fixture.commit_file("moved.txt", b"moved\n", "moved");
    fixture.switch("main");
    let moved = fixture.oid("refs/heads/feature");
    harness
        .start_prepared(
            prepared,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    assert_eq!(harness.settle(cx), Phase::Error);
    assert!(
        harness
            .controller
            .read_with(cx, |controller, _| controller
                .error()
                .unwrap_or_default()
                .to_string())
            .contains("引用已在快照后移动")
    );
    assert_eq!(fixture.symbolic_ref(), "main");
    assert_eq!(fixture.oid("refs/heads/feature"), moved);
}

#[gpui::test]
fn force_replacement_is_bound_to_the_prepared_collision(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("base.txt", b"base\n", "base");
    fixture.branch("collision");
    let harness = Harness::new(&fixture, cx);
    let target = harness.commit_target(&head, cx);
    // The confirmation saw `collision` at `head`; move it after preparation.
    // Execution must not re-resolve the replacement against the moved ref.
    let prepared = harness.prepare(target, cx);
    assert_eq!(prepared.target_ref_id.as_deref(), None);
    fixture.switch("collision");
    fixture.commit_file("moved.txt", b"moved\n", "moved");
    fixture.switch("main");
    let moved = fixture.oid("refs/heads/collision");
    assert_ne!(moved, head);
    harness
        .start_prepared(
            prepared,
            LocalAction::CreateBranch {
                target_oid: head.clone(),
                name: "collision".to_owned(),
                checkout: false,
                force: true,
            },
            cx,
        )
        .unwrap();
    assert_eq!(harness.settle(cx), Phase::Error);
    let error = harness
        .controller
        .read_with(cx, |controller, _| controller
            .error()
            .unwrap_or_default()
            .to_string());
    assert!(error.contains("引用已在快照后移动"), "actual error: {error}");
    assert_eq!(fixture.oid("refs/heads/collision"), moved);
}

#[gpui::test]
fn typed_dialog_input_reaches_a_real_git_branch(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(&fixture, cx);
    let target = harness.commit_target(&head, cx);
    let (window, cx) = cx.add_window_view(|_, _| ActionsRoot {
        controller: harness.controller.clone(),
    });
    let _ = window;
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(target, cx)
    });
    cx.run_until_parked();
    let create = cx
        .debug_bounds("treering-action-item-1")
        .expect("create-branch menu entry must render");
    cx.simulate_click(
        point(
            create.origin.x + create.size.width / 2.0,
            create.origin.y + create.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    cx.simulate_input("from-ui");
    cx.run_until_parked();
    let trust = cx
        .debug_bounds("treering-action-trust")
        .expect("trust acknowledgement must render before a write");
    cx.simulate_click(
        point(
            trust.origin.x + trust.size.width / 2.0,
            trust.origin.y + trust.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    let submit = cx
        .debug_bounds("treering-action-submit")
        .expect("submit button must render");
    cx.simulate_click(
        point(
            submit.origin.x + submit.size.width / 2.0,
            submit.origin.y + submit.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    assert_eq!(harness.settle(cx), Phase::Result);
    assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
    assert!(fixture.ref_exists("refs/heads/from-ui"));
    assert_eq!(fixture.oid("refs/heads/from-ui"), head);
}

#[gpui::test]
fn cancellation_at_admission_is_the_job_token_and_leaves_no_write(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let entered = cancel_at_admission(&harness.engine);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness
        .start(
            target.clone(),
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    wait_entered(&entered);
    assert_eq!(harness.settle(cx), Phase::Result);
    assert_eq!(harness.result_status(cx), Some(ActionStatus::Cancelled));
    assert_eq!(fixture.symbolic_ref(), "main");
    assert_eq!(fixture.oid("HEAD"), head);

    // The cancelled admission released the one core action slot.
    harness.engine.set_before_admit_hook(None);
    harness
        .controller
        .update(cx, |controller, cx| controller.cancel_for_test(cx));
    harness
        .start(
            target,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    let phase = harness.settle(cx);
    let status = harness.result_status(cx);
    let error = harness
        .controller
        .read_with(cx, |controller, _| controller.error().map(str::to_string));
    assert_eq!(phase, Phase::Result, "status={status:?} error={error:?}");
    assert_eq!(status, Some(ActionStatus::Succeeded), "error={error:?}");
    assert_eq!(fixture.symbolic_ref(), "feature");
}

#[gpui::test]
fn duplicate_tip_attached_and_detached_head_are_read_from_the_prepared_graph(
    cx: &mut TestAppContext,
) {
    use super::controller::reset_destination_label;

    // Two local branches share the tip; HEAD is attached to `main`.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("twin");
        let harness = Harness::new(&fixture, cx);
        let prepared = harness.prepare(harness.commit_target(&head, cx), cx);
        assert_eq!(prepared.head.kind, HeadKind::Attached);
        assert_eq!(prepared.head.branch_name.as_deref(), Some("main"));
        assert_eq!(prepared.head.oid.as_deref(), Some(head.as_str()));
        assert_eq!(
            reset_destination_label(&prepared.head, &head),
            format!("将把本地分支“main”重置到 {}。", &head[..7])
        );
    }

    // Detached at the exact same duplicate tip must not be called attached.
    {
        let fixture = Fixture::new();
        let head = fixture.commit_file("a.txt", b"one\n", "one");
        fixture.branch("twin");
        fixture.git(&["switch", "--detach", &head]);
        let harness = Harness::new(&fixture, cx);
        let prepared = harness.prepare(harness.commit_target(&head, cx), cx);
        assert_eq!(prepared.head.kind, HeadKind::Detached);
        assert_eq!(prepared.head.branch_name, None);
        assert_eq!(prepared.head.oid.as_deref(), Some(head.as_str()));
        assert_eq!(
            reset_destination_label(&prepared.head, &head),
            format!(
                "当前处于分离 HEAD；重置会将 HEAD 移到 {}，不会移动任何本地分支。",
                &head[..7]
            )
        );
    }
}

#[gpui::test]
fn reset_refuses_a_head_change_after_preparation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("other");
    let harness = Harness::new(&fixture, cx);
    let prepared = harness.prepare(harness.commit_target(&head, cx), cx);
    assert_eq!(prepared.head.branch_name.as_deref(), Some("main"));
    fixture.switch("other");
    harness
        .start_prepared(
            prepared,
            LocalAction::ResetBranch {
                oid: head.clone(),
                mode: ResetMode::Mixed,
            },
            cx,
        )
        .unwrap();
    assert_eq!(harness.settle(cx), Phase::Error);
    assert!(
        harness
            .controller
            .read_with(cx, |controller, _| controller
                .error()
                .unwrap_or_default()
                .to_string())
            .contains("HEAD 已在快照后移动")
    );
    assert_eq!(fixture.symbolic_ref(), "other");
    assert_eq!(fixture.oid("HEAD"), head);
}

#[gpui::test]
fn revert_refuses_same_tip_branch_switch_after_confirmation(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("a.txt", b"one\n", "one");
    let tip = fixture.commit_file("a.txt", b"two\n", "two");
    fixture.branch("other");
    let harness = Harness::new(&fixture, cx);
    let prepared = harness.prepare(harness.commit_target(&tip, cx), cx);
    fixture.switch("other");
    harness.start_prepared(prepared, LocalAction::Revert {
        oid: tip.clone(), parent_index: None,
    }, cx).unwrap();
    assert_eq!(harness.settle(cx), Phase::Error);
    assert_eq!(fixture.oid("refs/heads/other"), tip);
    assert_eq!(std::fs::read(fixture.repo.join("a.txt")).unwrap(), b"two\n");
}

#[gpui::test]
fn same_commit_reannotation_before_preview_is_not_the_displayed_tag(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let tip = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.git(&["tag", "-a", "v1", "-m", "original"]);
    let harness = Harness::new(&fixture, cx);
    fixture.git(&["tag", "-f", "-a", "v1", "-m", "replacement"]);
    let target = harness.ref_target(b"refs/tags/v1", &tip, cx);
    assert!(harness.controller.read_with(cx, |controller, cx|
        controller.prepared_for_test(target, cx)).is_none());
    assert_eq!(fixture.peeled_oid("refs/tags/v1"), tip);
}

#[gpui::test]
fn prepared_repository_and_query_are_not_rebound_after_refresh(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let prepared = harness.prepare(
        harness.ref_target(b"refs/heads/feature", &head, cx),
        cx,
    );
    let other = Fixture::new();
    other.commit_file("b.txt", b"two\n", "two");
    harness.state.update(cx, |state, cx| {
        state.open_repo(other.repo.clone(), cx);
    });
    harness
        .start_prepared(
            prepared,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .err()
        .expect("a prepared repository must not be rebound after a switch");
    assert_eq!(fixture.symbolic_ref(), "main");
    assert!(!other.repo.join("feature").exists());

    // A graph revision change also requires a new preview.
    let harness = Harness::new(&fixture, cx);
    let prepared = harness.prepare(
        harness.ref_target(b"refs/heads/feature", &head, cx),
        cx,
    );
    harness.state.update(cx, |state, cx| state.refresh_graph(cx));
    harness
        .start_prepared(
            prepared,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .err()
        .expect("a stale graph revision must require a new preview");
    assert_eq!(fixture.symbolic_ref(), "main");
}

struct FocusRoot {
    original: Entity<super::text_field::TextField>,
    controller: Entity<ActionsController>,
}

impl Render for FocusRoot {
    fn render(
        &mut self,
        _window: &mut gpui::Window,
        _cx: &mut gpui::Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .child(self.original.clone())
            .child(self.controller.clone())
    }
}

#[gpui::test]
fn action_modal_takes_and_restores_focus_through_menu_and_dialog(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let original = cx.new(|cx| super::text_field::TextField::new("original", "", cx));
    let (window, cx) = cx.add_window_view(|_, _| FocusRoot {
        original: original.clone(),
        controller: harness.controller.clone(),
    });
    let _ = window;
    cx.run_until_parked();
    cx.update(|window, cx| {
        let handle = original.read(cx).focus_handle();
        window.focus(&handle);
    });
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(original.read(cx).focus_handle()),
            "the original control starts focused"
        );
    });

    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(target, cx)
    });
    cx.run_until_parked();
    let modal = harness
        .controller
        .read_with(cx, |controller, _| controller.focus_handle_for_test());
    cx.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(modal.clone()),
            "opening the menu moves focus into the ActionModal"
        );
    });

    // Delete branch is a non-text dialog; it must still take modal focus.
    let delete = cx
        .debug_bounds("treering-action-item-2")
        .expect("delete menu entry");
    cx.simulate_click(
        point(
            delete.origin.x + delete.size.width / 2.0,
            delete.origin.y + delete.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(modal.clone()),
            "a non-text dialog focuses the modal container"
        );
    });
    let cancel = cx
        .debug_bounds("treering-action-cancel")
        .expect("dialog cancel button");
    cx.simulate_click(
        point(
            cancel.origin.x + cancel.size.width / 2.0,
            cancel.origin.y + cancel.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    cx.update(|window, cx| {
        assert_eq!(
            window.focused(cx),
            Some(original.read(cx).focus_handle()),
            "final dismissal restores the original focus target"
        );
    });
}

#[gpui::test]
fn cancelling_an_active_fixture_write_stops_before_the_commit(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    fixture.commit_file("base.txt", b"base\n", "base");
    fixture.branch("side");
    fixture.switch("side");
    fixture.commit_file("side.txt", b"side\n", "side");
    fixture.switch("main");
    let main_head = fixture.commit_file("main.txt", b"main\n", "main");
    let started = fixture.repo.join("hook-started");
    let marker = started.to_string_lossy().to_string();
    fixture.executable(
        ".git/hooks/pre-commit",
        format!("#!/bin/sh\ntouch '{}'\nexec sleep 10\n", marker).as_bytes(),
    );
    let harness = Harness::new(&fixture, cx);
    let oid = fixture.oid("refs/heads/side");
    let target = harness.ref_target(b"refs/heads/side", &oid, cx);
    harness
        .start(
            target,
            LocalAction::Merge {
                target: LocalTarget::Ref(b"refs/heads/side".to_vec()),
                no_fast_forward: false,
                squash: true,
                no_commit: false,
            },
            cx,
        )
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !started.is_file() {
        assert!(Instant::now() < deadline, "fixture hook never started");
        std::thread::sleep(Duration::from_millis(10));
    }
    harness
        .controller
        .update(cx, |controller, cx| controller.cancel_for_test(cx));
    let phase = harness.settle(cx);
    assert_eq!(phase, Phase::Result, "active cancellation must settle visibly");
    assert_eq!(harness.result_status(cx), Some(ActionStatus::Cancelled));
    assert_eq!(
        fixture.oid("HEAD"),
        main_head,
        "the fixture commit hook must not complete after cancellation"
    );
}

#[gpui::test]
fn job_shutdown_cancels_before_admission_without_a_write(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    fixture.branch("feature");
    let harness = Harness::new(&fixture, cx);
    let (entered, release) = block_before_run(&harness.engine);
    let target = harness.ref_target(b"refs/heads/feature", &head, cx);
    harness
        .start(
            target,
            LocalAction::CheckoutBranch {
                raw_ref: b"refs/heads/feature".to_vec(),
            },
            cx,
        )
        .unwrap();
    wait_entered(&entered);
    let jobs = harness.state.read_with(cx, |state, _| state.jobs());
    jobs.cancel();
    release.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    while !jobs.is_finished() {
        assert!(Instant::now() < deadline, "worker did not observe shutdown");
        std::thread::sleep(Duration::from_millis(2));
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    }
    assert_eq!(fixture.symbolic_ref(), "main");
    assert_eq!(fixture.oid("HEAD"), head);
}

#[gpui::test]
fn tag_message_multiline_control_reaches_a_real_annotated_tag(cx: &mut TestAppContext) {
    let fixture = Fixture::new();
    let head = fixture.commit_file("a.txt", b"one\n", "one");
    let harness = Harness::new(&fixture, cx);
    let target = harness.commit_target(&head, cx);
    let (window, cx) = cx.add_window_view(|_, _| ActionsRoot {
        controller: harness.controller.clone(),
    });
    let _ = window;
    harness.controller.update(cx, |controller, cx| {
        controller.open_menu_for_test(target, cx)
    });
    cx.run_until_parked();
    let add_tag = cx
        .debug_bounds("treering-action-item-2")
        .expect("add-tag menu entry must render");
    cx.simulate_click(
        point(
            add_tag.origin.x + add_tag.size.width / 2.0,
            add_tag.origin.y + add_tag.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.run_until_parked();
    cx.simulate_input("v1");
    let message = cx
        .debug_bounds("treering-action-tag-message")
        .expect("the tag message is a multiline control");
    assert!(
        message.size.height > px(28.0),
        "the tag message control must be taller than a single line"
    );
    cx.simulate_click(
        point(
            message.origin.x + message.size.width / 2.0,
            message.origin.y + message.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    cx.simulate_input("line one");
    cx.simulate_keystrokes("enter");
    cx.simulate_input("line two");
    cx.run_until_parked();
    let trust = cx
        .debug_bounds("treering-action-trust")
        .expect("trust acknowledgement");
    cx.simulate_click(
        point(
            trust.origin.x + trust.size.width / 2.0,
            trust.origin.y + trust.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    let submit = cx
        .debug_bounds("treering-action-submit")
        .expect("submit button");
    cx.simulate_click(
        point(
            submit.origin.x + submit.size.width / 2.0,
            submit.origin.y + submit.size.height / 2.0,
        ),
        Modifiers::none(),
    );
    assert_eq!(harness.settle(cx), Phase::Result);
    assert_eq!(harness.result_status(cx), Some(ActionStatus::Succeeded));
    let contents = fixture.git(&["cat-file", "-p", "refs/tags/v1"]);
    assert!(
        contents.contains("line one\nline two"),
        "multiline message must survive into the annotated tag: {contents}"
    );
}
