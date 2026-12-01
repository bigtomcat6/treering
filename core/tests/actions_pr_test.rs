mod common;

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{git_binary, RemoteFixture, TestRepo};
use treering_core::actions::{self, ActionCtx, ActionExtras, PrContext, WriteSettings};
use treering_core::exec::{CancelToken, OpRunner, UserEnv};
use treering_core::git::{discover_git, Budget, DiscoveryEnv, GitExec, Runner};
use treering_core::opener::Opener;
use treering_core::session::{ResolvedAction, ResolvedRef};
use treering_core::types::*;

#[derive(Default)]
struct FakeOpener {
    urls: Arc<Mutex<Vec<String>>>,
    fail: bool,
}

impl FakeOpener {
    fn urls(&self) -> Vec<String> { self.urls.lock().unwrap().clone() }
}

impl Opener for FakeOpener {
    fn open_path(&self, _path: &Path, _app: Option<&str>) -> Result<(), AppError> { Ok(()) }
    fn open_url(&self, url: &str) -> Result<(), AppError> {
        if self.fail {
            return Err(AppError::new("", ErrorCode::GitFailed, "打开 URL 失败", false));
        }
        self.urls.lock().unwrap().push(url.to_owned());
        Ok(())
    }
}

struct PrFixture {
    t: TestRepo,
    f: RemoteFixture,
    _data: TestRepo,
    opener: Arc<FakeOpener>,
}

fn pr_fixture_without_opener() -> (TestRepo, RemoteFixture, TestRepo) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    let f = RemoteFixture::open(&t);
    let data = TestRepo::empty();
    f.actions.service.bind_data_dir(data.root.clone()).unwrap();
    (t, f, data)
}

impl PrFixture {
    fn open() -> Self {
        let (t, f, data) = pr_fixture_without_opener();
        let opener = Arc::new(FakeOpener::default());
        f.actions.service.set_opener(opener.clone());
        Self { t, f, _data: data, opener }
    }

    fn configure(&self, config: PullRequestConfig) {
        let mut state = RepoState::default();
        state.pull_request_config = Some(config);
        self.f.actions.service.update_repo_state(UpdateRepoStateRequest {
            request_id: "state".into(),
            repo_id: self.f.actions.repo.repo_id.clone(),
            state,
        }).unwrap();
    }

    fn feature(&mut self) -> String {
        self.t.git(&["branch", "feature"]);
        self.f.actions.refresh();
        self.f.actions.ref_id("feature", RefType::Head)
    }

    fn run(&self, ref_id: &str, push: bool) -> Result<ActionResult, AppError> {
        self.f.actions.run(Action::CreatePullRequest { ref_id: ref_id.into(), push })
    }
}

fn config(provider: PullRequestProvider) -> PullRequestConfig {
    PullRequestConfig {
        provider,
        custom: None,
        host_root_url: "https://github.example".into(),
        source_remote: "origin".into(),
        source_owner: "so".into(),
        source_repo: "sr".into(),
        dest_remote: None,
        dest_owner: "do".into(),
        dest_repo: "dr".into(),
        dest_project_id: String::new(),
        dest_branch: "main".into(),
    }
}

const FEATURE_URL: &str = "https://github.example/do/dr/compare/main...so:feature";

#[test]
fn local_branch_without_push_opens_url() {
    let mut fixture = PrFixture::open();
    let feature = fixture.feature();
    fixture.configure(config(PullRequestProvider::Github));

    let result = fixture.run(&feature, false).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::OpenUrl);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(result.steps[0].target.as_deref(), Some(FEATURE_URL));
    assert!(!result.refresh);
    assert_eq!(fixture.opener.urls(), vec![FEATURE_URL.to_owned()]);
}

