mod common;

use std::path::{Path,PathBuf};
use std::process::Command;
use std::sync::{Arc,Mutex};
use common::{git_binary, graph_options, RepoSnapshot, TestRepo, TestService};
use treering_core::exec::UserEnv;
use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::opener::Opener;
use treering_core::types::*;

struct Fixture { service: TestService, repo: RepoInfo, home: TestRepo, global: PathBuf }
impl Fixture {
    fn new(t: &TestRepo, set_env: bool) -> Self {
        let home = TestRepo::empty();
        let global = home.root.join("gitconfig");
        std::fs::write(&global, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
        let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
        if set_env { service.set_user_env(UserEnv::for_test(&home.root, &global, &git_binary())); }
        assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
        let repo = service.add_and_open(&t.root).unwrap();
        Self { service, repo, home, global }
    }
    fn env(&self) -> UserEnv { UserEnv::for_test(&self.home.root, &self.global, &git_binary()) }
    fn set_env(&self) { self.service.set_user_env(self.env()); }
    fn load(&self) -> GraphResult {
        self.service.load_graph(LoadGraphRequest::Load {
            request_id: "g".into(), repo_id: self.repo.repo_id.clone(), selection: GraphSelection::All, options: graph_options(), count: 100,
        }).unwrap()
    }
    fn details(&self, query_id: &str) -> ChangeDetailsResult {
        self.service.get_change_details(ChangeDetailsRequest {
            request_id: "d".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), target: ChangeTarget::Uncommitted,
        }).unwrap()
    }
    fn diff(&self, query_id: &str, details_id: &str, file_id: &str) -> ChangeDiffResult {
        self.service.get_change_diff(ChangeDiffRequest {
            request_id: "f".into(), repo_id: self.repo.repo_id.clone(), query_id: query_id.into(), details_id: details_id.into(), file_id: file_id.into(),
        }).unwrap()
    }
}
fn install_filter(t: &TestRepo, driver: &str, script: &str) {
    for var in ["clean", "smudge", "process"] {
        let key = format!("filter.{driver}.{var}");
        t.git(&["config", &key, script]);
    }
    t.git(&["config", &format!("filter.{driver}.required"), "true"]);
}
fn file_by_path<'a>(files: &'a [ChangeFile], path: &str) -> &'a ChangeFile {
    files.iter().find(|f| f.to.as_ref().is_some_and(|s| s.display_path == path) || f.from.as_ref().is_some_and(|s| s.display_path == path))
        .unwrap_or_else(|| panic!("missing change file {path}"))
}
fn hostile_case(driver: &str, attributes: &[u8]) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitattributes", attributes);
    t.write(b"f", b"one\n");
    t.commit("base");
    t.write(b"f", b"two\n");
    t.write(b"u", b"untracked\n");
    let sentinel = t.configure_hostile_helpers();
    let before = RepoSnapshot::capture(&t);
    let config_path = t.root.join(".git/config");
    let base_config = std::fs::read(&config_path).unwrap();
    let script = t.root.join("hostile-helper.sh");
    install_filter(&t, driver, script.to_str().unwrap());
    let hostile_config = std::fs::read(&config_path).unwrap();
    let fixture = Fixture::new(&t, true);
    let graph = fixture.load();
    assert!(graph.uncommitted.as_ref().and_then(|u| u.change_count).is_some_and(|n| n > 0), "hostile worktree count missing");
    let details = fixture.details(&graph.query_id);
    let modified = file_by_path(&details.files, "f");
    assert_eq!(modified.status, ChangeFileStatus::M);
    let patch = fixture.diff(&graph.query_id, &details.details_id, &modified.file_id);
    assert_eq!(patch.status, DiffStatus::Text);
    assert!(patch.patch.as_deref().is_some_and(|p| p.contains("-one") && p.contains("+two")));
    let untracked = file_by_path(&details.files, "u");
    let patch = fixture.diff(&graph.query_id, &details.details_id, &untracked.file_id);
    assert_eq!(patch.status, DiffStatus::Text);
    assert!(patch.patch.as_deref().is_some_and(|p| p.contains("+untracked")));
    assert!(!sentinel.exists(), "a hostile filter helper ran");
    assert_eq!(std::fs::read(&config_path).unwrap(), hostile_config, "read path changed repository config");
    std::fs::write(&config_path, base_config).unwrap();
    assert_eq!(before, RepoSnapshot::capture(&t));
}

#[test]
fn hostile_worktree_reads_have_no_side_effects() {
    hostile_case("hostile", b"* filter=hostile diff=hostile\n");
}

#[test]
fn dotted_driver_name_is_disabled() {
    hostile_case("a.b", b"* filter=a.b diff=a.b\n");
}

