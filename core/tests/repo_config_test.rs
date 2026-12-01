mod common;

use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
};

use common::{git_binary, TestRepo, TestService};
use treering_core::{
    exec::UserEnv,
    git::{config::read_repo_config, Budget, DiscoveryEnv, GitExec, Repo, Runner},
    types::*,
};

struct Fixture {
    service: TestService,
    repo: RepoInfo,
    _home: TestRepo,
}

impl Fixture {
    fn open(t: &TestRepo, global: Option<&[u8]>) -> Self {
        let home = TestRepo::empty();
        let global_config = home.root.join("gitconfig");
        if let Some(bytes) = global {
            home.write(b"gitconfig", bytes);
        }
        let service = TestService::new(
            Runner::new(),
            DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] },
        );
        service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
        assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
        let repo = service.add_and_open(&t.root).unwrap();
        Self { service, repo, _home: home }
    }

    fn config(&self) -> Result<RepoConfig, AppError> {
        self.service.get_repo_config(RepoConfigRequest {
            request_id: "config".into(),
            repo_id: self.repo.repo_id.clone(),
        })
    }
}

fn direct_context(t: &TestRepo) -> (Runner, GitExec, Repo) {
    let runner = Runner::new();
    let git = GitExec { path: git_binary(), version: "fixture >=2.47".into() };
    let repo = t.repo(&runner, &git);
    (runner, git, repo)
}

#[test]
fn local_and_global_merge() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "remote.origin.url", "git@github.com:o/r.git"]);
    t.git(&["config", "remote.origin.pushurl", "ssh://example.invalid/push.git"]);
    t.git(&["config", "branch.main.remote", "origin"]);
    t.git(&["config", "user.name", "Local"]);
    let fixture = Fixture::open(&t, Some(
        b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n[diff]\n\ttool = vimdiff\n[remote]\n\tpushDefault = upstream\n",
    ));
    let config = fixture.config().unwrap();
    // Remote URLs stay inside the backend; the renderer sees names plus the
    // opaque writable revision only.
    assert_eq!(config.remotes.len(), 1);
    assert_eq!(config.remotes[0].name, "origin");
    assert!(config.remotes[0].revision.as_deref().is_some_and(|token| token.starts_with("rr")));
    assert_eq!(config.remotes[0].url, None);
    assert_eq!(config.remotes[0].push_url, None);
    assert_eq!(config.branches, vec![BranchConfig {
        name: "main".into(), remote: Some("origin".into()), push_remote: None,
    }]);
    assert_eq!(config.push_default, Some("upstream".into()));
    assert_eq!(config.user, UserConfig {
        name: ScopedValue { local: Some("Local".into()), global: Some("Fixture".into()) },
        email: ScopedValue { local: None, global: Some("fixture@example.invalid".into()) },
    });
    assert_eq!(config.diff_tool, Some("vimdiff".into()));
    assert_eq!(config.gui_diff_tool, None);
    assert!(config.warnings.is_empty());
}

#[test]
fn first_url_and_last_branch_value() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    for value in ["first", "second"] {
        t.git(&["config", "--add", "remote.origin.url", value]);
    }
    for value in ["push-one", "push-two"] {
        t.git(&["config", "--add", "remote.origin.pushurl", value]);
    }
    for value in ["origin", "upstream"] {
        t.git(&["config", "--add", "branch.main.remote", value]);
    }
    // This internal read deliberately keeps first-URL/last-branch semantics.
    let (runner, git, repo) = direct_context(&t);
    let config = read_repo_config(&runner, &git, &repo, &[], &Budget::rpc()).unwrap();
    assert_eq!(config.remotes[0].url.as_deref(), Some("first"));
    assert_eq!(config.remotes[0].push_url.as_deref(), Some("push-one"));
    assert_eq!(config.branches[0].remote.as_deref(), Some("upstream"));
}

#[test]
fn service_read_never_projects_remote_credentials() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    // Fake fixture values only; the projection checks never print them.
    t.git(&["config", "remote.origin.url", "https://fixture-user:fixture-password@example.invalid/o/r.git"]);
    t.git(&["config", "remote.origin.pushurl", "ssh://fixture-user:fixture-password@example.invalid/p.git"]);
    let fixture = Fixture::open(&t, None);
    let projected = fixture.config().unwrap();
    assert_eq!(projected.remotes.len(), 1);
    assert_eq!(projected.remotes[0].name, "origin");
    assert!(projected.remotes[0].url.is_none());
    assert!(projected.remotes[0].push_url.is_none());

    // The internal read still carries the configured values for backend-only use.
    let (runner, git, repo) = direct_context(&t);
    let internal = read_repo_config(&runner, &git, &repo, &[], &Budget::rpc()).unwrap();
    assert!(internal.remotes[0].url.is_some());
    assert!(internal.remotes[0].push_url.is_some());
}

