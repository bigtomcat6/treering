mod common;

use common::{git_binary, ActionFixture, TestRepo};
use treering_core::types::*;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct KeyPair {
    public: PathBuf,
}

struct Keys {
    dir: TestRepo,
    alice: KeyPair,
    mallory: KeyPair,
}

fn generate_key(dir: &TestRepo, name: &str) -> KeyPair {
    let private = dir.root.join(name);
    let status = Command::new("/usr/bin/ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", ""])
        .arg("-f")
        .arg(&private)
        .status()
        .unwrap();
    assert!(status.success(), "fixture ssh-keygen must succeed");
    let public = private.with_extension("pub");
    assert!(public.is_file(), "ssh-keygen must write the public key");
    KeyPair { public }
}

impl Keys {
    fn new() -> Self {
        let dir = TestRepo::empty();
        let alice = generate_key(&dir, "alice");
        let mallory = generate_key(&dir, "mallory");
        Self { dir, alice, mallory }
    }
}

fn fingerprint(public: &Path) -> String {
    let output = Command::new("/usr/bin/ssh-keygen").arg("-lf").arg(public).output().unwrap();
    assert!(output.status.success(), "fixture ssh-keygen -lf must succeed");
    let text = String::from_utf8(output.stdout).unwrap();
    let value = text.split_whitespace().nth(1).expect("fingerprint").to_owned();
    assert!(value.starts_with("SHA256:"), "{value}");
    value
}

fn write_allowed(path: &Path, principal: &str, key: &KeyPair) {
    let public = std::fs::read_to_string(&key.public).unwrap();
    std::fs::write(path, format!("{principal} {}\n", public.trim_end())).unwrap();
}

fn use_key(t: &TestRepo, key: &KeyPair) {
    t.git(&["config", "gpg.format", "ssh"]);
    t.git(&["config", "user.signingkey", key.public.to_str().unwrap()]);
}

fn signed_commit(t: &TestRepo, message: &str) -> String {
    t.git(&["add", "--all"]);
    t.git(&["commit", "-S", "-m", message]);
    t.oid("HEAD")
}

fn append_global(f: &ActionFixture, body: &str) {
    let mut config = std::fs::read_to_string(&f.global_config).unwrap();
    config.push_str(body);
    std::fs::write(&f.global_config, config).unwrap();
}

fn append_repo(t: &TestRepo, body: &str) {
    let path = t.root.join(".git/config");
    let mut config = std::fs::read(&path).unwrap();
    config.extend_from_slice(body.as_bytes());
    t.write(b".git/config", &config);
}

fn bind_settings(f: &ActionFixture) {
    let dir = TestRepo::empty().root.clone();
    f.service.bind_data_dir(dir).unwrap();
}

fn signature_setting(f: &ActionFixture, enabled: bool) {
    let mut changes = serde_json::Map::new();
    changes.insert("repository.commits.showSignatureStatus".into(), serde_json::json!(enabled));
    f.service.update_settings(UpdateSettingsRequest { request_id: "u".into(), changes, ui_state: None }).unwrap();
}

fn refresh_graph(f: &mut ActionFixture) {
    f.refresh();
    f.refresh_graph();
}

fn change_details(f: &ActionFixture, target: ChangeTarget) -> Result<ChangeDetailsResult, AppError> {
    let graph = f.graph.as_ref().expect("graph query");
    f.service.get_change_details(ChangeDetailsRequest {
        request_id: "d".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: graph.query_id.clone(),
        target,
    })
}

fn commit_details(f: &ActionFixture, oid: &str) -> Result<ChangeDetailsResult, AppError> {
    change_details(f, ChangeTarget::Commit { oid: oid.into() })
}

fn tag_details(f: &ActionFixture, name: &str) -> Result<TagDetails, AppError> {
    let ref_id = f.ref_id(name, RefType::Tag);
    f.service.get_tag_details(TagDetailsRequest {
        request_id: "tag-details".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: f.history.query_id.clone(),
        ref_id,
    })
}