#[test]
fn dirty_submodule_is_not_entered() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n");
    t.commit("base");
    let target = t.oid("HEAD");
    t.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{target},sub")]);
    t.git(&["commit", "-m", "gitlink"]);
    // Open the root repository before planting a hostile nested marker: the
    // product scan treats an unverified nested .git as partial, while this test
    // is about a dirty already-initialized submodule read path.
    let fixture = Fixture::new(&t, true);
    let sentinel = t.root.join("sub/HOSTILE_SENTINEL");
    let body = format!("#!/bin/sh\ntouch \"{}\"\nexit 7\n", sentinel.display());
    let script = t.executable(b"sub/hostile-helper.sh", body.as_bytes());
    let config = format!("[filter \"subhostile\"]\n\tclean = {0}\n\tsmudge = {0}\n\tprocess = {0}\n\trequired = true\n[core]\n\tfsmonitor = {0}\n", script.display());
    t.write(b"sub/.git/config", config.as_bytes());
    t.write(b"sub/.gitattributes", b"* filter=subhostile diff=subhostile\n");
    t.write(b"sub/file", b"two\n");
    let graph = fixture.load();
    let details = fixture.details(&graph.query_id);
    assert!(!sentinel.exists(), "read path entered a dirty submodule");
    assert!(details.files.iter().all(|f| f.to.as_ref().is_none_or(|s| !s.display_path.starts_with("sub/"))), "{:?}", details.files);
}

#[test]
fn global_excludes_file_is_mirrored() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"one\n");
    t.commit("base");
    t.write(b"x.log", b"data\n");
    let fixture = Fixture::new(&t, false);
    let graph = fixture.load();
    assert_eq!(graph.uncommitted.as_ref().and_then(|u| u.change_count), Some(1));
    let details = fixture.details(&graph.query_id);
    assert_eq!(file_by_path(&details.files, "x.log").status, ChangeFileStatus::U);
    let ignore = fixture.home.root.join("ignore");
    std::fs::write(&ignore, b"*.log\n").unwrap();
    std::fs::write(&fixture.global, format!("[core]\n\texcludesFile = {}\n", ignore.display())).unwrap();
    fixture.set_env();
    let graph = fixture.load();
    assert!(graph.uncommitted.is_none(), "{:?}", graph.uncommitted);
    let details = fixture.details(&graph.query_id);
    assert!(!details.files.iter().any(|f| f.to.as_ref().is_some_and(|s| s.display_path == "x.log")));
}

#[test]
fn local_ignore_matches_clean_preview() {
    for kind in ["config", "include", "worktree"] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"base", b"one\n");
        t.commit("base");
        t.write(b"global-only", b"x\n");
        t.write(b"local-only", b"x\n");
        let fixture = Fixture::new(&t, false);
        let global_ignore = fixture.home.root.join("global-ignore");
        let local_ignore = fixture.home.root.join("local-ignore");
        std::fs::write(&global_ignore, b"global-only\n").unwrap();
        std::fs::write(&local_ignore, b"local-only\n").unwrap();
        std::fs::write(&fixture.global, format!("[core]\n\texcludesFile = {}\n", global_ignore.display())).unwrap();
        match kind {
            "config" => { t.git(&["config", "core.excludesFile", local_ignore.to_str().unwrap()]); },
            "include" => {
                let include = fixture.home.root.join("local.inc");
                std::fs::write(&include, format!("[core]\n\texcludesFile = {}\n", local_ignore.display())).unwrap();
                t.git(&["config", "include.path", include.to_str().unwrap()]);
            },
            _ => {
                t.git(&["config", "extensions.worktreeConfig", "true"]);
                t.git(&["config", "--worktree", "core.excludesFile", local_ignore.to_str().unwrap()]);
            },
        }
        fixture.set_env();
        let graph = fixture.load();
        assert_eq!(graph.uncommitted.as_ref().and_then(|u| u.change_count), Some(1), "{kind}");
        let details = fixture.details(&graph.query_id);
        assert_eq!(file_by_path(&details.files, "global-only").status, ChangeFileStatus::U, "{kind}");
        assert!(!details.files.iter().any(|f| f.to.as_ref().is_some_and(|s| s.display_path == "local-only")), "{kind}");
        let out = run_git_user(&t, &fixture.env(), &["clean", "--dry-run"]);
        assert!(out.status.success(), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        let preview = String::from_utf8_lossy(&out.stdout);
        assert!(preview.contains("global-only"), "{kind}: {preview}");
        assert!(!preview.contains("local-only"), "{kind}: {preview}");
    }
}