#[test]
fn fetch_only_remote_listed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "remote.mirror.fetch", "+refs/heads/*:refs/remotes/mirror/*"]);
    let fixture = Fixture::open(&t, None);
    let config = fixture.config().unwrap();
    assert_eq!(config.remotes.len(), 1);
    assert_eq!(config.remotes[0].name, "mirror");
    assert!(config.remotes[0].revision.as_deref().is_some_and(|token| token.starts_with("rr")),
            "a fetch-only remote still has a writable URL revision");
    assert_eq!(config.remotes[0].url, None);
    assert_eq!(config.remotes[0].push_url, None);
}

#[test]
fn dotted_branch_name() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "branch.release.1.0.remote", "origin"]);
    t.git(&["config", "branch.release.1.0.pushremote", "upstream"]);
    let fixture = Fixture::open(&t, None);
    let config = fixture.config().unwrap();
    assert_eq!(config.branches, vec![BranchConfig {
        name: "release.1.0".into(), remote: Some("origin".into()), push_remote: Some("upstream".into()),
    }]);
}

#[test]
fn global_include_followed_and_missing_skipped() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    let (runner, git, repo) = direct_context(&t);
    let home = TestRepo::empty();
    let include = home.root.join("included");
    home.write(b"included", b"[diff]\n\tguiTool = meld\n[user]\n\temail = included@example.invalid\n");
    let main = home.root.join("gitconfig");
    home.write(b"gitconfig", format!("[include]\n\tpath = {}\n", include.display()).as_bytes());
    let missing = home.root.join("missing");
    let config = read_repo_config(
        &runner, &git, &repo, &[missing, main], &Budget::rpc(),
    ).unwrap();
    assert_eq!(config.gui_diff_tool, Some("meld".into()));
    assert_eq!(config.user.email.global, Some("included@example.invalid".into()));
}

#[test]
fn non_utf8_value_warns() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git_bytes(&[
        OsString::from("config"),
        OsString::from("user.name"),
        OsString::from_vec(b"bad-\xff".to_vec()),
    ]);
    let fixture = Fixture::open(&t, Some(b"[user]\n\temail = fixture@example.invalid\n"));
    let config = fixture.config().unwrap();
    assert_eq!(config.user.name.local.as_deref(), Some("bad-\u{FFFD}"));
    assert!(config.warnings.iter().any(|warning| warning.code == "configEncoding"));
}

#[test]
fn last_global_file_and_local_override() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "user.name", "Local"]);
    t.git(&["config", "diff.tool", "localdiff"]);
    t.git(&["config", "remote.pushDefault", "localpush"]);
    let (runner, git, repo) = direct_context(&t);
    let home = TestRepo::empty();
    let first = home.root.join("first");
    home.write(b"first", b"[user]\n\tname = GlobalOne\n[diff]\n\ttool = globalone\n");
    let second = home.root.join("second");
    home.write(b"second", b"[user]\n\temail = global@example.invalid\n[diff]\n\tguiTool = meld\n");
    let config = read_repo_config(
        &runner, &git, &repo, &[first, second], &Budget::rpc(),
    ).unwrap();
    assert_eq!(config.diff_tool.as_deref(), Some("localdiff"));
    assert_eq!(config.gui_diff_tool.as_deref(), Some("meld"));
    assert_eq!(config.push_default.as_deref(), Some("localpush"));
    assert_eq!(config.user.name, ScopedValue { local: Some("Local".into()), global: Some("GlobalOne".into()) });
    assert_eq!(config.user.email, ScopedValue { local: None, global: Some("global@example.invalid".into()) });
}

#[test]
fn missing_user_env_has_no_global_scope() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "user.name", "Local"]);
    let service = TestService::new(
        Runner::new(),
        DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] },
    );
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    let config = service.get_repo_config(RepoConfigRequest {
        request_id: "config".into(), repo_id: repo.repo_id,
    }).unwrap();
    assert_eq!(config.user.name, ScopedValue { local: Some("Local".into()), global: None });
    assert_eq!(config.user.email, ScopedValue { local: None, global: None });
}

