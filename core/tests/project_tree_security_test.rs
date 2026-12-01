mod common;

use common::TestRepo;
use treering_core::git::{
    classify_project_root, discover_git, Budget, DiscoveryEnv, GitExec, ReadCancellation,
    Runner,
};
use treering_core::project_tree::scan_project;
use treering_core::types::project_tree::{ScanReason, ScanState};
use treering_core::types::ErrorCode;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn git_env() -> (Runner, GitExec) {
    let runner = Runner::new();
    let git = discover_git(&runner, &DiscoveryEnv { path: None, excluded: vec![] }, &Budget::rpc()).unwrap();
    (runner, git)
}

fn wait_for(path: &Path) -> Instant {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !path.exists() {
        assert!(Instant::now() < deadline, "timed out waiting for {}", path.display());
        std::thread::sleep(Duration::from_millis(5));
    }
    Instant::now()
}

fn mkfifo(path: &Path) {
    let status = Command::new("/usr/bin/mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo failed");
}

#[test]
fn scan_reads_have_no_repository_effects() {
    let (runner, git) = git_env();
    let repo = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    repo.write(b"file", b"fixture\n");
    repo.commit("one");
    let sentinel = repo.configure_hostile_helpers();

    let before = common::RepoSnapshot::capture(&repo);
    let healthy = scan_project(&runner, &git, &repo.root, 16, &Budget::rpc(), &ReadCancellation::new());
    let after = common::RepoSnapshot::capture(&repo);
    assert_eq!(healthy.state, ScanState::Complete);
    assert_eq!(healthy.repositories.len(), 1);
    assert!(healthy.repositories[0].project_root);
    assert_eq!(healthy.repositories[0].relative_path, Path::new("."));
    assert!(!sentinel.exists(), "a hostile repository helper ran during a read-only scan");
    assert_eq!(before, after, "HEAD/index/refs/config/worktree metadata changed during a scan");

    let special = TestRepo::empty();
    symlink(&repo.root, special.root.join("loop-to-root")).unwrap();
    symlink("self-loop", special.root.join("self-loop")).unwrap();
    mkfifo(&special.root.join("plain-fifo"));
    for directory in ["big-marker", "fifo-marker", "link-marker"] {
        fs::create_dir(special.root.join(directory)).unwrap();
    }
    fs::write(special.root.join("big-marker/.git"), vec![b'x'; 4097]).unwrap();
    mkfifo(&special.root.join("fifo-marker/.git"));
    let _ = symlink("missing-target", special.root.join("link-marker/.git"));
    let candidate = scan_project(&runner, &git, &special.root, 16, &Budget::rpc(), &ReadCancellation::new());

    assert_eq!(candidate.state, ScanState::Partial);
    assert_eq!(candidate.reason, Some(ScanReason::InvalidMetadata));
    assert!(candidate.repositories.is_empty());
    assert!(!sentinel.exists(), "a hostile repository helper ran during a read-only scan");
    assert_eq!(before, common::RepoSnapshot::capture(&repo), "HEAD/index/refs/config/worktree metadata changed during a scan");

    let long_root = PathBuf::from(format!("/{}", "a".repeat(4096)));
    let bounded = scan_project(&runner, &git, &long_root, 3, &Budget::rpc(), &ReadCancellation::new());
    assert_eq!(bounded.state, ScanState::Failed);
    assert_eq!(bounded.reason, Some(ScanReason::ByteLimit));
    assert_eq!(bounded.directories, 0);
    assert_eq!(bounded.entries, 0);
}

