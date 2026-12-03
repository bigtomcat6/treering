mod common;
use common::{git_binary, ActionFixture, TestRepo, TestService};
use treering_core::{
    exec::UserEnv,
    git::{DiscoveryEnv, Runner},
    types::*,
};
use std::{
    ffi::OsString,
    os::unix::ffi::OsStringExt,
    path::Path,
    time::{Duration, Instant},
};

fn raw_tag(t: &TestRepo, name: &str, target: &str, tagger_name: &str, tagger_email: &str, message: &[u8]) -> String {
    let mut bytes = format!("object {target}\ntype commit\ntag {name}\ntagger {tagger_name} <{tagger_email}> 1700000000 +0000\n\n").into_bytes();
    bytes.extend_from_slice(message);
    let oid = t.plumbing(&["hash-object", "-w", "-t", "tag", "--stdin"], &bytes);
    t.git(&["update-ref", &format!("refs/tags/{name}"), &oid]);
    oid
}

fn details(f: &ActionFixture, ref_id: &str) -> Result<TagDetails, AppError> {
    f.service.get_tag_details(TagDetailsRequest {
        request_id: "tag-details".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: f.history.query_id.clone(),
        ref_id: ref_id.into(),
    })
}

/// A Git wrapper that blocks one query class until its hold file disappears,
/// after creating a start marker. Everything else delegates unchanged.
fn delaying_git(kind: &str, hold: &str, started: &str, control: &Path) -> String {
    format!(
        "#!/bin/sh\nkind=other\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    *symref*) kind=history ;;\n    *taggername*) kind=tag ;;\n  esac\ndone\nif [ \"$kind\" = {kind} ] && [ -e '{control}/{hold}' ]; then\n  : > '{control}/{started}'\n  while [ -e '{control}/{hold}' ]; do /bin/sleep 0.02; done\nfi\nexec '{}' \"$@\"\n",
        git_binary().display(),
        control = control.display(),
    )
}

fn fixture_with_git(t: &TestRepo, control: &TestRepo, script: &str) -> ActionFixture {
    let wrapper = control.executable(b"bin/git", script.as_bytes());
    let bin = wrapper.parent().unwrap().to_owned();
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(
        Runner::new(),
        DiscoveryEnv {
            path: Some(bin.into_os_string()),
            excluded: vec!["/opt/homebrew/bin".into(), "/usr/local/bin".into(), "/usr/bin".into()],
        },
    );
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &git_binary()));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    let history = service.history(LoadHistoryRequest::Initial {
        request_id: "history".into(),
        repo_id: repo.repo_id.clone(),
        filter_ref_id: None,
        show_remote_branches: true,
    }).unwrap();
    ActionFixture { service, repo, history, home, global_config, graph: None }
}

fn wait_exists(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {path:?}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

struct Release(std::path::PathBuf);
impl Drop for Release {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.0); }
}

#[test]
fn add_lightweight_and_annotated_tags() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let f = ActionFixture::open(&t);
    let add = |name: &str, tag_type: TagType, message: &str, force: bool| {
        f.run(Action::AddTag {
            name: name.into(), target_oid: root.clone(), tag_type, message: message.into(),
            force, push_to_remote: None, skip_remote_check: false,
        })
    };

    let light = add("light", TagType::Lightweight, "", false).unwrap();
    assert_eq!(light.status, ActionStatus::Succeeded);
    assert!(light.refresh);
    assert_eq!(light.steps[0].step, StepKind::AddTag);
    assert_eq!(light.steps[0].status, StepStatus::Succeeded);
    assert_eq!(t.oid("refs/tags/light"), root);
    assert_eq!(t.git(&["cat-file", "-t", "refs/tags/light"]), "commit");

    let message = "subject\n\nbody with spaces  \n\n\n";
    let too_long = "a".repeat(65_537);
    let annotated = add("annotated", TagType::Annotated, message, false).unwrap();
    assert_eq!(annotated.status, ActionStatus::Succeeded);
    assert!(annotated.refresh);
    assert_eq!(annotated.steps[0].step, StepKind::AddTag);
    assert_eq!(annotated.steps[0].status, StepStatus::Succeeded);
    let raw = t.git_bytes(&[OsString::from("cat-file"), OsString::from("tag"), OsString::from("refs/tags/annotated")]);
    let body = raw.windows(2).position(|w| w == b"\n\n").map(|i| &raw[i + 2..]).expect("tag header boundary");
    assert_eq!(body, message.as_bytes(), "annotated message must be stored byte-for-byte");

    for (name, tag_type, message) in [
        ("empty", TagType::Annotated, ""),
        ("light-with-message", TagType::Lightweight, "not allowed"),
        ("nul", TagType::Annotated, "bad\0message"),
        ("too-long", TagType::Annotated, too_long.as_str()),
    ] {
        let err = add(name, tag_type, message, false).unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidRequest, "{name}");
        assert!(t.try_git(&["show-ref", "--verify", "--quiet", &format!("refs/tags/{name}")]).0 != 0, "{name}");
    }
}