fn real_verify_tag(t: &TestRepo, name: &str) -> Output {
    let mut command = Command::new(git_binary());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_") {
            command.env_remove(key);
        }
    }
    command
        .current_dir(&t.root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .args(["verify-tag", "--raw", name])
        .output()
        .unwrap()
}

fn assert_signature(signature: &SignatureInfo, status: SignatureStatus, signer: &str, key: &str) {
    assert_eq!(signature.status, status);
    assert_eq!(signature.signer, signer);
    assert_eq!(signature.key, key);
}

#[test]
fn signed_commit_good() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.alice);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed");
    bind_settings(&f);
    signature_setting(&f, true);
    refresh_graph(&mut f);

    let details = commit_details(&f, &oid).unwrap();
    let signature = details.commit.expect("commit info").signature.expect("signature status");
    assert_signature(&signature, SignatureStatus::G, "alice@example.invalid", &fingerprint(&keys.alice.public));
    assert!(!details.warnings.iter().any(|w| w.code == "signatureUnknown"));
}

#[test]
fn global_allowed_signers_used() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    append_global(&f, &format!("[gpg \"ssh\"]\n\tallowedSignersFile = {}\n", allowed.display()));
    use_key(&t, &keys.alice);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed");
    bind_settings(&f);
    signature_setting(&f, true);
    refresh_graph(&mut f);

    assert_ne!(t.try_git(&["config", "--local", "--get", "gpg.ssh.allowedSignersFile"]).0, 0, "the allowed list must exist only in the global fixture");
    let details = commit_details(&f, &oid).unwrap();
    let signature = details.commit.expect("commit info").signature.expect("signature status");
    assert_signature(&signature, SignatureStatus::G, "alice@example.invalid", &fingerprint(&keys.alice.public));
}

#[test]
fn included_local_signers_override_global() {
    let keys = Keys::new();
    let allowed_alice = keys.dir.root.join("allowed-alice");
    let allowed_mallory = keys.dir.root.join("allowed-mallory");
    write_allowed(&allowed_alice, "alice@example.invalid", &keys.alice);
    write_allowed(&allowed_mallory, "mallory@example.invalid", &keys.mallory);
    let alice_fingerprint = fingerprint(&keys.alice.public);

    for variant in ["local", "include", "includeIf", "worktree"] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("base");
        let mut f = ActionFixture::open(&t);
        append_global(&f, &format!("[gpg \"ssh\"]\n\tallowedSignersFile = {}\n", allowed_mallory.display()));
        use_key(&t, &keys.alice);
        t.write(b"a", b"two\n");
        let oid = signed_commit(&t, "signed");
        t.git(&["tag", "-s", "v1", "-m", "signed tag"]);

        match variant {
            "local" => {
                t.git(&["config", "gpg.ssh.allowedSignersFile", allowed_alice.to_str().unwrap()]);
            }
            "include" => {
                t.write(b"included-signers", format!("[gpg \"ssh\"]\n\tallowedSignersFile = {}\n", allowed_alice.display()).as_bytes());
                append_repo(&t, &format!("[include]\n\tpath = {}\n", t.root.join("included-signers").display()));
            }
            "includeIf" => {
                t.write(b"included-if-signers", format!("[gpg \"ssh\"]\n\tallowedSignersFile = {}\n", allowed_alice.display()).as_bytes());
                append_repo(&t, &format!("[includeIf \"gitdir:{}/\"]\n\tpath = {}\n", t.root.display(), t.root.join("included-if-signers").display()));
            }
            "worktree" => {
                t.git(&["config", "extensions.worktreeConfig", "true"]);
                t.git(&["config", "--worktree", "gpg.ssh.allowedSignersFile", allowed_alice.to_str().unwrap()]);
            }
            _ => unreachable!(),
        }

        bind_settings(&f);
        signature_setting(&f, true);
        refresh_graph(&mut f);

        let details = commit_details(&f, &oid).unwrap();
        let commit_signature = details.commit.expect("commit info").signature.expect("commit signature");
        assert_signature(&commit_signature, SignatureStatus::G, "alice@example.invalid", &alice_fingerprint);
        let tag = tag_details(&f, "v1").unwrap();
        let tag_signature = tag.signature.expect("tag signature");
        assert_signature(&tag_signature, SignatureStatus::G, "alice@example.invalid", &alice_fingerprint);
    }
}

