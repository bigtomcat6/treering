mod common;

use common::TestRepo;
use treering_core::git::{
    classify_project_root, discover_git, Budget, DiscoveryEnv, GitExec, ReadCancellation, RootKind,
    Runner,
};
use treering_core::project_tree::scan::test_support::{scan_synthetic, SyntheticScan};
use treering_core::project_tree::{scan_project, ScanCandidate};
use treering_core::types::project_tree::{ScanReason, ScanState};
use treering_core::types::{ErrorCode, ObjectFormat};
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{symlink, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

fn git_env() -> (Runner, GitExec) {
    let runner = Runner::new();
    let git = discover_git(&runner, &DiscoveryEnv { path: None, excluded: vec![] }, &Budget::rpc()).unwrap();
    (runner, git)
}

fn scan(runner: &Runner, git: &GitExec, root: &Path, max_depth: u8) -> ScanCandidate {
    scan_project(runner, git, root, max_depth, &Budget::rpc(), &ReadCancellation::new())
}

fn classify(runner: &Runner, git: &GitExec, path: &Path) -> Result<RootKind, treering_core::types::AppError> {
    classify_project_root(runner, git, path, &Budget::rpc(), &ReadCancellation::new())
}

fn init_repo(owner: &TestRepo, relative: &str) -> PathBuf {
    let destination = owner.root.join(relative);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    owner.git(&["init", relative]);
    let canonical = fs::canonicalize(&destination).unwrap();
    assert!(canonical.starts_with(&owner.root));
    assert!(canonical.join(".git").exists(), "fixture init did not create a marker at {relative}");
    canonical
}

fn worktree(main: &TestRepo, owner: &TestRepo, relative: &str) -> PathBuf {
    let destination = owner.root.join(relative);
    fs::create_dir_all(destination.parent().unwrap()).unwrap();
    main.git(&["worktree", "add", "--detach", destination.to_str().unwrap()]);
    fs::canonicalize(destination).unwrap()
}

fn relative_names(candidate: &ScanCandidate) -> Vec<Vec<u8>> {
    let mut names = candidate
        .repositories
        .iter()
        .map(|repo| repo.relative_path.as_os_str().as_bytes().to_vec())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn name(value: &str) -> Vec<u8> { value.as_bytes().to_vec() }

#[test]
fn scan_scope_uses_root_zero() {
    let (runner, git) = git_env();

    let root_repo = TestRepo::new(ObjectFormat::Sha1);
    init_repo(&root_repo, "nested");
    let zero = scan(&runner, &git, &root_repo.root, 0);
    assert_eq!(zero.state, ScanState::Complete);
    assert_eq!(zero.reason, None);
    assert_eq!(relative_names(&zero), vec![name(".")]);
    assert!(zero.repositories[0].project_root);
    assert_eq!(zero.repositories[0].repo.root, root_repo.root);
    assert_eq!(zero.directories, 1, "depth zero must inspect only the root marker");

    let project = TestRepo::empty();
    init_repo(&project, "a/b/repo3");
    init_repo(&project, "a/b/c/repo4");
    let shallow = scan(&runner, &git, &project.root, 0);
    assert_eq!(shallow.state, ScanState::Complete);
    assert!(shallow.repositories.is_empty());

    let depth_three = scan(&runner, &git, &project.root, 3);
    assert_eq!(depth_three.state, ScanState::Complete);
    assert_eq!(relative_names(&depth_three), vec![name("a/b/repo3")]);

    let depth_sixteen = scan(&runner, &git, &project.root, 16);
    assert_eq!(depth_sixteen.state, ScanState::Complete);
    assert_eq!(relative_names(&depth_sixteen), vec![name("a/b/c/repo4"), name("a/b/repo3")]);

    let nested_root = TestRepo::new(ObjectFormat::Sha1);
    init_repo(&nested_root, "nested");
    let nested = scan(&runner, &git, &nested_root.root, 16);
    assert_eq!(nested.state, ScanState::Complete);
    assert_eq!(relative_names(&nested), vec![name("."), name("nested")]);
    assert!(nested.repositories.iter().find(|repo| repo.project_root).is_some());
}

#[test]
fn scan_scope_skips_hidden_and_fixed_names_case_sensitively() {
    let (runner, git) = git_env();
    let project = TestRepo::empty();
    for directory in [".hidden", "node_modules", "target", "dist", "build", "venv"] {
        init_repo(&project, &format!("{directory}/repo"));
    }
    let skipped = scan(&runner, &git, &project.root, 16);
    assert_eq!(skipped.state, ScanState::Complete);
    assert!(skipped.repositories.is_empty(), "a skipped directory produced a leaf: {:?}", relative_names(&skipped));

    let case_project = TestRepo::empty();
    for directory in ["Node_Modules", "TARGET"] {
        init_repo(&case_project, &format!("{directory}/repo"));
    }
    let exact_case = scan(&runner, &git, &case_project.root, 16);
    assert_eq!(relative_names(&exact_case), vec![name("Node_Modules/repo"), name("TARGET/repo")]);
}

#[test]
fn scan_scope_does_not_guess_third_party_exclusions() {
    let (runner, git) = git_env();
    let project = TestRepo::empty();
    for directory in ["third_party", "3rd-party", "vendor", "test"] {
        init_repo(&project, &format!("{directory}/repo"));
    }
    let found = scan(&runner, &git, &project.root, 16);
    assert_eq!(found.state, ScanState::Complete);
    assert_eq!(
        relative_names(&found),
        vec![name("3rd-party/repo"), name("test/repo"), name("third_party/repo"), name("vendor/repo")]
    );
}

#[test]
fn scan_scope_allows_explicit_hidden_and_artifact_roots() {
    let (runner, git) = git_env();
    let container = TestRepo::empty();
    init_repo(&container, ".hidden-root/repo");
    init_repo(&container, "target/repo");
    let hidden_root = scan(&runner, &git, &container.root.join(".hidden-root"), 3);
    assert_eq!(hidden_root.state, ScanState::Complete);
    assert_eq!(relative_names(&hidden_root), vec![name("repo")]);
    let artifact_root = scan(&runner, &git, &container.root.join("target"), 3);
    assert_eq!(artifact_root.state, ScanState::Complete);
    assert_eq!(relative_names(&artifact_root), vec![name("repo")]);
}

#[test]
fn scan_rejects_registered_root_replaced_by_symlink() {
    let (runner, git) = git_env();
    let outside = TestRepo::new(ObjectFormat::Sha1);
    let registered = TestRepo::empty();
    let registered_path = registered.root.clone();
    drop(registered);
    symlink(&outside.root, &registered_path).unwrap();

    let linked = scan(&runner, &git, &registered_path, 3);
    assert_eq!(linked.state, ScanState::Failed);
    assert_eq!(linked.reason, Some(ScanReason::RootUnavailable));
    assert!(linked.repositories.is_empty(), "a replaced registered root was followed to {:?}", relative_names(&linked));
    assert_eq!(linked.directories, 0);

    let direct = classify(&runner, &git, &registered_path);
    assert!(direct.is_err(), "direct classification followed a symlink root: {direct:?}");
    fs::remove_file(&registered_path).unwrap();
}

#[test]
fn scan_scope_rejects_dot_git_root() {
    let (runner, git) = git_env();
    let repo = TestRepo::new(ObjectFormat::Sha1);
    let marker = repo.root.join(".git");
    assert!(matches!(classify(&runner, &git, &marker), Ok(RootKind::Forbidden)));
    let candidate = scan(&runner, &git, &marker, 3);
    assert_eq!(candidate.state, ScanState::Failed);
    assert_eq!(candidate.reason, Some(ScanReason::ForbiddenRoot));
    assert!(candidate.repositories.is_empty());
}

#[test]
fn classify_gitfile_without_false_worktree_exclusion() {
    let (runner, git) = git_env();

    let root_repo = TestRepo::new(ObjectFormat::Sha1);
    match classify(&runner, &git, &root_repo.root).unwrap() {
        RootKind::Repository(repo) => assert_eq!(repo.root, root_repo.root),
        other => panic!("root repository classified as {other:?}"),
    }

    let plain = TestRepo::empty();
    let spy_root = TestRepo::empty();
    let sentinel = spy_root.root.join("plain-marker-spawned");
    let spy = spy_root.executable(
        b"fake-git",
        format!("#!/bin/sh\ntouch \"{}\"\necho 'git version 2.47.1'\n", sentinel.display()).as_bytes(),
    );
    let spy_exec = GitExec { path: spy, version: "2.47.1".into() };
    assert!(matches!(classify(&runner, &spy_exec, &plain.root), Ok(RootKind::Folder)));
    assert!(!sentinel.exists(), "a directory without a marker spawned Git");

    let parent = TestRepo::new(ObjectFormat::Sha1);
    let child = parent.root.join("plain-child");
    fs::create_dir(&child).unwrap();
    assert!(matches!(classify(&runner, &git, &child), Ok(RootKind::Folder)));
    match classify(&runner, &git, &parent.root).unwrap() {
        RootKind::Repository(repo) => assert_eq!(repo.root, parent.root),
        other => panic!("parent repository classified as {other:?}"),
    }

    let main = TestRepo::new(ObjectFormat::Sha1);
    main.write(b"file", b"fixture\n");
    main.commit("one");
    let root_linked_owner = TestRepo::empty();
    let root_linked = worktree(&main, &root_linked_owner, "wt-root");
    assert!(matches!(classify(&runner, &git, &root_linked), Ok(RootKind::Linked)));
    let linked_root_scan = scan(&runner, &git, &root_linked, 3);
    assert_eq!(linked_root_scan.state, ScanState::Failed);
    assert_eq!(linked_root_scan.reason, Some(ScanReason::LinkedWorktree));
    assert!(linked_root_scan.repositories.is_empty());

    let direct_project = TestRepo::empty();
    let direct = worktree(&main, &direct_project, "wt");
    assert!(matches!(classify(&runner, &git, &direct), Ok(RootKind::Linked)));
    let direct_scan = scan(&runner, &git, &direct_project.root, 3);
    assert_eq!(direct_scan.state, ScanState::Complete);
    assert!(direct_scan.repositories.is_empty());
    assert!(direct_scan.pruned.iter().any(|pruned| pruned.path == direct && pruned.reason == ScanReason::LinkedWorktree));

    let nested_project = TestRepo::new(ObjectFormat::Sha1);
    nested_project.write(b"file", b"fixture\n");
    nested_project.commit("one");
    let nested = worktree(&nested_project, &nested_project, "sub/wt");
    init_repo(&nested_project, "sub/other");
    let nested_scan = scan(&runner, &git, &nested_project.root, 16);
    assert_eq!(nested_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&nested_scan), vec![name("."), name("sub/other")]);
    assert!(nested_scan.pruned.iter().any(|pruned| pruned.path == nested && pruned.reason == ScanReason::LinkedWorktree));

    let submodule_parent = TestRepo::new(ObjectFormat::Sha1);
    submodule_parent.write(b"file", b"fixture\n");
    submodule_parent.commit("one");
    let submodule_child = TestRepo::new(ObjectFormat::Sha1);
    submodule_child.write(b"file", b"fixture\n");
    submodule_child.commit("one");
    raw_git(&submodule_parent.root, &["-c", "protocol.file.allow=always", "submodule", "add", submodule_child.root.to_str().unwrap(), "sub"]);
    match classify(&runner, &git, &submodule_parent.root.join("sub")).unwrap() {
        RootKind::Repository(repo) => {
            assert_eq!(repo.root, fs::canonicalize(submodule_parent.root.join("sub")).unwrap());
            assert_eq!(repo.git_dir, repo.common_dir, "an initialized submodule is a main-style repository");
        }
        other => panic!("initialized submodule classified as {other:?}"),
    }
    let submodule_scan = scan(&runner, &git, &submodule_parent.root, 3);
    assert_eq!(submodule_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&submodule_scan), vec![name("."), name("sub")]);

    let deinitialized_parent = TestRepo::new(ObjectFormat::Sha1);
    deinitialized_parent.write(b"file", b"fixture\n");
    deinitialized_parent.commit("one");
    raw_git(&deinitialized_parent.root, &["-c", "protocol.file.allow=always", "submodule", "add", submodule_child.root.to_str().unwrap(), "sub"]);
    deinitialized_parent.git(&["submodule", "deinit", "--force", "--all"]);
    let deinitialized_scan = scan(&runner, &git, &deinitialized_parent.root, 3);
    assert_eq!(deinitialized_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&deinitialized_scan), vec![name(".")]);

    let separate_work = TestRepo::empty();
    let separate_meta = TestRepo::empty();
    let separate_git_dir = separate_meta.root.join("separate");
    raw_git(&separate_work.root, &["init", "--separate-git-dir", separate_git_dir.to_str().unwrap(), "."]);
    match classify(&runner, &git, &separate_work.root).unwrap() {
        RootKind::Repository(repo) => {
            assert_eq!(repo.root, separate_work.root);
            assert_eq!(repo.git_dir, fs::canonicalize(&separate_git_dir).unwrap());
            assert_eq!(repo.common_dir, repo.git_dir);
        }
        other => panic!("separate-git-dir worktree classified as {other:?}"),
    }

    let bare_root = TestRepo::empty();
    bare_root.git(&["init", "--bare", "--initial-branch=main"]);
    assert!(matches!(classify(&runner, &git, &bare_root.root), Ok(RootKind::Bare)));
    let bare_project = TestRepo::empty();
    bare_project.git(&["init", "--bare", "nested-bare"]);
    let bare_nested_scan = scan(&runner, &git, &bare_project.root, 3);
    assert_eq!(bare_nested_scan.state, ScanState::Complete);
    assert!(bare_nested_scan.repositories.is_empty());
    assert!(bare_nested_scan.warnings.iter().any(|warning| warning.code == "treeScanBareRepository"));
    assert!(bare_nested_scan.pruned.iter().any(|pruned| pruned.path == bare_project.root.join("nested-bare")));

    let broken_main = TestRepo::new(ObjectFormat::Sha1);
    broken_main.write(b"file", b"fixture\n");
    broken_main.commit("one");
    let broken_project = TestRepo::empty();
    let broken = worktree(&broken_main, &broken_project, "wt");
    let git_file = fs::read(broken.join(".git")).unwrap();
    let target = git_file.strip_prefix(b"gitdir: ").unwrap();
    let target = target.strip_suffix(b"\n").unwrap_or(target);
    let admin = PathBuf::from(OsString::from_vec(target.to_vec()));
    assert!(admin.starts_with(&broken_main.root));
    fs::write(admin.join("gitdir"), format!("{}\n", broken_project.root.join("wrong").display())).unwrap();
    assert!(classify(&runner, &git, &broken).is_err(), "broken reverse gitdir evidence was accepted");
    let broken_scan = scan(&runner, &git, &broken_project.root, 3);
    assert_eq!(broken_scan.state, ScanState::Partial);
    assert_eq!(broken_scan.reason, Some(ScanReason::InvalidMetadata));
    assert!(broken_scan.repositories.is_empty());
}