#[test]
fn add_tag_force_and_invalid_name() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    let second = t.commit("second");
    let mut f = ActionFixture::open(&t);
    let add = |f: &ActionFixture, target: &str, force: bool| {
        f.run(Action::AddTag {
            name: "v1".into(), target_oid: target.into(), tag_type: TagType::Lightweight,
            message: "".into(), force, push_to_remote: None, skip_remote_check: false,
        })
    };
    assert_eq!(add(&f, &root, false).unwrap().status, ActionStatus::Succeeded);
    let failed = add(&f, &second, false).unwrap();
    assert_eq!(failed.status, ActionStatus::Failed);
    assert_eq!(failed.steps[0].status, StepStatus::Failed);
    assert_eq!(failed.steps[0].step, StepKind::AddTag);
    assert_eq!(t.oid("refs/tags/v1"), root);
    // A force add binds the destination against the snapshot; refresh so the
    // tag created above is part of the snapshot before replacing it.
    f.refresh();
    assert_eq!(add(&f, &second, true).unwrap().status, ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/tags/v1"), second);

    let invalid = f.run(Action::AddTag {
        name: "a..b".into(), target_oid: second, tag_type: TagType::Lightweight,
        message: "".into(), force: false, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(invalid.code, ErrorCode::InvalidName);
}

#[test]
fn add_tag_force_rejects_destination_changed_since_snapshot() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    let second = t.commit("second");
    t.git(&["tag", "v1", &root]);
    let f = ActionFixture::open(&t);
    t.git(&["tag", "--force", "v1", &second]);
    let moved = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(moved.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/tags/v1"), second, "a moved destination must not be overwritten");

    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.git(&["tag", "v1", &root]);
    let f = ActionFixture::open(&t);
    t.git(&["tag", "--delete", "v1"]);
    let deleted = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(deleted.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.try_git(&["show-ref", "--verify", "--quiet", "refs/tags/v1"]).0, 1);

    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let f = ActionFixture::open(&t);
    t.write(b"b", b"b\n");
    let second = t.commit("second");
    t.git(&["tag", "appeared", &second]);
    let appeared = f.run(Action::AddTag {
        name: "appeared".into(), target_oid: root, tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(appeared.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/tags/appeared"), second, "a destination that appeared after the snapshot must not be overwritten");
}

#[test]
fn add_tag_force_rejects_reannotation_at_same_commit() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let before = raw_tag(&t, "v1", &root, "Fixture", "fixture@example.invalid", b"before\n");
    let f = ActionFixture::open_graph(&t);
    let after = raw_tag(&t, "v1", &root, "Fixture", "fixture@example.invalid", b"after\n");
    assert_ne!(before, after);
    let err = f.run_on_graph(Action::AddTag {
        name: "v1".into(), target_oid: root, tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/tags/v1"), after);
}

#[test]
fn add_tag_force_allows_unchanged_non_commit_tag() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.git(&["tag", "-a", "-m", "tree release", "v1", "HEAD^{tree}"]);
    let f = ActionFixture::open(&t);
    let result = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root.clone(), tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/tags/v1"), root);
}

#[test]
fn add_tag_force_rejects_symbolic_retarget_at_same_oid() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    let head = t.commit("head");
    t.git(&["tag", "a"]);
    t.git(&["tag", "b"]);
    t.git(&["symbolic-ref", "refs/tags/v1", "refs/tags/a"]);
    let f = ActionFixture::open(&t);
    t.git(&["symbolic-ref", "refs/tags/v1", "refs/tags/b"]);
    let err = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root, tag_type: TagType::Lightweight,
        message: "".into(), force: true, push_to_remote: None, skip_remote_check: false,
    }).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged);
    assert_eq!(t.oid("refs/tags/b"), head);
}

#[test]
fn delete_tag() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let mut f = ActionFixture::open(&t);
    let added = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root, tag_type: TagType::Annotated,
        message: "release\n".into(), force: false, push_to_remote: None, skip_remote_check: false,
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    f.refresh();
    let ref_id = f.ref_id("v1", RefType::Tag);
    let deleted = f.run(Action::DeleteTag { ref_id, delete_on_remote: None }).unwrap();
    assert_eq!(deleted.status, ActionStatus::Succeeded);
    assert!(deleted.refresh);
    assert_eq!(deleted.steps[0].step, StepKind::DeleteTag);
    assert_eq!(deleted.steps[0].status, StepStatus::Succeeded);
    assert!(!t.git(&["tag", "--list"]).lines().any(|line| line == "v1"));
    assert!(t.try_git(&["show-ref", "--verify", "--quiet", "refs/tags/v1"]).0 != 0);
}