#[test]
fn local_autocrlf_preserves_real_diff() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.git(&["config", "core.autocrlf", "false"]);
    t.write(b"a", b"a\n");
    t.commit("base");
    let fixture = Fixture::new(&t, false);
    std::fs::write(&fixture.global, b"[core]\n\tautocrlf = true\n").unwrap();
    t.write(b"a", b"a\r\n");
    fixture.set_env();
    let graph = fixture.load();
    assert_eq!(graph.uncommitted.as_ref().and_then(|u| u.change_count), Some(1));
    let details = fixture.details(&graph.query_id);
    let file = file_by_path(&details.files, "a");
    assert_eq!(file.status, ChangeFileStatus::M);
    let diff = fixture.diff(&graph.query_id, &details.details_id, &file.file_id);
    assert_eq!(diff.status, DiffStatus::Text);
    assert!(diff.patch.as_deref().is_some_and(|p| !p.is_empty()));
    let out = run_git_user(&t, &fixture.env(), &["diff", "--no-ext-diff", "--no-textconv", "--", "a"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!out.stdout.is_empty(), "user environment diff is empty");
}

fn run_git_user(t: &TestRepo, env: &UserEnv, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(git_binary());
    command.current_dir(&t.root).args(["--no-pager", "--no-optional-locks"]).args(args);
    command.env_clear();
    for (name, value) in env.vars() { command.env(name, value); }
    command.output().unwrap()
}

#[derive(Default)]
struct RecordingOpener { calls: Arc<Mutex<Vec<PathBuf>>> }
impl Opener for RecordingOpener {
    fn open_path(&self, path: &Path, _app: Option<&str>) -> Result<(), AppError> {
        self.calls.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }
    fn open_url(&self, _url: &str) -> Result<(), AppError> { Ok(()) }
}

#[test]
fn sp5_reads_do_not_run_hostile_helpers() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"f", b"one\ntwo\nthree\nfour\n");
    t.write(b"w", b"work one\n");
    t.write(b"content.txt", b"versioned\n");
    let commit = t.commit("C");
    t.git(&["mv", "f", "renamed"]);
    t.write(b"w", b"work changed\n");
    let sentinel = t.configure_hostile_helpers();
    let before = RepoSnapshot::capture(&t);
    let config_path = t.root.join(".git/config");
    let hostile_config = std::fs::read(&config_path).unwrap();
    let fixture = Fixture::new(&t, true);
    let graph = fixture.load();

    let compared = fixture.service.get_change_details(ChangeDetailsRequest {
        request_id: "compare".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        target: ChangeTarget::Compare { from: CompareEnd::Commit { oid: commit.clone() }, to: CompareEnd::Uncommitted },
    }).unwrap();
    let modified = file_by_path(&compared.files, "w");
    let diff = fixture.service.get_change_diff(ChangeDiffRequest {
        request_id: "compare-diff".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        details_id: compared.details_id.clone(), file_id: modified.file_id.clone(),
    }).unwrap();
    assert_eq!(diff.status, DiffStatus::Text);
    assert!(diff.patch.as_deref().is_some_and(|p| p.contains("-work one") && p.contains("+work changed")));

    let details = fixture.service.get_change_details(ChangeDetailsRequest {
        request_id: "commit".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        target: ChangeTarget::Commit { oid: commit.clone() },
    }).unwrap();
    let file = file_by_path(&details.files, "f");
    let working = fixture.service.get_working_file_diff(WorkingFileDiffRequest {
        request_id: "working".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        details_id: details.details_id.clone(), file_id: file.file_id.clone(),
    }).unwrap();
    assert_eq!(working.state, WorkingFileState::Renamed);
    assert!(working.patch.as_deref().is_some_and(|p| p.contains("rename from f") && p.contains("rename to renamed")));

    let content = fixture.service.get_file_content(FileContentRequest {
        request_id: "content".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        details_id: details.details_id.clone(), file_id: file.file_id.clone(), side: FileSideKind::To,
    }).unwrap();
    assert_eq!(content.status, DiffStatus::Text);
    assert_eq!(content.content.as_deref(), Some("one\ntwo\nthree\nfour\n"));

    let opener = Arc::new(RecordingOpener::default());
    fixture.service.set_opener(opener.clone());
    let opened = fixture.service.open_file(OpenFileRequest {
        request_id: "open".into(), repo_id: fixture.repo.repo_id.clone(), query_id: graph.query_id.clone(),
        details_id: details.details_id.clone(), file_id: file.file_id.clone(),
    }).unwrap();
    assert!(opened.opened);
    assert_eq!(opener.calls.lock().unwrap().as_slice(), &[t.root.join("renamed")]);
    assert!(!sentinel.exists(), "an SP5 read path ran a hostile helper");
    assert_eq!(std::fs::read(&config_path).unwrap(), hostile_config, "an SP5 read path changed repository config");
    assert_eq!(before, RepoSnapshot::capture(&t));
}