#[test]
fn cancellation_during_verify_ref_never_opens() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "feature"]);
    let feature_oid = t.oid("refs/heads/feature");
    let marker = t.root.join("verify-ref-started");
    let release = t.root.join("verify-ref-release");
    let wrapper = t.executable(
        b"pausing-git",
        format!(
            "#!/bin/sh\nfor arg do\n  if [ \"$arg\" = \"for-each-ref\" ]; then\n    : > '{}'\n    while [ ! -e '{}' ]; do /bin/sleep 0.01; done\n  fi\ndone\nexec '{}' \"$@\"\n",
            marker.display(),
            release.display(),
            git_binary().display()
        ).as_bytes(),
    );
    let reads = Runner::new();
    let real = discover_git(&reads, &DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }, &Budget::rpc()).unwrap();
    let repo = t.repo(&reads, &real);
    let git = GitExec { path: wrapper, version: "fixture".into() };
    let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
    let ops = OpRunner::new();
    let cancel = CancelToken::new();
    let opener = Arc::new(FakeOpener::default());
    let extras = ActionExtras {
        opener: Some(opener.clone()),
        pull_request: Some(PrContext { config: config(PullRequestProvider::Github), custom: vec![] }),
    };
    let branch = ResolvedRef {
        raw: b"refs/heads/feature".to_vec(),
        short: OsString::from("feature"),
        kind: RefType::Head,
        oid: feature_oid.clone(),
        object_oid: feature_oid,
    };
    let action = ResolvedAction::CreatePullRequest { branch, push: false };
    let deadline = Instant::now() + Duration::from_secs(30);

    let result = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            let ctx = ActionCtx {
                reads: &reads, ops: &ops, git: &git, repo: &repo, env: &env, network_env: &env,
                cancel: &cancel, deadline, write: WriteSettings::default(), extras: &extras,
            };
            actions::execute(&ctx, &action)
        });
        let wait = Instant::now() + Duration::from_secs(10);
        while !marker.exists() && Instant::now() < wait {
            std::thread::sleep(Duration::from_millis(10));
        }
        let started = marker.exists();
        if !started {
            std::fs::write(&release, b"").unwrap();
        }
        assert!(started, "verify_ref did not start");
        cancel.cancel();
        std::fs::write(&release, b"").unwrap();
        worker.join().unwrap()
    }).unwrap();

    assert_eq!(result.status, ActionStatus::Cancelled);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::OpenUrl);
    assert_eq!(result.steps[0].status, StepStatus::Cancelled);
    assert_eq!(result.steps[0].message.as_deref(), Some("已取消"));
    assert_eq!(result.steps[0].target.as_deref(), Some(FEATURE_URL));
    assert!(!result.refresh);
    assert!(opener.urls().is_empty(), "a cancelled action must never open the PR URL");
}

#[test]
fn push_then_open() {
    let mut fixture = PrFixture::open();
    let feature = fixture.feature();
    fixture.configure(config(PullRequestProvider::Github));

    let result = fixture.run(&feature, true).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.iter().map(|step| step.step).collect::<Vec<_>>(), vec![
        StepKind::PushBranch, StepKind::OpenUrl,
    ]);
    assert!(result.steps.iter().all(|step| step.status == StepStatus::Succeeded));
    assert!(result.refresh);
    assert_eq!(fixture.t.oid("refs/heads/feature"), fixture.f.bare.oid("refs/heads/feature"));
    assert_eq!(fixture.t.git(&["config", "--get", "branch.feature.remote"]), "origin");
    assert_eq!(fixture.t.git(&["config", "--get", "branch.feature.merge"]), "refs/heads/feature");
    assert_eq!(fixture.opener.urls(), vec![FEATURE_URL.to_owned()]);
}

#[test]
fn push_failure_does_not_open() {
    let mut fixture = PrFixture::open();
    let clone = TestRepo::empty();
    clone.git(&["clone", "-q", fixture.f.bare.root.to_str().unwrap(), "."]);
    clone.git(&["checkout", "-q", "-b", "feature"]);
    clone.write(b"remote.txt", b"remote\n");
    clone.commit("remote feature");
    clone.git(&["push", "origin", "feature"]);

    let feature = fixture.feature();
    fixture.configure(config(PullRequestProvider::Github));
    let result = fixture.run(&feature, true).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::PushBranch);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert!(result.refresh, "a push step that ran is a refresh reason");
    assert!(fixture.opener.urls().is_empty(), "a failed push must never open the PR URL");
}

#[test]
fn remote_branch_rules() {
    let mut fixture = PrFixture::open();
    fixture.t.git(&["branch", "feature"]);
    fixture.t.git(&["push", "origin", "feature"]);
    fixture.t.git(&["fetch", "origin"]);
    fixture.t.git(&["remote", "add", "up", fixture.f.bare.root.to_str().unwrap()]);
    fixture.t.git(&["fetch", "up"]);
    fixture.f.actions.refresh();
    fixture.configure(config(PullRequestProvider::Github));

    let origin_feature = fixture.f.actions.ref_id("origin/feature", RefType::Remote);
    let result = fixture.run(&origin_feature, false).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::OpenUrl);
    assert_eq!(result.steps[0].target.as_deref(), Some(FEATURE_URL));
    assert!(!result.refresh);

    let up_feature = fixture.f.actions.ref_id("up/feature", RefType::Remote);
    let error = fixture.run(&up_feature, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);

    let error = fixture.run(&origin_feature, true).unwrap_err();
    assert_eq!(error.code, ErrorCode::InvalidRequest);
    assert_eq!(fixture.opener.urls(), vec![FEATURE_URL.to_owned()], "rejected remote branches must never be opened");
}