fn raw_git(cwd: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(common::git_binary());
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") { command.env_remove(key); }
    }
    command
        .current_dir(cwd)
        .args(args)
        .env("HOME", cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C");
    let output = command.output().unwrap();
    assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    output
}

#[test]
fn scan_limits_before_allocation() {
    let exact_directories = SyntheticScan { dirs: 19_999, max_depth: 1, ..Default::default() };
    let (exact, _) = scan_synthetic(exact_directories);
    assert_eq!(exact.state, ScanState::Complete);
    assert_eq!(exact.directories, 20_000);

    let over_directories = SyntheticScan { dirs: 20_000, max_depth: 1, ..Default::default() };
    let (over, _) = scan_synthetic(over_directories);
    assert_eq!(over.state, ScanState::Partial);
    assert_eq!(over.reason, Some(ScanReason::DirectoryLimit));
    assert!(over.repositories.is_empty());
    assert!(over.directories <= 20_001);

    let huge_directory = SyntheticScan { files: 1_000_000, max_depth: 1, ..Default::default() };
    let (entries, generated) = scan_synthetic(huge_directory);
    assert_eq!(entries.state, ScanState::Partial);
    assert_eq!(entries.reason, Some(ScanReason::EntryLimit));
    assert!(entries.repositories.is_empty());
    assert!(entries.entries <= 100_001);
    assert_eq!(generated, 100_001, "the enumerator must stop at the first entry over the limit, not collect the directory");

    let exact_repositories = SyntheticScan { repos: 1_000, max_depth: 1, ..Default::default() };
    let (repos, _) = scan_synthetic(exact_repositories);
    assert_eq!(repos.state, ScanState::Complete);
    assert_eq!(repos.repositories.len(), 1_000);

    let over_repositories = SyntheticScan { repos: 1_001, max_depth: 1, ..Default::default() };
    let (repos, _) = scan_synthetic(over_repositories);
    assert_eq!(repos.state, ScanState::Partial);
    assert_eq!(repos.reason, Some(ScanReason::RepositoryLimit));
    assert!(repos.repositories.is_empty());

    let long_paths = SyntheticScan { dirs: 6_000, name_bytes: 2_048, max_depth: 1, ..Default::default() };
    let (paths, generated) = scan_synthetic(long_paths);
    assert_eq!(paths.state, ScanState::Partial);
    assert_eq!(paths.reason, Some(ScanReason::ByteLimit));
    assert!(paths.repositories.is_empty());
    assert!(paths.path_bytes <= 8 * 1024 * 1024, "path bytes exceeded the shared temporary buffer");
    assert!(generated < 6_000, "long paths were collected before the byte limit");

    let retained_pruned = SyntheticScan { linked: 19_000, name_bytes: 512, max_depth: 2, ..Default::default() };
    let (retained, generated) = scan_synthetic(retained_pruned);
    assert_eq!(retained.state, ScanState::Partial);
    assert_eq!(retained.reason, Some(ScanReason::ByteLimit));
    assert!(retained.repositories.is_empty());
    assert!(!retained.pruned.is_empty(), "confirmed pruning evidence must survive the byte limit");
    let retained_bytes = retained.pruned.iter().map(|pruned| pruned.path.as_os_str().as_bytes().len() as u64).sum::<u64>();
    assert!(retained_bytes <= 8 * 1024 * 1024, "retained pruned paths escaped the shared path budget");
    assert!(retained.path_bytes <= 8 * 1024 * 1024, "reported path bytes exceeded the shared path budget");
    assert!(retained.path_bytes >= retained_bytes, "path_bytes did not report retained pruned occupancy");
    assert!(generated < 19_100, "linked entries were collected before the path budget");

    let huge_candidates = SyntheticScan {
        repos: 1_000,
        repo_identity_bytes: 10_000,
        max_depth: 1,
        ..Default::default()
    };
    let (candidates, _generated) = scan_synthetic(huge_candidates);
    assert_eq!(candidates.state, ScanState::Partial);
    assert_eq!(candidates.reason, Some(ScanReason::ByteLimit));
    assert!(candidates.repositories.is_empty());
    assert!(candidates.candidate_bytes <= 16 * 1024 * 1024, "candidate bytes exceeded its independent limit");
    assert!(candidates.directories < 1_000, "candidate metadata was collected before the byte limit");

    let expired = SyntheticScan { files: 10, expired_at_start: true, max_depth: 1, ..Default::default() };
    let (expired, generated) = scan_synthetic(expired);
    assert_eq!(expired.state, ScanState::Partial);
    assert_eq!(expired.reason, Some(ScanReason::TimeLimit));
    assert_eq!(expired.directories, 0);
    assert_eq!(expired.entries, 0);
    assert_eq!(generated, 0, "an expired admission budget must stop before enumeration");

    let mid_scan = SyntheticScan { dirs: 100, expire_after: Some(5), max_depth: 1, ..Default::default() };
    let (mid_scan, generated) = scan_synthetic(mid_scan);
    assert_eq!(mid_scan.state, ScanState::Partial);
    assert_eq!(mid_scan.reason, Some(ScanReason::TimeLimit));
    assert!(mid_scan.directories > 0);
    assert!(generated < 100);

    let raw_name = SyntheticScan { repos: 1, raw_names: true, max_depth: 1, ..Default::default() };
    let (raw_name, _) = scan_synthetic(raw_name);
    assert_eq!(raw_name.state, ScanState::Complete);
    assert_eq!(raw_name.repositories[0].relative_path.as_os_str().as_bytes(), b"repo-\xff");
}