#[test]
fn config_read_does_not_execute_helpers() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    let sentinel = t.root.join("CONFIG_HELPER_RAN");
    let script = t.executable(b"config-helper.sh", format!(
        "#!/bin/sh\ntouch \"{}\"\nexit 0\n", sentinel.display(),
    ).as_bytes());
    for key in ["credential.helper", "core.fsmonitor", "diff.external", "gpg.program", "core.pager"] {
        t.git(&["config", key, script.to_str().unwrap()]);
    }
    let before = std::fs::read(t.root.join(".git/config")).unwrap();
    let fixture = Fixture::open(&t, None);
    assert!(!sentinel.exists(), "fixture setup executed a hostile helper");
    let _ = fixture.config().unwrap();
    assert!(!sentinel.exists(), "config read executed a helper");
    assert_eq!(std::fs::read(t.root.join(".git/config")).unwrap(), before);
}

#[test]
fn stale_repo_binding_does_not_read_another_repository() {
    let first = TestRepo::new(ObjectFormat::Sha1);
    first.git(&["config", "user.name", "First"]);
    let second = TestRepo::new(ObjectFormat::Sha1);
    second.git(&["config", "user.name", "Second"]);
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    home.write(b"gitconfig", b"");
    let service = TestService::new(
        Runner::new(),
        DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] },
    );
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let first_repo = service.add_and_open(&first.root).unwrap();
    let second_repo = service.add_and_open(&second.root).unwrap();
    let error = service.get_repo_config(RepoConfigRequest {
        request_id: "stale".into(), repo_id: first_repo.repo_id,
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleSession);
    let config = service.get_repo_config(RepoConfigRequest {
        request_id: "current".into(), repo_id: second_repo.repo_id,
    }).unwrap();
    assert_eq!(config.user.name.local.as_deref(), Some("Second"));
}

#[test]
fn metadata_rebinding_is_rejected_before_reading_another_repository_config() {
    let first = TestRepo::new(ObjectFormat::Sha1);
    first.git(&["config", "remote.origin.url", "REPO_A"]);
    let second = TestRepo::new(ObjectFormat::Sha1);
    second.git(&["config", "remote.origin.url", "REPO_B"]);
    let fixture = Fixture::open(&first, None);
    let initial = fixture.config().unwrap();
    assert_eq!(initial.remotes[0].name, "origin");
    assert!(initial.remotes[0].url.is_none());
    assert!(initial.remotes[0].push_url.is_none());

    std::fs::rename(first.root.join(".git"), first.root.join("retired-git")).unwrap();
    first.write(b".git", format!("gitdir: {}\n", second.root.join(".git").display()).as_bytes());

    let error = fixture.service.get_repo_config(RepoConfigRequest {
        request_id: "rebound".into(), repo_id: fixture.repo.repo_id.clone(),
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepoUnavailable);
    assert_eq!(error.request_id, "rebound");
    assert!(!error.message.contains("REPO_B"), "{}", error.message);

    let stale = fixture.service.get_repo_config(RepoConfigRequest {
        request_id: "after-revoke".into(), repo_id: fixture.repo.repo_id.clone(),
    }).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleSession);
}

#[test]
fn output_limit_is_per_file() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    let mut body = Vec::from(b"[core]\n\trepositoryformatversion = 0\n[user]\n\tname = ".as_slice());
    body.extend(std::iter::repeat(b'x').take(1024 * 1024));
    body.push(b'\n');
    t.write(b".git/config", &body);
    let fixture = Fixture::open(&t, None);
    assert_eq!(fixture.config().unwrap_err().code, ErrorCode::OutputLimit);
}

#[test]
fn remote_and_branch_item_limits() {
    let remotes = TestRepo::new(ObjectFormat::Sha1);
    let mut remote_body = String::from("[core]\n\trepositoryformatversion = 0\n");
    for index in 0..=1000 {
        remote_body.push_str(&format!("[remote \"r{index}\"]\n\turl = https://example.invalid/{index}\n"));
    }
    remotes.write(b".git/config", remote_body.as_bytes());
    let fixture = Fixture::open(&remotes, None);
    assert_eq!(fixture.config().unwrap_err().code, ErrorCode::OutputLimit);

    let branches = TestRepo::new(ObjectFormat::Sha1);
    let mut branch_body = String::from("[core]\n\trepositoryformatversion = 0\n");
    for index in 0..=5000 {
        branch_body.push_str(&format!("[branch \"b{index}\"]\n\tremote = origin\n"));
    }
    branches.write(b".git/config", branch_body.as_bytes());
    let fixture = Fixture::open(&branches, None);
    assert_eq!(fixture.config().unwrap_err().code, ErrorCode::OutputLimit);
}