#[test]
fn no_config_is_not_configured() {
    let mut fixture = PrFixture::open();
    let feature = fixture.feature();

    let error = fixture.run(&feature, false).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);

    let after = fixture.f.actions.run(Action::SetUserDetails {
        location: ConfigLocation::Local,
        name: "After".into(),
        email: "after@example.invalid".into(),
        delete_local_override: false,
    }).unwrap();
    assert_eq!(after.status, ActionStatus::Succeeded, "a NotConfigured PR action must release the action slot");
    assert!(fixture.opener.urls().is_empty());
}

#[test]
fn opener_errors_are_failed_open_url_steps() {
    let (t, mut f, _data) = pr_fixture_without_opener();
    t.git(&["branch", "feature"]);
    f.actions.refresh();
    let feature = f.actions.ref_id("feature", RefType::Head);
    let mut state = RepoState::default();
    state.pull_request_config = Some(config(PullRequestProvider::Github));
    f.actions.service.update_repo_state(UpdateRepoStateRequest {
        request_id: "state".into(), repo_id: f.actions.repo.repo_id.clone(), state,
    }).unwrap();

    let result = f.actions.run(Action::CreatePullRequest { ref_id: feature.clone(), push: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::OpenUrl);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert_eq!(result.steps[0].target.as_deref(), Some(FEATURE_URL));
    assert!(result.steps[0].message.is_some());
    assert!(!result.refresh);

    let failing = Arc::new(FakeOpener { fail: true, ..Default::default() });
    f.actions.service.set_opener(failing.clone());
    let result = f.actions.run(Action::CreatePullRequest { ref_id: feature, push: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Failed);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::OpenUrl);
    assert_eq!(result.steps[0].status, StepStatus::Failed);
    assert_eq!(result.steps[0].message.as_deref(), Some("打开 URL 失败"));
    assert_eq!(result.steps[0].target.as_deref(), Some(FEATURE_URL));
    assert!(failing.urls().is_empty());
}

fn write_custom_config_file(t: &TestRepo, exported_at: u64, template_url: &str) {
    let value = serde_json::json!({
        "exportedAt": exported_at,
        "pullRequestConfig": {
            "provider": "custom",
            "custom": {"name": "Danger", "templateUrl": template_url},
            "hostRootUrl": "https://github.example",
            "sourceRemote": "origin",
            "sourceOwner": "so",
            "sourceRepo": "sr",
            "destRemote": null,
            "destOwner": "do",
            "destRepo": "dr",
            "destProjectId": "",
            "destBranch": "main"
        }
    });
    t.write(b".vscode/vscode-git-graph.json", &serde_json::to_vec(&value).unwrap());
}

#[test]
fn non_http_template_never_opened() {
    let mut fixture = PrFixture::open();
    let feature = fixture.feature();
    let repo_id = fixture.f.actions.repo.repo_id.clone();
    let mut exported_at = 1_700_000_000_000;

    for template in ["file:///etc/passwd?$4", "javascript:$4"] {
        write_custom_config_file(&fixture.t, exported_at, template);
        let state = fixture.f.actions.service.get_repo_state(GetRepoStateRequest {
            request_id: "get".into(), repo_id: repo_id.clone(),
        }).unwrap();
        let pending = state.pending_import.expect("a newer repository config must offer an import");
        assert_eq!(pending.exported_at, exported_at);
        assert_eq!(pending.invalid_field, None);
        let applied = fixture.f.actions.service.apply_repo_config_import(ApplyRepoConfigImportRequest {
            request_id: "apply".into(), repo_id: repo_id.clone(), exported_at, apply: true,
        }).unwrap();
        let saved = applied.state.pull_request_config.expect("imported PR config");
        assert_eq!(saved.provider, PullRequestProvider::Custom);
        assert_eq!(saved.custom.unwrap().template_url, template);

        let result = fixture.run(&feature, false).unwrap();
        assert_eq!(result.status, ActionStatus::Failed, "template {template:?}");
        assert_eq!(result.steps.len(), 1);
        assert_eq!(result.steps[0].step, StepKind::OpenUrl);
        assert_eq!(result.steps[0].status, StepStatus::Failed);
        assert_eq!(result.steps[0].message.as_deref(), Some("生成的 PR URL 无效"));
        assert_eq!(result.steps[0].target, None, "a URL generation failure has no target");
        assert!(!result.refresh);
        exported_at += 1;
    }
    assert!(fixture.opener.urls().is_empty(), "non-HTTP templates must never reach the opener");
}