#[test]
fn scan_permission_and_bad_markers_are_partial() {
    let (runner, git) = git_env();
    let project = TestRepo::empty();
    let denied = project.root.join("denied");
    fs::create_dir(&denied).unwrap();
    fs::write(denied.join(".git"), b"gitdir: missing\n").unwrap();
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o644));
        }
    }
    let restore = Restore(denied.join(".git"));
    fs::set_permissions(denied.join(".git"), fs::Permissions::from_mode(0o000)).unwrap();
    let candidate = scan(&runner, &git, &project.root, 3);
    assert_eq!(candidate.state, ScanState::Partial);
    assert_eq!(candidate.reason, Some(ScanReason::PermissionDenied));
    assert!(candidate.repositories.is_empty());
    drop(restore);
}

#[test]
fn incomplete_bare_markers_are_plain_folders() {
    let (runner, git) = git_env();

    let head_directory = TestRepo::empty();
    init_repo(&head_directory, "HEAD/repo");
    let head_directory_scan = scan(&runner, &git, &head_directory.root, 3);
    assert_eq!(head_directory_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&head_directory_scan), vec![name("HEAD/repo")]);

    let refs_file = TestRepo::empty();
    fs::write(refs_file.root.join("refs"), b"not-a-directory").unwrap();
    init_repo(&refs_file, "repo");
    let refs_file_scan = scan(&runner, &git, &refs_file.root, 3);
    assert_eq!(refs_file_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&refs_file_scan), vec![name("repo")]);

    let head_file = TestRepo::empty();
    fs::write(head_file.root.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    init_repo(&head_file, "repo");
    let head_file_scan = scan(&runner, &git, &head_file.root, 3);
    assert_eq!(head_file_scan.state, ScanState::Complete);
    assert_eq!(relative_names(&head_file_scan), vec![name("repo")]);
}