#[test]
fn signer_not_allowed_is_u() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.mallory);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed by mallory");
    bind_settings(&f);
    signature_setting(&f, true);
    refresh_graph(&mut f);

    let details = commit_details(&f, &oid).unwrap();
    let signature = details.commit.expect("commit info").signature.expect("signature status");
    assert_signature(&signature, SignatureStatus::U, "", &fingerprint(&keys.mallory.public));
}

#[test]
fn no_allowed_signers_is_null() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    use_key(&t, &keys.alice);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed without a principal list");
    bind_settings(&f);
    signature_setting(&f, true);
    refresh_graph(&mut f);

    assert_ne!(t.try_git(&["config", "--local", "--get", "gpg.ssh.allowedSignersFile"]).0, 0);
    let details = commit_details(&f, &oid).unwrap();
    assert!(details.commit.expect("commit info").signature.is_none());
    assert!(!details.warnings.iter().any(|w| w.code == "signatureUnknown"));
}

#[test]
fn unsigned_commit_null() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    let oid = t.commit("unsigned");
    let mut f = ActionFixture::open(&t);
    bind_settings(&f);
    signature_setting(&f, true);

    f.refresh_graph();
    let details = commit_details(&f, &oid).unwrap();
    assert!(details.commit.expect("commit info").signature.is_none());

    t.write(b"a", b"stashed\n");
    t.git(&["stash", "push", "-m", "stash"]);
    f.refresh_graph();
    let stash_id = f.stash_id(0);
    let stash = change_details(&f, ChangeTarget::Stash { stash_id }).unwrap();
    assert!(stash.commit.expect("stash commit info").signature.is_none());

    t.write(b"a", b"dirty\n");
    let uncommitted = change_details(&f, ChangeTarget::Uncommitted).unwrap();
    assert!(uncommitted.commit.is_none(), "an uncommitted target must not expose a commit signature");
}

#[test]
fn setting_off_runs_no_program() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.alice);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed");
    bind_settings(&f);
    signature_setting(&f, false);
    refresh_graph(&mut f);

    let sentinel = t.configure_hostile_helpers();
    let script = t.root.join("hostile-helper.sh");
    t.git(&["config", "gpg.ssh.program", script.to_str().unwrap()]);
    assert_eq!(t.git(&["config", "--get", "log.showSignature"]), "true");

    let details = commit_details(&f, &oid).unwrap();
    assert!(details.commit.expect("commit info").signature.is_none());
    assert!(!sentinel.exists(), "signature display disabled must not run a signing program");
}

#[test]
fn ssh_signed_tag_good() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.alice);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.git(&["tag", "-s", "v1", "-m", "signed tag"]);
    let mut f = f;
    f.refresh();
    bind_settings(&f);
    signature_setting(&f, false);

    let tag = tag_details(&f, "v1").unwrap();
    assert!(tag.signed, "the tag signature block must be detected");
    let signature = tag.signature.expect("tag signature");
    assert_signature(&signature, SignatureStatus::G, "alice@example.invalid", &fingerprint(&keys.alice.public));
}

#[test]
fn ssh_signed_tag_unknown_signer_is_u() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.mallory);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.git(&["tag", "-s", "v1", "-m", "signed by mallory"]);
    let mut f = f;
    f.refresh();

    let raw = real_verify_tag(&t, "v1");
    assert!(!raw.status.success(), "the real verifier must reject an unmatched principal");
    let text = String::from_utf8_lossy(&raw.stderr);
    assert!(text.contains("Good \"git\" signature with "), "{text}");
    assert!(!text.contains("Good \"git\" signature for "), "{text}");
    assert!(text.contains("No principal matched."), "{text}");

    bind_settings(&f);
    signature_setting(&f, true);
    let signature = tag_details(&f, "v1").unwrap().signature.expect("tag signature");
    assert_signature(&signature, SignatureStatus::U, "", &fingerprint(&keys.mallory.public));

    signature_setting(&f, false);
    let disabled = tag_details(&f, "v1").unwrap().signature.expect("tag signature");
    assert_signature(&disabled, SignatureStatus::U, "", &fingerprint(&keys.mallory.public));
}