#[test]
fn tag_details_annotated() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    t.commit("second");
    let mut f = ActionFixture::open(&t);
    let message = "subject\n\nbody with spaces  \n\n\n";
    let added = f.run(Action::AddTag {
        name: "v1".into(), target_oid: root.clone(), tag_type: TagType::Annotated,
        message: message.into(), force: false, push_to_remote: None, skip_remote_check: false,
    }).unwrap();
    assert_eq!(added.status, ActionStatus::Succeeded);
    f.refresh();
    let ref_id = f.ref_id("v1", RefType::Tag);
    let tag_oid = t.oid("refs/tags/v1");
    let tagger_date: i64 = t.git(&["for-each-ref", "--format=%(taggerdate:unix)", "refs/tags/v1"]).parse().unwrap();
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.name, "v1");
    assert_eq!(d.tag_oid, tag_oid);
    assert_eq!(d.commit_oid, root);
    assert_eq!(d.tagger, "Fixture");
    assert_eq!(d.tagger_email, "fixture@example.invalid");
    assert_eq!(d.tagger_date, tagger_date);
    assert_eq!(d.message, "subject\n\nbody with spaces  ");
    assert!(!d.signed);
    assert!(d.signature.is_none());
    assert!(d.warnings.is_empty());
}

#[test]
fn tag_details_strips_signature_block_and_trailing_blank_lines() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let message = b"subject\n\nbody\n\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n";
    let tag_oid = raw_tag(&t, "signed", &root, "Tag Author", "author@example.invalid", message);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("signed", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.tag_oid, tag_oid);
    assert_eq!(d.commit_oid, root);
    assert_eq!(d.tagger, "Tag Author");
    assert_eq!(d.tagger_email, "author@example.invalid");
    assert_eq!(d.tagger_date, 1_700_000_000);
    assert_eq!(d.message, "subject\n\nbody");
    assert!(d.signed);
    let signature = d.signature.expect("Task 6 validates every signed tag");
    assert_eq!(signature.status, SignatureStatus::E);
    assert_eq!(signature.signer, "");
    assert_eq!(signature.key, "");
}

#[test]
fn tag_details_lightweight_has_target_and_no_message() {    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.git(&["tag", "light", &root]);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("light", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.name, "light");
    assert_eq!(d.commit_oid, root);
    assert_eq!(d.tag_oid, root, "a lightweight tag stores the commit object itself");
    assert!(!d.signed);
    assert!(d.signature.is_none());
    assert!(d.message.is_empty());
    assert_eq!(d.tagger, "");
}

#[test]
fn tag_details_truncated() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let mut message = vec![b'x'; 70 * 1024];
    message.push(b'\n');
    raw_tag(&t, "long", &root, "Tag Author", "author@example.invalid", &message);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("long", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.message.len(), 64 * 1024);
    assert!(d.message.bytes().all(|b| b == b'x'));
    assert_eq!(d.warnings.len(), 1);
    assert_eq!(d.warnings[0].code, "messageTruncated");
}