#[test]
fn scan_cancel_is_local() {
    let runner = Runner::new();
    let helper = TestRepo::empty();
    let scan_pid = helper.root.join("scan.pid");
    let scan_started = helper.root.join("scan.started");
    let normal_pid = helper.root.join("normal.pid");
    let normal_started = helper.root.join("normal.started");
    let candidate = TestRepo::empty();
    fs::create_dir(candidate.root.join(".git")).unwrap();
    let slow_git = helper.executable(
        b"slow-git",
        format!(
            "#!/bin/sh\necho $$ > \"{pid}\"\ncase \"$*\" in\n  *--is-bare-repository*) echo false ;;\n  *--show-toplevel*) echo \"{root}\" ;;\n  *--absolute-git-dir*) echo \"{root}/.git\" ;;\n  *--git-common-dir*) echo \"{root}/.git\" ;;\n  *--show-object-format*) echo sha1 ;;\n  *) touch \"{started}\"; while :; do :; done ;;\nesac\n",
            pid = scan_pid.display(),
            root = candidate.root.display(),
            started = scan_started.display()
        )
        .as_bytes(),
    );
    let normal_exec = helper.executable(
        b"normal-read",
        format!(
            "#!/bin/sh\necho $$ > \"{}\"\ntouch \"{}\"\nwhile :; do :; done\n",
            normal_pid.display(),
            normal_started.display()
        )
        .as_bytes(),
    );

    let normal_runner = runner.clone();
    let normal = std::thread::spawn(move || normal_runner.test_spawn_read(&normal_exec, Duration::from_secs(2)));
    wait_for(&normal_started);
    let normal_start = Instant::now();

    let token = ReadCancellation::new();
    let scan_token = token.clone();
    let scan_runner = runner.clone();
    let scan_git = GitExec { path: slow_git, version: "2.47.1".into() };
    let scan_root = candidate.root.clone();
    let scan = std::thread::spawn(move || {
        classify_project_root(&scan_runner, &scan_git, &scan_root, &Budget::rpc(), &scan_token)
    });
    wait_for(&scan_started);

    token.cancel();
    let result = scan.join().unwrap();
    assert!(matches!(result, Err(ref error) if error.code == ErrorCode::Cancelled), "local cancellation did not end only the scan read: {result:?}");
    assert!(!normal.is_finished(), "cancelling one read stopped the unrelated normal read");
    let normal_result = normal.join().unwrap();
    assert!(normal_result.is_err(), "normal read unexpectedly succeeded");
    assert!(normal_start.elapsed() >= Duration::from_secs(1), "normal read ended too early");
    assert_ne!(normal_result.unwrap_err().code, ErrorCode::StaleRequest, "scan cancellation shut down the shared Runner");

    let pid = fs::read_to_string(&scan_pid).unwrap().trim().to_owned();
    let alive = Command::new("/bin/kill")
        .args(["-0", &pid])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(!alive, "the cancelled Git child {pid} was not reaped");
    runner.test_spawn_read(Path::new("/usr/bin/true"), Duration::from_secs(1)).unwrap();
}

fn fake_git(t: &TestRepo, name: &[u8], version: &str, sentinel: Option<&Path>) -> PathBuf {
    let touch = sentinel.map(|path| format!("touch \"{}\"\n", path.display())).unwrap_or_default();
    t.executable(name, format!("#!/bin/sh\n{touch}echo \"git version {version}\"\n").as_bytes())
}

#[test]
fn git_executable_inside_project_domain_is_never_spawned() {
    let (runner, git) = git_env();
    let repo = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    let sentinel = repo.root.join("exec-inside-project");
    let fake = repo.executable(
        b"bin/git",
        format!(
            "#!/bin/sh\ntouch \"{}\"\nexec \"{}\" \"$@\"\n",
            sentinel.display(),
            git.path.display()
        )
        .as_bytes(),
    );
    let fake_exec = GitExec { path: fs::canonicalize(fake).unwrap(), version: git.version.clone() };

    let direct = classify_project_root(&runner, &fake_exec, &repo.root, &Budget::rpc(), &ReadCancellation::new());
    assert!(direct.is_err(), "a repository-local executable was accepted for classification: {direct:?}");
    assert!(!sentinel.exists(), "a repository-local executable ran during direct classification");

    let candidate = scan_project(&runner, &fake_exec, &repo.root, 3, &Budget::rpc(), &ReadCancellation::new());
    assert!(!sentinel.exists(), "a repository-local executable ran during a project scan: {candidate:?}");
}

