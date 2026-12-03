//! Acceptance for the T15 repository-settings slice.
//!
//! Every fixture is disposable: a temporary HOME, application data directory
//! and real Git repository. Remote URLs only use `example.invalid`; no test
//! connects to a network or reads a user's real configuration. The slice is
//! unmounted until T14 provides the production action-owner adapter, so these
//! tests exercise reads and exact intent construction directly.
//!
//! Run headless with DISPLAY and WAYLAND_DISPLAY unset:
//! `cargo test -p treering --test repo_settings --locked`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use gpui::{AppContext, TestAppContext};
use treering::app_state::{AppEvent, AppState, RowTarget};
use treering::jobs::Jobs;
use treering::repo_settings::{
    ActionOwner, FormState, IntentError, PanelPhase, PanelState, RedactedUrl, RemoteInfo,
    RepoSettingsPanel, SubmitError, UrlIntent, action_failure_message, build_add_remote_intent,
    build_delete_remote_intent, build_edit_remote_intent, build_prune_remote_intent, mask_url,
    read_remotes, submit,
};
use treering::session::CoreSession;
use treering_core::exec::UserEnv;
use treering_core::types::{
    Action, AddProjectResult, ErrorCode, LoadHistoryRequest, RefreshProjectTreeRequest,
    RemoteConfig, RunActionRequest, UrlIntent as CoreUrlIntent,
};

const SYNTHETIC_CREDENTIAL: &str = concat!("synthetic", "-", "credential", "-", "fixture");
static NEXT: AtomicUsize = AtomicUsize::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let base = std::fs::canonicalize(std::env::temp_dir()).expect("canonical temp root");
        let path = base.join(format!(
            "treering-repo-settings-{}-{}-{label}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create fixture root");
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
        let path = PathBuf::from(path);
        assert!(
            path.is_absolute() && path.is_file(),
            "TEST_GIT must be an existing absolute executable"
        );
        return std::fs::canonicalize(path).expect("canonical TEST_GIT");
    }
    for directory in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
        let candidate = directory.join("git");
        if candidate.is_file() {
            return std::fs::canonicalize(candidate).expect("canonical git");
        }
    }
    panic!("git executable not found; set TEST_GIT to an absolute Git >= 2.47");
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_AUTHOR_NAME", "Fixture")
        .env("GIT_AUTHOR_EMAIL", "fixture@example.invalid")
        .env("GIT_COMMITTER_NAME", "Fixture")
        .env("GIT_COMMITTER_EMAIL", "fixture@example.invalid")
        .output()
        .expect("run fixture git");
    assert!(
        output.status.success(),
        "fixture git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn init_repo(root: &Path, home: &Path) -> String {
    std::fs::create_dir_all(root).expect("create fixture repository");
    git(root, home, &["init", "-q", "-b", "main"]);
    std::fs::write(root.join("README.md"), b"fixture\n").expect("write fixture file");
    git(root, home, &["add", "-A"]);
    git(root, home, &["commit", "-q", "-m", "first"]);
    git(root, home, &["rev-parse", "HEAD"])
}