#[test]
fn bare_ancestor_cannot_confirm_candidate_identity() {
    let (runner, git) = git_env();
    let ancestor = TestRepo::empty();
    ancestor.git(&["init", "--bare", "--initial-branch=main"]);
    let child = ancestor.root.join("ordinary-project/child");
    fs::create_dir_all(child.join("objects")).unwrap();
    fs::write(child.join("HEAD"), b"ref: refs/heads/main\n").unwrap();
    let nested = child.join("nested-repo");
    fs::create_dir_all(&nested).unwrap();
    raw_git(&nested, &["init", "."]);
    assert!(nested.join(".git").exists());

    let direct = classify(&runner, &git, &child);
    assert!(
        matches!(direct, Err(ref error) if error.code == ErrorCode::ParseError),
        "an ancestor bare repository confirmed a mismatched candidate: {direct:?}"
    );

    let ordinary = ancestor.root.join("ordinary-project");
    let candidate = scan(&runner, &git, &ordinary, 3);
    assert_eq!(candidate.state, ScanState::Partial);
    assert_eq!(candidate.reason, Some(ScanReason::InvalidMetadata));
    assert!(candidate.repositories.is_empty());
    assert!(candidate.pruned.iter().all(|pruned| pruned.path != child), "an ancestor bare repository was pruned as the candidate");
}

#[test]
fn scan_budget_counts_are_real() {
    let (runner, git) = git_env();
    let project = TestRepo::empty();
    init_repo(&project, "a/repo");
    project.write(b"a/file", b"x");
    let candidate = scan(&runner, &git, &project.root, 3);
    assert_eq!(candidate.state, ScanState::Complete);
    assert!(candidate.directories >= 2);
    assert!(candidate.entries >= 2);
    assert!(candidate.path_bytes > 0);
    assert!(candidate.candidate_bytes > 0);
}