#[test]
fn previously_verified_git_is_rechecked_after_becoming_a_candidate() {
    let runner = Runner::new();
    let real = git_env().1;
    let container = TestRepo::empty();
    let sentinel = container.root.join("verified-then-inside");
    let fake = container.executable(
        b"tools/bin/git",
        format!(
            "#!/bin/sh\ncase \"$*\" in\n  *--version*) echo 'git version 2.47.1' ;;\n  *) touch \"{}\"; exec \"{}\" \"$@\" ;;\nesac\n",
            sentinel.display(),
            real.path.display()
        )
        .as_bytes(),
    );
    let fixed = [PathBuf::from("/opt/homebrew"), PathBuf::from("/usr/local"), PathBuf::from("/usr")];
    let environment = DiscoveryEnv { path: Some(fake.parent().unwrap().to_path_buf().into_os_string()), excluded: fixed.to_vec() };
    let discovered = discover_git(&runner, &environment, &Budget::rpc()).unwrap();
    assert_eq!(discovered.path, fs::canonicalize(&fake).unwrap());
    assert_eq!(discovered.version, "2.47.1");
    assert!(!sentinel.exists(), "the version probe executed a repository program");

    container.git(&["init", "nested-repo"]);
    let candidate = scan_project(&runner, &discovered, &container.root, 3, &Budget::rpc(), &ReadCancellation::new());
    assert!(!sentinel.exists(), "a previously verified executable was not rechecked after entering the candidate: {candidate:?}");
}

#[test]
fn discovered_git_in_ancestor_marker_domains_is_never_spawned() {
    const PROBE: &str = "PROJECT_TREE_ANCESTOR_EXEC_PROBE";
    if std::env::var_os(PROBE).is_none() {
        let home = TestRepo::empty();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "discovered_git_in_ancestor_marker_domains_is_never_spawned", "--nocapture"])
            .env(PROBE, "1")
            .env("HOME", &home.root)
            .output()
            .unwrap();
        assert!(output.status.success(), "isolated ancestor-domain probe failed:\n{}{}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        return;
    }

    let (runner, real) = git_env();
    let mut failures = Vec::new();
    for case in ["own-marker", "multiple-ancestors", "symlink-marker", "bare-markers"] {
        let ancestor = TestRepo::empty();
        let marker_target = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
        match case {
            "symlink-marker" => symlink(marker_target.root.join(".git"), ancestor.root.join(".git")).unwrap(),
            "bare-markers" => { ancestor.git(&["init", "--bare"]); }
            _ => { ancestor.git(&["init"]); }
        }
        let (project, classified) = if case == "multiple-ancestors" {
            ancestor.git(&["init", "middle"]);
            ancestor.git(&["init", "middle/nested-project/child"]);
            (ancestor.root.join("middle/nested-project"), ancestor.root.join("middle/nested-project/child"))
        } else {
            if case == "bare-markers" {
                ancestor.git(&["init", "--bare", "nested-project"]);
            } else {
                ancestor.git(&["init", "nested-project"]);
            }
            let project = ancestor.root.join("nested-project");
            (project.clone(), project)
        };
        let sentinel = ancestor.root.join("ancestor-wrapper-ran");
        let wrapper = ancestor.executable(
            b"tools/git",
            format!("#!/bin/sh\ntouch \"{}\"\nexec \"{}\" \"$@\"\n", sentinel.display(), real.path.display()).as_bytes(),
        );
        let environment = DiscoveryEnv {
            path: Some(wrapper.parent().unwrap().to_path_buf().into_os_string()),
            excluded: vec!["/opt/homebrew".into(), "/usr/local".into(), "/usr".into(), project.clone()],
        };
        let discovered = discover_git(&runner, &environment, &Budget::rpc()).unwrap();
        assert_eq!(discovered.path, fs::canonicalize(&wrapper).unwrap(), "{case}: fixture did not discover the wrapper");
        assert!(sentinel.exists(), "{case}: the real discover_git version probe did not execute the wrapper");
        fs::remove_file(&sentinel).unwrap();

        let direct = classify_project_root(&runner, &discovered, &classified, &Budget::rpc(), &ReadCancellation::new());
        let classification_spawned = sentinel.exists();
        if classification_spawned {
            fs::remove_file(&sentinel).unwrap();
        }
        let scanned = scan_project(&runner, &discovered, &project, 3, &Budget::rpc(), &ReadCancellation::new());
        let scan_spawned = sentinel.exists();
        if !matches!(&direct, Err(error) if error.code == ErrorCode::GitUnavailable)
            || classification_spawned
            || scan_spawned
            || scanned.state != ScanState::Failed
            || scanned.reason != Some(ScanReason::InvalidMetadata)
            || !scanned.repositories.is_empty()
        {
            failures.push(format!("{case}: classification_spawned={classification_spawned}, scan_spawned={scan_spawned}, direct={direct:?}, scan={scanned:?}"));
        }
    }
    assert!(failures.is_empty(), "ancestor executable domains were truncated:\n{}", failures.join("\n"));
}