#[test]
fn tag_details_ref_moved_or_deleted_after_snapshot() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    t.write(b"b", b"b\n");
    let second = t.commit("second");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"one\n");
    raw_tag(&t, "v2", &root, "Tag Author", "author@example.invalid", b"two\n");
    let f = ActionFixture::open(&t);
    let v1 = f.ref_id("v1", RefType::Tag);
    let v2 = f.ref_id("v2", RefType::Tag);
    t.git(&["tag", "--force", "--annotate", "-m", "moved", "v1", &second]);
    let moved = details(&f, &v1).unwrap_err();
    assert_eq!(moved.code, ErrorCode::RepositoryChanged, "{}", moved.message);
    assert!(!moved.message.is_empty());
    t.git(&["tag", "--delete", "v2"]);
    let deleted = details(&f, &v2).unwrap_err();
    assert_eq!(deleted.code, ErrorCode::RepositoryChanged, "{}", deleted.message);
}

#[test]
fn tag_details_uses_raw_non_utf8_tag_ref() {
    // Loose files cannot store a non-UTF-8 ref name on macOS; reftable can.
    let t = TestRepo::empty();
    t.git(&["init", "--object-format=sha1", "--ref-format=reftable"]);
    t.write(b"a", b"one\n");
    let root = t.commit("one");
    let raw = b"caf\xe9";
    t.git_bytes(&[
        OsString::from("tag"), OsString::from("--annotate"), OsString::from("-m"),
        OsString::from("tag message"), OsString::from_vec(raw.to_vec()), OsString::from(&root),
    ]);
    let f = ActionFixture::open(&t);
    let tag = f.history.refs.iter().find(|r| r.r#type == RefType::Tag && r.name == r"caf\xE9")
        .expect("history must render the raw tag name");
    let d = details(&f, &tag.ref_id).unwrap();
    assert_eq!(d.name, r"caf\xE9");
    assert_eq!(d.commit_oid, root);
    assert_eq!(d.message, "tag message");
}

#[test]
fn tag_details_over_output_cap_is_output_limit() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let message = vec![b'x'; 1024 * 1024 + 1];
    raw_tag(&t, "huge", &root, "Tag Author", "author@example.invalid", &message);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("huge", RefType::Tag);
    let err = details(&f, &ref_id).unwrap_err();
    assert_eq!(err.code, ErrorCode::OutputLimit);
}

#[test]
fn tag_details_does_not_run_repository_helpers() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"message\n");
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("v1", RefType::Tag);
    let sentinel = t.configure_hostile_helpers();
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.message, "message");
    assert!(!sentinel.exists(), "tag details ran a repository helper");
}

#[test]
fn tag_details_preserves_nul_from_raw_tag_object() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "nul", &root, "Tag Author", "author@example.invalid", b"before\0after\n");
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("nul", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.message, "before\0after", "the raw tag object message must not stop at NUL");
    assert!(!d.signed);
}

#[test]
fn tag_details_strips_only_the_trailing_signature_block() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let message = b"Keep literal -----BEGIN PGP SIGNATURE----- in prose\n\nBody\n\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n";
    raw_tag(&t, "signed", &root, "Tag Author", "author@example.invalid", message);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("signed", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.message, "Keep literal -----BEGIN PGP SIGNATURE----- in prose\n\nBody");
    assert!(d.signed);
    let signature = d.signature.expect("Task 6 validates every signed tag");
    assert_eq!(signature.status, SignatureStatus::E);
    assert_eq!(signature.signer, "");
    assert_eq!(signature.key, "");
}

#[test]
fn tag_details_literal_signature_marker_without_block_is_message_text() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    let message = b"Keep literal -----BEGIN PGP SIGNATURE----- in prose\n";
    raw_tag(&t, "literal", &root, "Tag Author", "author@example.invalid", message);
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("literal", RefType::Tag);
    let d = details(&f, &ref_id).unwrap();
    assert_eq!(d.message, "Keep literal -----BEGIN PGP SIGNATURE----- in prose");
    assert!(!d.signed);
}

