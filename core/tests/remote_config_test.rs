mod common;

use std::os::unix::fs::PermissionsExt;

use common::{ActionFixture, TestRepo};
use treering_core::types::*;
use treering_core::types::ErrorCode;

fn revision(f: &ActionFixture, name: &str) -> Option<String> {
    let config = f.service.get_repo_config(RepoConfigRequest {
        request_id: "cfg".into(), repo_id: f.repo.repo_id.clone(),
    }).unwrap();
    config.remotes.into_iter().find(|remote| remote.name == name).and_then(|remote| remote.revision)
}

fn fixture() -> (TestRepo, ActionFixture) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"root\n");
    t.commit("root");
    t.git(&["branch", "-M", "main"]);
    t.git(&["config", "remote.origin.url", "https://example.invalid/origin.git"]);
    t.git(&["config", "remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*"]);
    let f = ActionFixture::open(&t);
    (t, f)
}

fn config_url(t: &TestRepo, name: &str) -> Vec<String> {
    let (code, out) = t.try_git(&["config", "--local", "-z", "--get-all", &format!("remote.{name}.url")]);
    if code == 1 && out.is_empty() { return Vec::new(); }
    assert_eq!(code, 0);
    out.strip_suffix(b"\0").unwrap().split(|b| *b == 0).map(|v| String::from_utf8(v.to_vec()).unwrap()).collect()
}