#[test]
fn tampered_tag_is_bad() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.alice);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.git(&["tag", "-s", "v1", "-m", "signed tag"]);
    let mut f = f;
    f.refresh();

    let raw = t.git_bytes(&[OsString::from("cat-file"), OsString::from("tag"), OsString::from("v1")]);
    let marker = b"-----BEGIN SSH SIGNATURE-----";
    let position = raw.windows(marker.len()).position(|window| window == marker).expect("signature block");
    let mut tampered = raw[..position].to_vec();
    tampered.extend_from_slice(b"tampered\n");
    tampered.extend_from_slice(&raw[position..]);
    let object = t.plumbing(&["hash-object", "-t", "tag", "-w", "--stdin"], &tampered);
    t.git(&["update-ref", "refs/tags/v2", &object]);
    f.refresh();

    let raw_verify = real_verify_tag(&t, "v2");
    assert!(!raw_verify.status.success());
    assert!(String::from_utf8_lossy(&raw_verify.stderr).contains("Could not verify signature"));
    let tag = tag_details(&f, "v2").unwrap();
    assert_eq!(tag.signature.expect("tag signature").status, SignatureStatus::B);
}

#[test]
fn local_program_overrides_ignored() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let mut f = ActionFixture::open(&t);
    let keys = Keys::new();
    let allowed = keys.dir.root.join("allowed-alice");
    write_allowed(&allowed, "alice@example.invalid", &keys.alice);
    use_key(&t, &keys.alice);
    t.git(&["config", "gpg.ssh.allowedSignersFile", allowed.to_str().unwrap()]);
    t.write(b"a", b"two\n");
    let oid = signed_commit(&t, "signed");
    t.git(&["tag", "-s", "v1", "-m", "signed tag"]);
    bind_settings(&f);
    signature_setting(&f, true);
    refresh_graph(&mut f);

    let sentinel = t.configure_hostile_helpers();
    let script = t.root.join("hostile-helper.sh");
    t.git(&["config", "gpg.ssh.program", script.to_str().unwrap()]);

    let details = commit_details(&f, &oid).unwrap();
    let signature = details.commit.expect("commit info").signature.expect("commit signature");
    assert_signature(&signature, SignatureStatus::G, "alice@example.invalid", &fingerprint(&keys.alice.public));
    let tag = tag_details(&f, "v1").unwrap();
    let tag_signature = tag.signature.expect("tag signature");
    assert_signature(&tag_signature, SignatureStatus::G, "alice@example.invalid", &fingerprint(&keys.alice.public));
    assert!(!sentinel.exists(), "repository-configured signing programs must be ignored");
}

#[test]
fn missing_signing_program_does_not_fail_details() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    let base = t.commit("base");
    let tree = t.oid("HEAD^{tree}");
    let commit = t.commit_signed_looking(&tree, "fake");
    let tag = t.plumbing(
        &["hash-object", "-t", "tag", "-w", "--stdin"],
        format!(
            "object {base}\ntype commit\ntag fake\ntagger Fixture <{}> 1700000000 +0000\n\nfake\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n",
            ["tagger", "example.invalid"].join("@")
        ).as_bytes(),
    );
    t.git(&["update-ref", "refs/tags/fake", &tag]);
    let mut f = ActionFixture::open(&t);
    append_global(&f, "[gpg]\n\tprogram = /nonexistent/gpg\n");
    bind_settings(&f);
    signature_setting(&f, true);
    f.refresh_graph();

    let details = commit_details(&f, &commit).unwrap();
    let signature = details.commit.expect("commit info").signature;
    assert!(signature.is_none(), "Git reports N when the configured program cannot be executed");
    let tag = tag_details(&f, "fake").unwrap();
    let signature = tag.signature.expect("tag signature");
    assert_eq!(signature.status, SignatureStatus::E);
    assert_eq!(signature.signer, "");
    assert_eq!(signature.key, "");
}