#[test]
fn tag_details_prefix_child_after_exact_delete_is_repository_changed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"PARENT\n");
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("v1", RefType::Tag);
    t.git(&["tag", "--delete", "v1"]);
    raw_tag(&t, "v1/child", &root, "Tag Author", "author@example.invalid", b"CHILD\n");
    let err = details(&f, &ref_id).unwrap_err();
    assert_eq!(err.code, ErrorCode::RepositoryChanged, "{}", err.message);
}

#[test]
fn tag_details_reannotation_to_the_same_commit_is_repository_changed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"ORIGINAL\n");
    let f = ActionFixture::open(&t);
    let ref_id = f.ref_id("v1", RefType::Tag);
    let original = t.oid("refs/tags/v1");
    // Same peeled commit, but a different retained tag object (new message and
    // tagger). The old authority must not read the replacement's annotation.
    raw_tag(&t, "v1", &root, "Other Author", "other@example.invalid", b"REPLACEMENT\n");
    let replaced = t.oid("refs/tags/v1");
    assert_ne!(original, replaced);
    assert_eq!(t.oid("refs/tags/v1^{commit}"), root, "the peeled commit is unchanged");
    let error = details(&f, &ref_id).unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert!(!error.message.is_empty());
}

#[test]
fn tag_details_supports_graph_query() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"tag\n");
    let f = ActionFixture::open_graph(&t);
    let graph = f.graph.as_ref().expect("graph query");
    let tag = graph.refs.iter().find(|r| r.r#type == RefType::Tag)
        .expect("graph must expose tag references").ref_id.clone();
    let d = f.service.get_tag_details(TagDetailsRequest {
        request_id: "tag-details".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: graph.query_id.clone(),
        ref_id: tag,
    }).unwrap();
    assert_eq!(d.name, "v1");
    assert_eq!(d.commit_oid, root);
    assert_eq!(d.tagger, "Tag Author");
    assert_eq!(d.message, "tag");
}

#[test]
fn tag_details_is_busy_while_history_refresh_is_pending() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"tag\n");
    let control = TestRepo::empty();
    let script = delaying_git("history", "hold-history", "history-started", &control.root);
    let f = fixture_with_git(&t, &control, &script);
    let ref_id = f.ref_id("v1", RefType::Tag);
    let hold = control.root.join("hold-history");
    let started = control.root.join("history-started");
    std::fs::write(&hold, b"").unwrap();
    std::thread::scope(|scope| {
        let _release = Release(hold.clone());
        let refresh = scope.spawn(|| f.service.history(LoadHistoryRequest::Refresh {
            request_id: "refresh".into(),
            repo_id: f.repo.repo_id.clone(),
            filter_ref_id: None,
            show_remote_branches: true,
        }));
        wait_exists(&started);
        let err = details(&f, &ref_id).unwrap_err();
        assert_eq!(err.code, ErrorCode::Busy, "{}", err.message);
        std::fs::remove_file(&hold).unwrap();
        refresh.join().unwrap().unwrap();
    });
}

#[test]
fn tag_details_started_before_refresh_finishes_is_stale() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"a\n");
    let root = t.commit("root");
    raw_tag(&t, "v1", &root, "Tag Author", "author@example.invalid", b"tag\n");
    let control = TestRepo::empty();
    let script = delaying_git("tag", "hold-tag", "tag-started", &control.root);
    let f = fixture_with_git(&t, &control, &script);
    let ref_id = f.ref_id("v1", RefType::Tag);
    let hold = control.root.join("hold-tag");
    let started = control.root.join("tag-started");
    std::fs::write(&hold, b"").unwrap();
    std::thread::scope(|scope| {
        let _release = Release(hold.clone());
        let call = scope.spawn(|| details(&f, &ref_id));
        wait_exists(&started);
        let published = f.service.history(LoadHistoryRequest::Refresh {
            request_id: "refresh".into(),
            repo_id: f.repo.repo_id.clone(),
            filter_ref_id: None,
            show_remote_branches: true,
        });
        std::fs::remove_file(&hold).unwrap();
        let published = published.unwrap();
        assert_ne!(published.query_id, f.history.query_id);
        let err = call.join().unwrap().unwrap_err();
        assert_eq!(err.code, ErrorCode::StaleRequest, "{}", err.message);
    });
}