#[test]
fn revision_tokens_are_opaque_stable_and_bound_to_name_and_snapshot() {
    let (t, f) = fixture();
    let first = revision(&f, "origin").expect("origin revision");
    let second = revision(&f, "origin").expect("stable revision");
    assert_eq!(first, second);
    assert!(first.starts_with("rr"));
    assert!(first.len() <= 128 && first.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'));
    assert!(!first.contains("example") && !first.contains("invalid") && !first.contains("origin"));

    // The token is bound to the remote name: the same repository's token
    // cannot authorize an edit of a different remote.
    t.git(&["config", "remote.mirror.url", "https://example.invalid/mirror.git"]);
    let error = f.run(Action::EditRemote {
        name: "mirror".into(), new_name: "mirror".into(),
        expected_revision: first.clone(),
        url: UrlIntent::Replace { value: "https://example.invalid/other.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleRequest);

    // A repository-snapshot change (even unrelated config) rotates the token.
    t.git(&["config", "--local", "user.name", "Other"]);
    let changed = revision(&f, "origin").expect("new revision");
    assert_ne!(changed, first);
    let stale = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: first,
        url: UrlIntent::Replace { value: "https://example.invalid/new.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRequest);
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/origin.git".to_owned()]);
}

#[test]
fn external_url_change_makes_the_old_revision_stale() {
    let (t, f) = fixture();
    let old = revision(&f, "origin").expect("revision");
    t.git(&["config", "--local", "remote.origin.url", "https://example.invalid/external.git"]);
    let stale = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: old,
        url: UrlIntent::Replace { value: "https://example.invalid/app.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(stale.code, ErrorCode::StaleRequest);
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/external.git".to_owned()]);
    let fresh = revision(&f, "origin").expect("fresh revision after external change");
    let edited = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: fresh,
        url: UrlIntent::Replace { value: "https://example.invalid/app.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/app.git".to_owned()]);
}

#[test]
fn edit_preserves_mode_and_unrelated_bytes() {
    let (t, f) = fixture();
    let path = t.root.join(".git/config");
    let mut body = std::fs::read(&path).unwrap();
    body.extend_from_slice(b"\n# unrelated comment\n[alias]\n\tco = checkout\n");
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    t.git(&["config", "--local", "remote.origin.pushurl", "https://example.invalid/push.git"]);
    let edited = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(),
        expected_revision: revision(&f, "origin").expect("revision"),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Clear {},
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    let text = String::from_utf8(std::fs::read(&path).unwrap()).unwrap();
    assert!(text.contains("# unrelated comment"));
    assert!(text.contains("[alias]"));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o640);
    assert!(!t.root.join(".git/config.lock").exists());
}

#[test]
fn add_and_edit_fail_busy_without_removing_a_foreign_lock() {
    let (t, f) = fixture();
    let token = revision(&f, "origin").expect("revision");
    t.write(b".git/config.lock", b"foreign\n");
    assert_eq!(revision(&f, "origin"), None, "a live lock withholds writable revisions");
    let busy = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: token,
        url: UrlIntent::Replace { value: "https://example.invalid/new.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    assert_eq!(std::fs::read(t.root.join(".git/config.lock")).unwrap(), b"foreign\n");
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/origin.git".to_owned()]);
    let add = f.run(Action::AddRemote {
        name: "mirror".into(), url: "https://example.invalid/mirror.git".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(add.code, ErrorCode::Busy);

    std::fs::remove_file(t.root.join(".git/config.lock")).unwrap();
    let fresh = revision(&f, "origin").expect("revision after lock removal");
    let edited = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(), expected_revision: fresh,
        url: UrlIntent::Replace { value: "https://example.invalid/new.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap();
    assert_eq!(edited.status, ActionStatus::Succeeded);
    assert!(!t.root.join(".git/config.lock").exists());
}

#[test]
fn inherited_or_mixed_config_is_refused_conservatively() {
    let (t, f) = fixture();
    let include = t.root.join("included-config");
    std::fs::write(&include, b"[remote \"origin\"]\n\tpushurl = https://example.invalid/include-push.git\n").unwrap();

    // A local include splits the remote table across files: the projection
    // publishes no writable revision, and adding a remote is refused. Any edit
    // token for this state is necessarily forged or rotated, so it is refused
    // as stale before the scope check (see actions_remote_test).
    t.git(&["config", "--local", "include.path", include.to_str().unwrap()]);
    assert_eq!(revision(&f, "origin"), None, "includes have no writable revision");
    let add = f.run(Action::AddRemote {
        name: "mirror".into(), url: "https://example.invalid/mirror.git".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(add.code, ErrorCode::NotConfigured);
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/origin.git".to_owned()]);

    // The same inherited pushurl now comes from the isolated global config
    // instead of the local file. Removing the local include makes the snapshot
    // writable again, so the revision issued below is genuinely current; adding
    // the global key does not rotate it. This edit must therefore be refused as
    // NotConfigured for the inherited source, not reported as stale.
    t.git(&["config", "--local", "--unset", "include.path"]);
    let fresh = revision(&f, "origin").expect("fresh revision for the writable local snapshot");
    let mut global = std::fs::read(&f.global_config).unwrap();
    global.extend_from_slice(format!("[include]\n\tpath = {}\n", include.display()).as_bytes());
    std::fs::write(&f.global_config, global).unwrap();
    let error = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(),
        expected_revision: fresh,
        url: UrlIntent::Replace { value: "https://example.invalid/app.git".into() },
        push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);
    assert_eq!(error.message, "该远程配置来自其他配置源，无法安全修改");
    assert_eq!(config_url(&t, "origin"), vec!["https://example.invalid/origin.git".to_owned()]);
    assert!(!t.root.join(".git/config.lock").exists(), "a refused edit must release the config lock");
}

#[test]
fn worktree_config_extension_is_refused_conservatively() {
    let (t, f) = fixture();
    t.git(&["config", "extensions.worktreeConfig", "true"]);
    t.git(&["config", "--worktree", "remote.origin.pushurl", "https://example.invalid/worktree-push.git"]);
    assert_eq!(revision(&f, "origin"), None);
    let add = f.run(Action::AddRemote {
        name: "mirror".into(), url: "https://example.invalid/mirror.git".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(add.code, ErrorCode::NotConfigured);
}

#[test]
fn revision_requires_a_regular_config_file() {
    let (t, f) = fixture();
    let path = t.root.join(".git/config");
    let real = t.root.join(".git/config-real");
    std::fs::rename(&path, &real).unwrap();
    std::os::unix::fs::symlink(&real, &path).unwrap();
    assert_eq!(revision(&f, "origin"), None);
    let error = f.run(Action::EditRemote {
        name: "origin".into(), new_name: "origin".into(),
        expected_revision: "rr_00000000000000000000000000000000".into(),
        url: UrlIntent::Unchanged {}, push_url: UrlIntent::Unchanged {},
    }).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepoUnavailable);
    let add = f.run(Action::AddRemote {
        name: "mirror".into(), url: "https://example.invalid/mirror.git".into(), push_url: None, fetch: false,
    }).unwrap_err();
    assert_eq!(add.code, ErrorCode::RepoUnavailable);
}