/// Register -> scan -> open through the public core registry, then retain one
/// history query for real action execution. The test never guesses a `repo_id`.
fn open_repo(session: &CoreSession, root: &Path) -> (String, String) {
    let service = session.service();
    let project_id = match service
        .add_selected(&service.begin_picker().unwrap(), root)
        .unwrap()
    {
        AddProjectResult::Added { project_id, .. } => project_id,
        AddProjectResult::Cancelled {} => panic!("fixture picker cancelled"),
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
        .begin_tree_scan(&RefreshProjectTreeRequest {
            request_id: "repo-settings-scan".into(),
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
    let history = service
        .history(LoadHistoryRequest::Initial {
            request_id: "repo-settings-history".into(),
            repo_id: opened.repo.repo_id.clone(),
            filter_ref_id: None,
            show_remote_branches: true,
        })
        .unwrap();
    (opened.repo.repo_id, history.query_id)
}

fn add_remote(root: &Path, home: &Path, name: &str, url: &str, push_url: Option<&str>) {
    git(root, home, &["config", "--local", &format!("remote.{name}.url"), url]);
    if let Some(push_url) = push_url {
        git(
            root,
            home,
            &[
                "config",
                "--local",
                &format!("remote.{name}.pushurl"),
                push_url,
            ],
        );
    }
}

fn revision(session: &CoreSession, repo_id: &str, name: &str) -> Option<String> {
    read_remotes(session, repo_id)
        .expect("read remotes")
        .into_iter()
        .find(|remote| remote.name == name)
        .and_then(|remote| remote.revision)
}

fn run_action(
    session: &CoreSession,
    repo_id: &str,
    query_id: &str,
    action: Action,
) -> Result<treering_core::types::ActionResult, treering_core::types::AppError> {
    session.service().run_action(RunActionRequest {
        request_id: "repo-settings-action".into(),
        repo_id: repo_id.to_string(),
        query_id: query_id.to_string(),
        action,
    })
}

struct Fixture {
    _temp: TempDir,
    home: PathBuf,
    repo_root: PathBuf,
    session: std::sync::Arc<CoreSession>,
    repo_id: String,
    query_id: String,
}

impl Fixture {
    fn open(label: &str) -> Self {
        let temp = TempDir::new(label);
        let home = temp.0.join("home");
        std::fs::create_dir_all(&home).expect("create fixture home");
        let global = home.join("gitconfig");
        std::fs::write(&global, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n")
            .expect("write global config");
        let repo_root = temp.0.join("repo");
        init_repo(&repo_root, &home);
        let session = CoreSession::open_in(temp.0.join("data")).expect("fresh session");
        session
            .service()
            .set_user_env(UserEnv::for_test(&home, &global, &git_binary()));
        assert_eq!(
            session.service().bootstrap().expect("bootstrap").git,
            treering_core::types::GitState::Ready
        );
        let (repo_id, query_id) = open_repo(&session, &repo_root);
        Self {
            _temp: temp,
            home,
            repo_root,
            session,
            repo_id,
            query_id,
        }
    }

    fn add_remote(&self, name: &str, url: &str, push_url: Option<&str>) {
        add_remote(&self.repo_root, &self.home, name, url, push_url);
    }

    fn revision(&self, name: &str) -> Option<String> {
        revision(&self.session, &self.repo_id, name)
    }

    fn read(&self) -> Result<Vec<RemoteInfo>, String> {
        read_remotes(&self.session, &self.repo_id)
    }
}

#[test]
fn fresh_environment_reads_no_remotes() {
    let fixture = Fixture::open("no-remotes");
    let remotes = fixture.read().expect("empty remote list");
    assert!(remotes.is_empty(), "a fresh repository has no configured remotes");
    assert_eq!(
        PanelState::no_repository().phase,
        treering::repo_settings::PanelPhase::NoRepository
    );
}

#[test]
fn session_read_returns_names_and_writable_revisions_without_urls() {
    let fixture = Fixture::open("read");
    fixture.add_remote(
        "upstream",
        &format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/upstream.git"),
        None,
    );
    fixture.add_remote(
        "origin",
        "https://example.invalid/origin.git",
        Some("ssh://git@example.invalid/push.git"),
    );
    let remotes = fixture.read().expect("remote list");
    assert_eq!(
        remotes
            .iter()
            .map(|remote| remote.name.as_str())
            .collect::<Vec<_>>(),
        vec!["origin", "upstream"]
    );
    for remote in &remotes {
        assert!(remote.revision.as_deref().is_some_and(|token| token.starts_with("rr")));
        assert!(
            remote.url.is_none() && remote.push_url.is_none(),
            "core currently withholds credential-bearing URLs from the renderer; the row stays redacted"
        );
    }
    assert!(
        !format!("{:?}", remotes).contains(SYNTHETIC_CREDENTIAL),
        "row Debug must not leak credentials"
    );
    assert_eq!(
        fixture.revision("origin"),
        remotes[0].revision,
        "revisions are stable across reads"
    );
}

#[test]
fn interim_lossy_remote_labels_never_get_write_authority() {
    let fixture = Fixture::open("lossy-labels");
    fixture.add_remote("origin", "https://example.invalid/origin.git", None);
    fixture.add_remote("alias�", "https://example.invalid/valid-utf8.git", None);
    fixture.add_remote("single�", "https://example.invalid/single.git", None);
    std::fs::OpenOptions::new()
        .append(true)
        .open(fixture.repo_root.join(".git/config"))
        .unwrap()
        .write_all(b"[remote \"alias\xff\"]\n\turl = https://example.invalid/raw-a.git\n[remote \"alias\xfe\"]\n\turl = https://example.invalid/raw-b.git\n")
        .unwrap();

    let remotes = fixture.read().expect("read lossy-label fixture");
    assert_eq!(
        remotes
            .iter()
            .map(|row| row.name.as_str())
            .collect::<Vec<_>>(),
        ["alias�", "alias�", "alias�", "origin", "single�"]
    );
    for row in &remotes {
        if row.name == "origin" {
            assert!(row.expected_revision().is_ok());
        } else {
            assert!(row.revision.is_none(), "a lossy label must never carry a token");
            assert!(row.expected_revision().is_err());
        }
    }
    assert!(PanelState::ready(remotes).get_remote("alias�").is_none());
}

#[test]
fn interim_scp_user_is_masked_even_when_path_contains_scheme_separator() {
    assert_eq!(
        mask_url("synthetic-user@example.invalid:folder/https://repo.git"),
        "***@example.invalid:folder/https://repo.git"
    );
}

#[test]
fn interim_url_debug_is_opaque_even_for_incomplete_input() {
    let incomplete = format!("https://user:{SYNTHETIC_CREDENTIAL}");
    let plain = "https://example.invalid/opaque-path";
    let form = FormState::Add {
        name: "origin".into(),
        fetch_url: incomplete.clone(),
        push_url: plain.into(),
    };
    for debug in [
        format!("{form:#?}"),
        format!("{:?}", RedactedUrl::new(incomplete)),
    ] {
        assert!(!debug.contains(SYNTHETIC_CREDENTIAL));
        assert!(!debug.contains("opaque-path"));
    }
}

#[test]
fn interim_action_request_debug_redacts_urls_without_changing_payload() {
    let fetch = format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/fetch");
    let push = "https://example.invalid/opaque-push";
    let target = RowTarget::Commit { oid: "1".repeat(40) };
    let add = build_add_remote_intent(
        0,
        0,
        target.clone(),
        "origin".into(),
        fetch.clone(),
        Some(push.into()),
    );
    let edit = build_edit_remote_intent(
        0,
        0,
        target,
        "origin".into(),
        Some("rr_token".into()),
        UrlIntent::Replace(fetch.clone()),
        UrlIntent::Replace(push.into()),
    )
    .unwrap();
    let mut owner = RecordingOwner::default();
    for intent in [add, edit] {
        let event = AppEvent::ActionRequested(intent.clone());
        for debug in [format!("{intent:?}"), format!("{event:#?}")] {
            assert!(!debug.contains(SYNTHETIC_CREDENTIAL));
            assert!(!debug.contains("opaque-push"));
        }
        submit(&mut owner, intent).unwrap();
    }
    match (&owner.intents[0].action, &owner.intents[1].action) {
        (
            Action::AddRemote {
                url: add_fetch,
                push_url: Some(add_push),
                ..
            },
            Action::EditRemote {
                url: CoreUrlIntent::Replace { value: edit_fetch },
                push_url: CoreUrlIntent::Replace { value: edit_push },
                ..
            },
        ) => {
            assert_eq!((add_fetch.as_str(), add_push.as_str()), (fetch.as_str(), push));
            assert_eq!((edit_fetch.as_str(), edit_push.as_str()), (fetch.as_str(), push));
        }
        _ => panic!("owner did not receive the requested URL edits"),
    }
}

#[test]
fn interim_push_clear_requires_a_proven_fetch_fallback() {
    for fetch in [
        UrlIntent::Keep,
        UrlIntent::Replace("https://example.invalid/fetch".into()),
        UrlIntent::Clear,
    ] {
        let error = build_edit_remote_intent(
            0,
            0,
            RowTarget::Commit { oid: "1".repeat(40) },
            "origin".into(),
            Some("rr_token".into()),
            fetch,
            UrlIntent::Clear,
        )
        .expect_err("the current snapshot cannot guarantee an effective fallback");
        assert_eq!(error, IntentError::PushFallbackUnverified);
    }
}

#[gpui::test]
fn interim_panel_drops_old_rows_and_reloads_only_for_a_new_repo(cx: &mut TestAppContext) {
    let fixture = Fixture::open("panel-switch");
    fixture.add_remote("first", "https://example.invalid/first.git", None);
    let jobs = Jobs::new();
    let state = cx.new(|cx| {
        let mut state =
            AppState::new_launch_with_session(None, fixture.session.clone(), jobs.clone(), cx);
        state.open_session_repo(fixture.repo_root.clone(), fixture.repo_id.clone(), None, cx);
        state
    });
    let panel = cx.new(|cx| RepoSettingsPanel::new(state.clone(), cx));
    let wait_for_worker = || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !jobs.is_finished() {
            assert!(Instant::now() < deadline, "remote read did not settle");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let deliver = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
    };
    state.update(cx, |state, cx| state.refresh_graph(cx));
    wait_for_worker();
    deliver(cx);
    panel.read_with(cx, |panel, _| assert!(panel.panel_state().get_remote("first").is_some()));

    state.update(cx, |state, cx| state.refresh_graph(cx));
    panel.read_with(cx, |panel, _| assert!(panel.panel_state().get_remote("first").is_some()));

    let second = fixture._temp.0.join("second");
    init_repo(&second, &fixture.home);
    add_remote(
        &second,
        &fixture.home,
        "second",
        "https://example.invalid/second.git",
        None,
    );
    let (second_id, _) = open_repo(&fixture.session, &second);
    state.update(cx, |state, cx| {
        state.open_session_repo(second.clone(), second_id.clone(), None, cx)
    });
    panel.read_with(cx, |panel, _| {
        let snapshot = panel.panel_state();
        assert_eq!(snapshot.phase, PanelPhase::Loading);
        assert!(snapshot.remotes.is_empty() && snapshot.form.is_none() && snapshot.confirm.is_none());
    });
    wait_for_worker();
    deliver(cx);
    panel.read_with(cx, |panel, _| {
        let snapshot = panel.panel_state();
        assert!(snapshot.get_remote("second").is_some());
        assert!(snapshot.get_remote("first").is_none());
    });

    // Leave a completed read queued while dropping the binding. Even that
    // success must not overwrite the no-repository phase.
    state.update(cx, |state, cx| {
        state.open_session_repo(second.clone(), second_id, None, cx)
    });
    wait_for_worker();
    state.update(cx, |state, cx| state.open_repo(second.join("unbound"), cx));
    deliver(cx);
    panel.read_with(cx, |panel, _| {
        assert_eq!(panel.panel_state().phase, PanelPhase::NoRepository);
        assert!(panel.panel_state().remotes.is_empty());
    });
}

#[test]
fn presentation_and_form_debug_redact_credentials() {
    assert_eq!(
        mask_url(&format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/repo.git")),
        "https://***@example.invalid/repo.git"
    );
    assert_eq!(
        mask_url("ssh://git@example.invalid/repo.git"),
        "ssh://***@example.invalid/repo.git"
    );
    assert_eq!(
        mask_url("https://example.invalid/path@not-a-user"),
        "https://example.invalid/path@not-a-user",
        "an @ after the authority is path data, not credentials"
    );
    assert_eq!(
        mask_url("/local/path@host/repo"),
        "/local/path@host/repo",
        "a local path is not a remote URL"
    );
    assert_eq!(
        mask_url("git@example.invalid:org/repo.git"),
        "***@example.invalid:org/repo.git",
        "scp-like user info is masked"
    );

    let remote = RemoteInfo::from_config(RemoteConfig {
        name: "origin".into(),
        revision: Some("rr_token".into()),
        url: Some(format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/fetch.git").into()),
        push_url: Some("ssh://git@example.invalid/push.git".into()),
    });
    assert_eq!(
        remote.fetch_display().as_deref(),
        Some("https://***@example.invalid/fetch.git")
    );
    assert_eq!(
        remote.push_display().as_deref(),
        Some("ssh://***@example.invalid/push.git")
    );
    let debug = format!("{:?}", remote);
    assert!(!debug.contains(SYNTHETIC_CREDENTIAL));
    assert!(debug.contains("<redacted>"));

    let fetch = FormState::Add {
        name: "origin".into(),
        fetch_url: format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/fetch.git").into(),
        push_url: "ssh://git@example.invalid/push.git".into(),
    };
    assert!(!format!("{:?}", fetch).contains(SYNTHETIC_CREDENTIAL));
    assert!(format!("{:?}", fetch).contains("<redacted>"));

    let edit = FormState::Edit {
        name: "origin".into(),
        original_revision: Some("rr_token".into()),
        fetch_intent: UrlIntent::Replace(
            format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/new.git").into(),
        ),
        push_intent: UrlIntent::Keep,
    };
    assert!(!format!("{:?}", edit).contains(SYNTHETIC_CREDENTIAL));
    assert!(format!("{:?}", edit).contains("Replace(<redacted>)"));

    let redacted = RedactedUrl::new(format!("https://user:{SYNTHETIC_CREDENTIAL}@example.invalid/r.git"));
    assert_eq!(redacted.to_string(), "https://***@example.invalid/r.git");
    assert!(!format!("{:?}", redacted).contains(SYNTHETIC_CREDENTIAL));
}

#[test]
fn intent_builders_cover_add_and_three_edit_intents() {
    let target = treering::app_state::RowTarget::Commit {
        oid: "1111111111111111111111111111111111111111".into(),
    };
    let add = build_add_remote_intent(
        7,
        9,
        target.clone(),
        "mirror".into(),
        "https://example.invalid/mirror.git".into(),
        Some("https://example.invalid/mirror-push.git".into()),
    );
    assert_eq!(add.repo_epoch, 7);
    assert_eq!(add.graph_revision, 9);
    assert_eq!(add.target, target);
    assert!(!add.needs_dialog, "the add form already collected every field");
    match add.action {
        Action::AddRemote {
            name,
            url,
            push_url,
            fetch,
        } => {
            assert_eq!(name, "mirror");
            assert_eq!(url, "https://example.invalid/mirror.git");
            assert_eq!(push_url.as_deref(), Some("https://example.invalid/mirror-push.git"));
            assert!(!fetch, "adding a remote must not fetch");
            true
        }
        _ => false,
    };

    let keeping = build_edit_remote_intent(
        7,
        9,
        target.clone(),
        "origin".into(),
        Some("rr_token".into()),
        UrlIntent::Keep,
        UrlIntent::Keep,
    )
    .expect("keep intent");
    let replacing = build_edit_remote_intent(
        7,
        9,
        target.clone(),
        "origin".into(),
        Some("rr_token".into()),
        UrlIntent::Replace("https://example.invalid/fetch.git".into()),
        UrlIntent::Keep,
    )
    .expect("replace intent");
    let clearing = build_edit_remote_intent(
        7,
        9,
        target.clone(),
        "origin".into(),
        Some("rr_token".into()),
        UrlIntent::Clear,
        UrlIntent::Replace("ssh://example.invalid/push.git".into()),
    )
    .expect("clear intent");

    for (intent, fetch, push) in [
        (
            keeping,
            CoreUrlIntent::Unchanged {},
            CoreUrlIntent::Unchanged {},
        ),
        (
            replacing,
            CoreUrlIntent::Replace {
                value: "https://example.invalid/fetch.git".into(),
            },
            CoreUrlIntent::Unchanged {},
        ),
        (
            clearing,
            CoreUrlIntent::Clear {},
            CoreUrlIntent::Replace {
                value: "ssh://example.invalid/push.git".into(),
            },
        ),
    ] {
        match intent.action {
            Action::EditRemote {
                name,
                new_name,
                expected_revision,
                url,
                push_url,
            } => {
                assert_eq!(name, "origin");
                assert_eq!(new_name, "origin", "T15 never renames a remote");
                assert_eq!(expected_revision, "rr_token");
                assert_eq!(url, fetch);
                assert_eq!(push_url, push);
            }
            _ => panic!("not an edit intent"),
        }
    }

    let delete = build_delete_remote_intent(
        7,
        9,
        target.clone(),
        "origin".into(),
        Some("rr_token".into()),
    )
    .expect("delete intent");
    assert!(delete.needs_dialog, "delete must be confirmed");
    match delete.action {
        Action::DeleteRemote {
            name,
            expected_revision,
        } => {
            assert_eq!(name, "origin");
            assert_eq!(expected_revision, "rr_token");
        }
        _ => panic!("not a delete intent"),
    }

    let prune = build_prune_remote_intent(
        7,
        9,
        target,
        "origin".into(),
        Some("rr_token".into()),
    )
    .expect("prune intent");
    assert!(prune.needs_dialog, "prune must be confirmed");
    match prune.action {
        Action::PruneRemote {
            name,
            expected_revision,
        } => {
            assert_eq!(name, "origin");
            assert_eq!(expected_revision, "rr_token");
        }
        _ => panic!("not a prune intent"),
    }

    let missing = build_edit_remote_intent(
        7,
        9,
        treering::app_state::RowTarget::Commit { oid: "1".repeat(40) },
        "origin".into(),
        None,
        UrlIntent::Keep,
        UrlIntent::Keep,
    )
    .expect_err("a missing revision cannot authorize an edit");
    assert_eq!(missing, treering::repo_settings::IntentError::MissingRevision);
    assert_eq!(missing.message(), "Remote configuration changed; reload.");
}

#[derive(Default)]
struct RecordingOwner {
    intents: Vec<treering::session::ActionIntent>,
    reject: Option<SubmitError>,
}

impl ActionOwner for RecordingOwner {
    fn request(&mut self, intent: treering::session::ActionIntent) -> Result<(), SubmitError> {
        if let Some(error) = &self.reject {
            return Err(error.clone());
        }
        self.intents.push(intent);
        Ok(())
    }
}

#[test]
fn submission_is_exact_and_never_optimistically_edits_the_list() {
    let state = PanelState::ready(vec![
        RemoteInfo {
            name: "origin".into(),
            url: None,
            push_url: None,
            revision: Some("rr_origin".into()),
        },
        RemoteInfo {
            name: "mirror".into(),
            url: None,
            push_url: None,
            revision: Some("rr_mirror".into()),
        },
    ]);
    let intent = build_delete_remote_intent(
        3,
        4,
        treering::app_state::RowTarget::Commit { oid: "2".repeat(40) },
        "origin".into(),
        Some("rr_origin".into()),
    )
    .expect("delete intent");
    let mut owner = RecordingOwner::default();
    submit(&mut owner, intent.clone()).expect("accepted intent");
    assert_eq!(owner.intents, vec![intent]);
    assert_eq!(state.remotes.len(), 2, "the submitted intent must not remove the row");
    assert!(state.get_remote("origin").is_some());
    assert_eq!(
        state.remotes[0].revision.as_deref(),
        Some("rr_origin"),
        "the displayed revision is unchanged until a fresh core read"
    );

    let mut rejecting = RecordingOwner {
        reject: Some(SubmitError("The action owner is not available.".into())),
        ..Default::default()
    };
    let error = submit(&mut rejecting, state_intent()).expect_err("owner rejection");
    assert_eq!(error.0, "The action owner is not available.");
    assert_eq!(state.remotes.len(), 2);
}

fn state_intent() -> treering::session::ActionIntent {
    build_prune_remote_intent(
        3,
        4,
        treering::app_state::RowTarget::Commit { oid: "2".repeat(40) },
        "mirror".into(),
        Some("rr_mirror".into()),
    )
    .expect("prune intent")
}

#[test]
fn stale_revision_conflicts_then_a_fresh_read_allows_the_edit() {
    let fixture = Fixture::open("stale-conflict");
    fixture.add_remote("origin", "https://example.invalid/origin.git", None);
    let old = fixture.revision("origin").expect("writable revision");
    assert!(old.starts_with("rr"));

    // An external configuration change invalidates the revision captured for
    // the panel's displayed row.
    fixture.add_remote("origin", "https://example.invalid/external.git", None);
    let stale = run_action(
        &fixture.session,
        &fixture.repo_id,
        &fixture.query_id,
        Action::EditRemote {
            name: "origin".into(),
            new_name: "origin".into(),
            expected_revision: old.clone(),
            url: CoreUrlIntent::Replace {
                value: "https://example.invalid/panel.git".into(),
            },
            push_url: CoreUrlIntent::Unchanged {},
        },
    )
    .expect_err("stale revision must be refused");
    assert_eq!(stale.code, ErrorCode::StaleRequest);
    assert_eq!(
        action_failure_message(&stale),
        "Remote configuration changed; reload."
    );

    let fresh = fixture.revision("origin").expect("fresh revision after external change");
    assert_ne!(fresh, old, "a config change rotates the revision");
    let applied = run_action(
        &fixture.session,
        &fixture.repo_id,
        &fixture.query_id,
        Action::EditRemote {
            name: "origin".into(),
            new_name: "origin".into(),
            expected_revision: fresh,
            url: CoreUrlIntent::Replace {
                value: "https://example.invalid/panel.git".into(),
            },
            push_url: CoreUrlIntent::Unchanged {},
        },
    )
    .expect("fresh revision edit");
    assert_eq!(applied.status, treering_core::types::ActionStatus::Succeeded);
    assert_eq!(
        git(&fixture.repo_root, &fixture.home, &["config", "--local", "--get", "remote.origin.url"]),
        "https://example.invalid/panel.git"
    );
    let reread = fixture.read().expect("re-read after edit");
    assert_eq!(reread.len(), 1);
    assert_eq!(reread[0].name, "origin");
    assert!(reread[0].url.is_none(), "the refresh read stays URL-redacted");
    assert!(
        reread[0].revision.as_deref().is_some_and(|token| token.starts_with("rr")),
        "the refreshed row carries a new writable revision"
    );
}

#[test]
fn read_rejects_an_empty_repository_identifier_without_discovery() {
    let fixture = Fixture::open("empty-id");
    let error = read_remotes(&fixture.session, "").expect_err("no repository id");
    assert_eq!(error, "No repository is open.");
    let message = treering::repo_settings::read_error_message(
        &treering_core::types::AppError::new("", ErrorCode::RepoUnavailable, "internal", false),
    );
    assert_eq!(message, "The repository is unavailable; reopen it and try again.");
}