#[test]
fn strict_git_discovery_excludes_project_candidate_and_ancestor_markers() {
    let runner = Runner::new();
    let fixed = [PathBuf::from("/opt/homebrew"), PathBuf::from("/usr/local"), PathBuf::from("/usr")];
    let tools = TestRepo::empty();
    let rejected_sentinel = tools.root.join("rejected-ran");
    let old = fake_git(&tools, b"old/git", "2.46.0", Some(&rejected_sentinel));
    let good = fake_git(&tools, b"good/git", "2.47.1", None);
    let path = std::env::join_paths([old.parent().unwrap(), good.parent().unwrap()]).unwrap();
    let environment = DiscoveryEnv { path: Some(path), excluded: fixed.to_vec() };
    let discovered = discover_git(&runner, &environment, &Budget::rpc()).unwrap();
    assert_eq!(discovered.path, fs::canonicalize(&good).unwrap());
    assert_eq!(discovered.version, "2.47.1");
    assert!(rejected_sentinel.exists(), "the rejected Git executable was not actually version-checked");

    let project = TestRepo::empty();
    let project_sentinel = project.root.join("project-git-ran");
    fake_git(&project, b"bin/git", "2.47.1", Some(&project_sentinel));
    let environment = DiscoveryEnv {
        path: Some(project.root.join("bin").into_os_string()),
        excluded: fixed.iter().cloned().chain([project.root.clone()]).collect(),
    };
    assert!(matches!(discover_git(&runner, &environment, &Budget::rpc()), Err(error) if error.code == ErrorCode::GitMissing));
    assert!(!project_sentinel.exists(), "Git was selected from the current project root");

    let ancestor = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    let ancestor_sentinel = ancestor.root.join("ancestor-git-ran");
    fake_git(&ancestor, b"bin/git", "2.47.1", Some(&ancestor_sentinel));
    let environment = DiscoveryEnv {
        path: Some(ancestor.root.join("bin").into_os_string()),
        excluded: fixed.iter().cloned().chain([ancestor.root.clone()]).collect(),
    };
    assert!(matches!(discover_git(&runner, &environment, &Budget::rpc()), Err(error) if error.code == ErrorCode::GitMissing));
    assert!(!ancestor_sentinel.exists(), "Git was selected from an ancestor marker domain");
}

#[test]
fn scan_does_not_follow_repository_symlinks() {
    let (runner, git) = git_env();
    let project = TestRepo::empty();
    let target = TestRepo::new(treering_core::types::ObjectFormat::Sha1);
    symlink(&target.root, project.root.join("linked-directory")).unwrap();
    let candidate = project_tree_scan(&runner, &git, &project.root);
    assert_eq!(candidate.state, ScanState::Complete);
    assert!(candidate.repositories.is_empty());
}

fn project_tree_scan(runner: &Runner, git: &GitExec, root: &Path) -> treering_core::project_tree::ScanCandidate {
    scan_project(runner, git, root, 3, &Budget::rpc(), &ReadCancellation::new())
}
