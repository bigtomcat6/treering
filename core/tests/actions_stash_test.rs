mod common;
use common::{git_binary, ActionFixture, TestRepo, TestService};
use treering_core::{
    exec::UserEnv,
    git::{DiscoveryEnv, Runner},
    types::*,
};
use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::Path};

fn read(t: &TestRepo, path: &[u8]) -> Vec<u8> {
    std::fs::read(t.root.join(OsString::from_vec(path.to_vec()))).unwrap()
}

fn details(f: &ActionFixture, query_id: &str, target: ChangeTarget) -> ChangeDetailsResult {
    f.service.get_change_details(ChangeDetailsRequest {
        request_id: "d".into(), repo_id: f.repo.repo_id.clone(), query_id: query_id.into(), target,
    }).unwrap()
}

fn find_file<'a>(details: &'a ChangeDetailsResult, path: &str) -> &'a ChangeFile {
    details.files.iter().find(|file|
        file.to.as_ref().is_some_and(|side| side.display_path == path)
            || file.from.as_ref().is_some_and(|side| side.display_path == path)
    ).unwrap_or_else(|| panic!("missing change file {path}: {:?}", details.files.iter().map(|f| (&f.status, f.from.as_ref().map(|s| &s.display_path), f.to.as_ref().map(|s| &s.display_path))).collect::<Vec<_>>()))
}

fn stash_count(t: &TestRepo) -> usize {
    t.git(&["stash", "list", "--format=%H"]).lines().filter(|line| !line.is_empty()).count()
}

fn has_arg(argv: &[OsString], expected: &str) -> bool {
    argv.iter().any(|arg| arg.to_str() == Some(expected))
}

fn assert_clean(t: &TestRepo) {
    assert_eq!(t.git(&["status", "--porcelain"]), "", "index and worktree must be clean");
    assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 0, "index must match HEAD");
    assert_eq!(t.try_git(&["diff", "--quiet"]).0, 0, "worktree must match the index");
}

/// Reads NUL-delimited `BEGIN`/argv records written by `open_recording`.
fn recorded_argvs(log: &Path) -> Vec<Vec<OsString>> {
    let bytes = std::fs::read(log).unwrap_or_default();
    let mut tokens = bytes.split(|byte| *byte == 0).collect::<Vec<_>>();
    if bytes.last() == Some(&0) { tokens.pop(); }
    let mut argvs = Vec::new();
    let mut current: Option<Vec<OsString>> = None;
    for token in tokens {
        if token == b"BEGIN" {
            if let Some(argv) = current.take() { argvs.push(argv); }
            current = Some(Vec::new());
        } else {
            current.as_mut().expect("argv record must start with BEGIN").push(OsString::from_vec(token.to_vec()));
        }
    }
    if let Some(argv) = current.take() { argvs.push(argv); }
    argvs
}

fn stash_push_argvs(log: &Path) -> Vec<Vec<OsString>> {
    recorded_argvs(log).into_iter()
        .filter(|argv| argv.windows(2).any(|pair| pair[0].to_str() == Some("stash") && pair[1].to_str() == Some("push")))
        .collect()
}

/// A real Git wrapper that records each invocation's exact argv (NUL-delimited,
/// so newlines and option-looking bytes stay byte-for-byte) before delegating.
fn open_recording(t: &TestRepo, control: &TestRepo, log: &Path) -> ActionFixture {
    let script = format!(
        "#!/bin/sh\nprintf 'BEGIN\\0' >> '{}'\nfor arg in \"$@\"; do printf '%s\\0' \"$arg\" >> '{}'; done\nexec '{}' \"$@\"\n",
        log.display(), log.display(), git_binary().display()
    );
    let wrapper = control.executable(b"bin/git", script.as_bytes());
    let bin = wrapper.parent().unwrap().to_owned();
    let home = TestRepo::empty();
    let global_config = home.root.join("gitconfig");
    std::fs::write(&global_config, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(
        Runner::new(),
        DiscoveryEnv {
            path: Some(bin.into_os_string()),
            excluded: vec!["/opt/homebrew/bin".into(), "/usr/local/bin".into(), "/usr/bin".into(), "/bin".into(), "/usr/sbin".into(), "/sbin".into()],
        },
    );
    service.set_user_env(UserEnv::for_test(&home.root, &global_config, &wrapper));
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    let history = service.history(LoadHistoryRequest::Initial {
        request_id: "history".into(), repo_id: repo.repo_id.clone(), filter_ref_id: None, show_remote_branches: true,
    }).unwrap();
    let mut f = ActionFixture { service, repo, history, home, global_config, graph: None };
    f.refresh_graph();
    f
}

#[test]
fn stash_push_variants() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked", b"one\n");
    t.commit("base");
    let control = TestRepo::empty();
    let log = control.root.join("git-args.log");
    let f = open_recording(&t, &control, &log);
    t.write(b"tracked", b"two\n");
    let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps.len(), 1);
    assert_eq!(result.steps[0].step, StepKind::Stash);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    let pushed = stash_push_argvs(&log);
    assert_eq!(pushed.len(), 1);
    assert!(!pushed[0].iter().any(|arg| arg.to_str().is_some_and(|arg| arg.starts_with("--message"))), "empty message must not be passed to Git: {:?}", pushed[0]);
    assert!(!has_arg(&pushed[0], "--literal-pathspecs"), "stash push must not use literal pathspecs: {:?}", pushed[0]);
    assert!(!has_arg(&pushed[0], "--"), "stash push must not add a pathspec separator: {:?}", pushed[0]);
    assert!(!has_arg(&pushed[0], "."), "stash push must not add a pathspec: {:?}", pushed[0]);
    assert!(t.git(&["log", "-1", "--format=%s", "refs/stash@{0}"]).starts_with("WIP on"));
    t.write(b"loose", b"new\n");
    let result = f.run_on_graph(Action::StashPush { message: "with untracked".into(), include_untracked: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    let log_text = std::fs::read_to_string(&log).unwrap();
    assert!(!t.root.join("loose").exists(), "includeUntracked must remove the untracked file; status={:?} stashes={:?} log={}", t.git(&["status", "--porcelain"]), t.git(&["stash", "list", "--format=%s"]), log_text);
    assert_eq!(t.git(&["show", "refs/stash@{0}^3:loose"]), "new");
    assert!(t.git(&["log", "-1", "--format=%s", "refs/stash@{0}"]).ends_with(": with untracked"));
    let pushed = stash_push_argvs(&log);
    assert_eq!(pushed.len(), 2, "{pushed:?}");
    assert!(has_arg(&pushed[1], "--message=with untracked"), "{:?}", pushed[1]);
    assert!(has_arg(&pushed[1], "--include-untracked"), "{:?}", pushed[1]);
    assert!(!has_arg(&pushed[1], "--literal-pathspecs"), "{:?}", pushed[1]);
    let nul = f.run_on_graph(Action::StashPush { message: "a\0b".into(), include_untracked: false }).unwrap_err();
    assert_eq!(nul.code, ErrorCode::InvalidRequest);
    let long = f.run_on_graph(Action::StashPush { message: "x".repeat(65_537), include_untracked: false }).unwrap_err();
    assert_eq!(long.code, ErrorCode::InvalidRequest);
    assert_eq!(stash_count(&t), 2, "rejected messages must not create or drop a stash");
    assert_eq!(stash_push_argvs(&log).len(), 2, "rejected messages must not reach Git");
}

#[test]
fn stash_push_staged_modification_reverted_in_worktree() {
    // `MM`: the index has a change but the worktree equals HEAD. Native
    // `stash push` saves the index change; a `-- .` pathspec rejects it.
    for include_untracked in [false, true] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"base\n");
        t.commit("base");
        t.write(b"a", b"staged\n");
        t.git(&["add", "a"]);
        t.write(b"a", b"base\n");
        assert_eq!(t.git(&["status", "--porcelain"]), "MM a", "include={include_untracked}");
        let f = ActionFixture::open_graph(&t);
        let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded, "include={include_untracked} steps={:?}", result.steps);
        assert!(result.refresh);
        assert_eq!(result.steps.len(), 1);
        assert_eq!(result.steps[0].step, StepKind::Stash);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded, "include={include_untracked} message={:?}", result.steps[0].message);
        assert_eq!(stash_count(&t), 1, "include={include_untracked}");
        assert_eq!(t.git(&["show", "refs/stash@{0}:a"]), "base", "worktree tree of the stash");
        assert_eq!(t.git(&["show", "refs/stash@{0}^2:a"]), "staged", "index tree of the stash");
        assert_clean(&t);
        assert_eq!(read(&t, b"a"), b"base\n");
    }
}

#[test]
fn stash_push_staged_add_removed_from_worktree() {
    // `AD`: a staged addition whose worktree file was removed. Native stash
    // saves it and cleans the index; a `-- .` pathspec has nothing to match.
    for include_untracked in [false, true] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"base\n");
        t.commit("base");
        t.write(b"new", b"added\n");
        t.git(&["add", "new"]);
        std::fs::remove_file(t.root.join("new")).unwrap();
        assert_eq!(t.git(&["status", "--porcelain"]), "AD new", "include={include_untracked}");
        let f = ActionFixture::open_graph(&t);
        let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded, "include={include_untracked} steps={:?}", result.steps);
        assert!(result.refresh);
        assert_eq!(result.steps[0].step, StepKind::Stash);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded, "include={include_untracked} message={:?}", result.steps[0].message);
        assert_eq!(stash_count(&t), 1, "include={include_untracked}");
        assert_eq!(t.git(&["show", "refs/stash@{0}:new"]), "added");
        assert_eq!(t.git(&["show", "refs/stash@{0}^2:new"]), "added");
        assert_clean(&t);
        assert!(!t.root.join("new").exists(), "the staged addition stays in the stash, not the worktree");
    }
}

#[test]
fn stash_push_staged_delete_recreated_as_untracked() {
    // `D  a` plus `?? a`: the only worktree entry is untracked while the index
    // holds a deletion. Native stash push succeeds; literal `-- .` fails.
    for include_untracked in [false, true] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"base\n");
        t.commit("base");
        t.git(&["rm", "a"]);
        t.write(b"a", b"base\n");
        assert_eq!(t.git(&["status", "--porcelain"]), "D  a\n?? a", "include={include_untracked}");
        let f = ActionFixture::open_graph(&t);
        let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded, "include={include_untracked} steps={:?}", result.steps);
        assert!(result.refresh);
        assert_eq!(result.steps[0].step, StepKind::Stash);
        assert_eq!(result.steps[0].status, StepStatus::Succeeded, "include={include_untracked} message={:?}", result.steps[0].message);
        assert_eq!(stash_count(&t), 1, "include={include_untracked}");
        assert_ne!(t.try_git(&["cat-file", "-e", "refs/stash@{0}^2:a"]).0, 0, "the index parent must record the staged deletion");
        assert_eq!(t.git(&["show", "refs/stash@{0}:a"]), "base");
        assert_clean(&t);
        assert_eq!(read(&t, b"a"), b"base\n");
    }
}

#[test]
fn stash_push_untracked_and_ignored_files() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitignore", b"ignored.txt\nignored-dir/\n");
    t.commit("ignore");
    let f = ActionFixture::open_graph(&t);
    t.write(b"loose", b"u\n");
    t.write(b"ignored.txt", b"i\n");
    t.write(b"ignored-dir/keep", b"j\n");
    let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(result.steps[0].status, StepStatus::Succeeded);
    assert_eq!(stash_count(&t), 0, "untracked-only changes are not stashed without includeUntracked");
    assert!(t.root.join("loose").exists());
    assert!(t.root.join("ignored.txt").exists());
    assert!(t.root.join("ignored-dir/keep").exists());
    assert_eq!(t.git(&["status", "--porcelain"]), "?? loose");
    let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(stash_count(&t), 1);
    assert!(!t.root.join("loose").exists(), "includeUntracked must remove the untracked file");
    assert_eq!(t.git(&["show", "refs/stash@{0}^3:loose"]), "u");
    assert!(t.root.join("ignored.txt").exists(), "ignored files must not be stashed");
    assert!(t.root.join("ignored-dir/keep").exists(), "ignored directories must not be stashed");
    assert_eq!(t.git(&["status", "--porcelain"]), "");
}

#[test]
fn stash_push_special_tracked_and_untracked_paths() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    for path in [b"*.txt".as_slice(), b"-x", b"sp ace"] { t.write(path, b"base\n"); }
    t.commit("base");
    let f = ActionFixture::open_graph(&t);
    for path in [b"*.txt".as_slice(), b"-x", b"sp ace"] { t.write(path, b"changed\n"); }
    let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(stash_count(&t), 1);
    assert_eq!(t.git(&["ls-tree", "-r", "--name-only", "refs/stash@{0}"]), "*.txt\n-x\nsp ace");
    assert_clean(&t);
    for path in [b"*.txt".as_slice(), b"-x", b"sp ace"] { t.write(path, b"changed\n"); }
    t.write(b"untracked *.txt", b"u\n");
    let result = f.run_on_graph(Action::StashPush { message: String::new(), include_untracked: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(stash_count(&t), 2);
    assert!(!t.root.join("untracked *.txt").exists());
    assert_eq!(t.git(&["show", "refs/stash@{0}^3:untracked *.txt"]), "u");
    assert_clean(&t);
}

#[test]
fn stash_push_no_changes_and_unborn_repository() {
    // A clean repository is a successful native no-op: no stash is created.
    for include_untracked in [false, true] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"base\n");
        t.commit("base");
        let f = ActionFixture::open(&t);
        let result = f.run(Action::StashPush { message: String::new(), include_untracked }).unwrap();
        assert_eq!(result.status, ActionStatus::Succeeded, "include={include_untracked} steps={:?}", result.steps);
        assert!(result.refresh, "a started Git process is a refresh reason");
        assert_eq!(result.steps[0].status, StepStatus::Succeeded);
        assert_eq!(stash_count(&t), 0);
        assert_clean(&t);
    }
    // An unborn HEAD has no tree to stash against; native Git fails and the
    // action must surface that failure without pretending a stash exists.
    for include_untracked in [false, true] {
        let t = TestRepo::new(ObjectFormat::Sha1);
        let f = ActionFixture::open(&t);
        let result = f.run(Action::StashPush { message: String::new(), include_untracked }).unwrap();
        assert_eq!(result.status, ActionStatus::Failed, "include={include_untracked} steps={:?}", result.steps);
        assert!(result.refresh);
        assert_eq!(result.steps[0].step, StepKind::Stash);
        assert_eq!(result.steps[0].status, StepStatus::Failed);
        assert!(result.steps[0].message.as_deref().unwrap_or("").contains("initial commit"), "{:?}", result.steps[0].message);
        assert_eq!(stash_count(&t), 0);
        assert_eq!(t.git(&["status", "--porcelain"]), "");
    }
}

#[test]
fn stash_push_message_is_one_literal_option() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    let control = TestRepo::empty();
    let log = control.root.join("git-args.log");
    let f = open_recording(&t, &control, &log);
    t.write(b"a", b"dirty\n");
    let message = "-message\nline two $(touch owned) ; `echo x` 'q' \"d\" --include-untracked";
    let result = f.run_on_graph(Action::StashPush { message: message.into(), include_untracked: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(stash_count(&t), 1);
    let pushed = stash_push_argvs(&log);
    assert_eq!(pushed.len(), 1);
    let argv = &pushed[0];
    assert_eq!(argv[0].to_str(), Some("--no-pager"));
    assert!(!has_arg(argv, "--literal-pathspecs"), "{argv:?}");
    assert!(!has_arg(argv, "--"), "{argv:?}");
    assert!(!has_arg(argv, "--include-untracked"), "{argv:?}");
    let messages = argv.iter().filter(|arg| arg.to_str().is_some_and(|arg| arg.starts_with("--message="))).collect::<Vec<_>>();
    assert_eq!(messages.len(), 1, "{argv:?}");
    assert_eq!(messages[0], &OsString::from(format!("--message={message}")));
    assert_eq!(t.git(&["log", "-1", "--format=%B", "refs/stash@{0}"]), format!("On master: {message}"));
    assert!(!t.root.join("owned").exists(), "message bytes must never run as shell");
    assert_clean(&t);
}

#[test]
fn stash_apply_and_pop_with_index() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    t.write(b"a", b"two\n");
    t.git(&["add", "a"]);
    t.git(&["stash", "push", "-m", "staged"]);
    let f = ActionFixture::open_graph(&t);
    let stash = f.stash_id(0);
    let result = f.run_on_graph(Action::StashApply { stash_id: stash.clone(), reinstate_index: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::StashApply);
    assert_eq!(t.git(&["status", "--porcelain"]), "M  a");
    assert_eq!(read(&t, b"a"), b"two\n");
    assert_eq!(stash_count(&t), 1, "apply keeps the stash");
    t.git(&["reset", "--hard", "HEAD"]);
    let result = f.run_on_graph(Action::StashPop { stash_id: stash, reinstate_index: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::StashPop);
    assert_eq!(t.git(&["status", "--porcelain"]), "M  a");
    assert_eq!(read(&t, b"a"), b"two\n");
    assert_eq!(stash_count(&t), 0, "pop drops the stash");
}

#[test]
fn stash_drop_and_branch() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"first\n");
    t.git(&["stash", "push", "-m", "first"]);
    let first = t.oid("refs/stash@{0}");
    t.write(b"a", b"second\n");
    t.git(&["stash", "push", "-m", "second"]);
    let second = t.oid("refs/stash@{0}");
    assert_ne!(first, second);
    let f = ActionFixture::open_graph(&t);
    let older = f.stash_id(1);
    let result = f.run_on_graph(Action::StashDrop { stash_id: older }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::StashDrop);
    assert_eq!(t.git(&["stash", "list", "--format=%H"]), second);
    let stash = f.stash_id(0);
    let rejected = f.run_on_graph(Action::StashBranch { stash_id: stash.clone(), branch_name: "bad name".into() }).unwrap_err();
    assert_eq!(rejected.code, ErrorCode::InvalidName);
    assert_eq!(stash_count(&t), 1, "a rejected branch name must keep the stash");
    let result = f.run_on_graph(Action::StashBranch { stash_id: stash, branch_name: "from-stash".into() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::StashBranch);
    assert_eq!(t.git(&["symbolic-ref", "HEAD"]), "refs/heads/from-stash");
    assert_eq!(read(&t, b"a"), b"second\n");
    assert_eq!(stash_count(&t), 0, "stash branch drops the stash");
}

#[test]
fn stash_selector_shift_is_repository_changed() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"first\n");
    t.git(&["stash", "push", "-m", "first"]);
    let stale_oid = t.oid("refs/stash@{0}");
    let f = ActionFixture::open_graph(&t);
    let stale = f.stash_id(0);
    t.write(b"a", b"second\n");
    t.git(&["stash", "push", "-m", "outside"]);
    let e = f.run_on_graph(Action::StashDrop { stash_id: stale }).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged);
    assert_eq!(stash_count(&t), 2, "both stashes must survive the rejected drop");
    assert_eq!(t.oid("refs/stash@{1}"), stale_oid);
    t.git(&["stash", "drop", "refs/stash@{0}"]);
    t.git(&["stash", "drop", "refs/stash@{0}"]);
    assert_eq!(stash_count(&t), 0);
    let e = f.run_on_graph(Action::StashDrop { stash_id: f.stash_id(0) }).unwrap_err();
    assert_eq!(e.code, ErrorCode::RepositoryChanged, "an out-of-range selector must be RepositoryChanged");
}

#[test]
fn reset_uncommitted_modes() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("base");
    let f = ActionFixture::open_graph(&t);
    t.write(b"a", b"staged\n");
    t.git(&["add", "a"]);
    let result = f.run_on_graph(Action::ResetUncommitted { mode: UncommittedResetMode::Mixed }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::Reset);
    assert_eq!(t.git(&["status", "--porcelain"]), " M a");
    assert_eq!(t.try_git(&["diff", "--cached", "--quiet"]).0, 0, "mixed must clear the index");
    assert_eq!(read(&t, b"a"), b"staged\n", "mixed keeps the worktree change");
    t.write(b"a", b"hard\n");
    t.git(&["add", "a"]);
    let result = f.run_on_graph(Action::ResetUncommitted { mode: UncommittedResetMode::Hard }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(t.git(&["status", "--porcelain"]), "");
    assert_eq!(read(&t, b"a"), b"one\n");
    t.git(&["switch", "--orphan", "empty"]);
    let e = f.run_on_graph(Action::ResetUncommitted { mode: UncommittedResetMode::Mixed }).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
}

#[test]
fn clean_untracked() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitignore", b"ignored.txt\nignored-dir/\n");
    t.commit("ignore");
    let f = ActionFixture::open_graph(&t);
    t.write(b"loose", b"x\n");
    t.write(b"dir/nested", b"y\n");
    t.write(b"ignored.txt", b"i\n");
    t.write(b"ignored-dir/keep", b"j\n");
    let result = f.run_on_graph(Action::CleanUntracked { directories: false }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::Clean);
    assert!(!t.root.join("loose").exists());
    assert!(t.root.join("dir/nested").exists(), "without -d Git does not descend into untracked directories");
    assert!(t.root.join("dir").exists(), "the untracked directory itself needs directories=true");
    assert!(t.root.join("ignored.txt").exists(), "ignored files must not be cleaned");
    assert!(t.root.join("ignored-dir/keep").exists(), "ignored directories must not be cleaned");
    t.write(b"dir2/nested", b"z\n");
    let result = f.run_on_graph(Action::CleanUntracked { directories: true }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(!t.root.join("dir2").exists(), "directories=true removes the directory");
    assert!(!t.root.join("dir").exists(), "directories=true removes an existing untracked directory");
    assert!(t.root.join("ignored.txt").exists());
    assert!(t.root.join("ignored-dir/keep").exists());
}

#[test]
fn reset_file_to_revision_sources() {
    // A modified file in a commit detail restores that commit's content.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"m", b"one\n");
    t.commit("base");
    t.write(b"m", b"two\n");
    let target = t.commit("change");
    let f = ActionFixture::open_graph(&t);
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Commit { oid: target });
    let file = find_file(&changes, "m");
    assert_eq!(file.status, ChangeFileStatus::M);
    t.write(b"m", b"dirty\n");
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert!(result.refresh);
    assert_eq!(result.steps[0].step, StepKind::ResetFile);
    assert_eq!(read(&t, b"m"), b"two\n");

    // A renamed file is restored through its right-hand path.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"old", b"same content\n");
    t.commit("base");
    t.git(&["mv", "old", "new"]);
    let target = t.commit("rename");
    let f = ActionFixture::open_graph(&t);
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Commit { oid: target });
    let file = find_file(&changes, "new");
    assert_eq!(file.status, ChangeFileStatus::R);
    t.write(b"new", b"dirty\n");
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(read(&t, b"new"), b"same content\n");
    assert!(!t.root.join("old").exists(), "the left-hand rename path must not be recreated");

    // A stash's untracked file is restored from its untracked commit.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"base", b"base\n");
    t.commit("base");
    t.write(b"loose", b"untracked\n");
    t.git(&["stash", "push", "--include-untracked", "-m", "u"]);
    let f = ActionFixture::open_graph(&t);
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Stash { stash_id: f.stash_id(0) });
    let file = find_file(&changes, "loose");
    assert_eq!(file.status, ChangeFileStatus::U);
    assert!(!t.root.join("loose").exists());
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(read(&t, b"loose"), b"untracked\n");

    // A deleted file cannot be reset to a revision.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"d", b"bye\n");
    t.commit("base");
    t.git(&["rm", "d"]);
    let target = t.commit("delete");
    let f = ActionFixture::open_graph(&t);
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Commit { oid: target });
    let file = find_file(&changes, "d");
    assert_eq!(file.status, ChangeFileStatus::D);
    let e = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() }).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
    assert!(!t.root.join("d").exists());

    // An uncommitted target is rejected even when the file itself is present.
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"u", b"base\n");
    t.commit("base");
    let f = ActionFixture::open_graph(&t);
    t.write(b"u", b"dirty\n");
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Uncommitted);
    let file = find_file(&changes, "u");
    let e = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() }).unwrap_err();
    assert_eq!(e.code, ErrorCode::InvalidRequest);
    assert_eq!(read(&t, b"u"), b"dirty\n");
}

#[test]
fn reset_file_literal_pathspec() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    for path in [b"*.txt".as_slice(), b"a.txt", b"-x"] { t.write(path, b"base\n"); }
    t.commit("base");
    for path in [b"*.txt".as_slice(), b"a.txt", b"-x"] { t.write(path, b"committed\n"); }
    let target = t.commit("change");
    let control = TestRepo::empty();
    let log = control.root.join("git-args.log");
    let f = open_recording(&t, &control, &log);
    for path in [b"*.txt".as_slice(), b"a.txt", b"-x"] { t.write(path, b"dirty\n"); }
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Commit { oid: target });
    let star = find_file(&changes, "*.txt");
    let plain = find_file(&changes, "a.txt");
    let dash = find_file(&changes, "-x");
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: star.file_id.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(read(&t, b"*.txt"), b"committed\n");
    assert_eq!(read(&t, b"a.txt"), b"dirty\n", "a literal '*.txt' pathspec must not match a.txt");
    assert_eq!(read(&t, b"-x"), b"dirty\n");
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: dash.file_id.clone() }).unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded);
    assert_eq!(read(&t, b"-x"), b"committed\n");
    assert_eq!(read(&t, b"a.txt"), b"dirty\n");
    assert_eq!(read(&t, b"*.txt"), b"committed\n");
    assert_eq!(plain.status, ChangeFileStatus::M);
    let checkouts = recorded_argvs(&log).into_iter().filter(|argv| has_arg(argv, "restore")).collect::<Vec<_>>();
    assert_eq!(checkouts.len(), 2, "reset_file must run one restore per action: {checkouts:?}");
    for argv in &checkouts {
        assert_eq!(argv[0].to_str(), Some("--no-pager"), "{argv:?}");
        assert_eq!(argv[1].to_str(), Some("--literal-pathspecs"), "reset_file must keep literal pathspecs: {argv:?}");
        assert!(has_arg(argv, "--worktree"), "reset_file must be worktree-only: {argv:?}");
        assert!(!has_arg(argv, "--index") && !has_arg(argv, "--staged"), "reset_file must never restore the index: {argv:?}");
        assert!(has_arg(argv, "--"), "reset_file must separate the pathspec: {argv:?}");
    }
}

#[test]
fn stash_fields_on_history_query_rejected() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"dirty\n");
    let f = ActionFixture::open(&t);
    for action in [
        Action::StashApply { stash_id: "stash_1".into(), reinstate_index: false },
        Action::StashPop { stash_id: "stash_1".into(), reinstate_index: false },
        Action::StashDrop { stash_id: "stash_1".into() },
        Action::StashBranch { stash_id: "stash_1".into(), branch_name: "from-stash".into() },
        Action::ResetFileToRevision { details_id: "details2_1".into(), file_id: "file2_1".into() },
    ] {
        let e = f.run(action).unwrap_err();
        assert_eq!(e.code, ErrorCode::InvalidRequest, "{e:?}");
    }
}

#[test]
fn graph_query_supports_sp1_actions() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"one\n");
    t.commit("one");
    t.git(&["branch", "feature"]);
    t.write(b"a", b"two\n");
    let tip = t.commit("two");
    let f = ActionFixture::open_graph(&t);
    let graph = f.graph.as_ref().unwrap();
    let target = graph.commits[0].hash.clone();
    assert_eq!(target, tip);
    let feature = graph.refs.iter().find(|r| r.name == "feature" && r.r#type == RefType::Head).unwrap().ref_id.clone();
    let created = f.run_on_graph(Action::CreateBranch { name: "made".into(), target_oid: target.clone(), checkout: false, force: false }).unwrap();
    assert_eq!(created.status, ActionStatus::Succeeded);
    assert_eq!(t.oid("refs/heads/made"), target);
    let checked = f.run_on_graph(Action::CheckoutBranch { ref_id: feature, pull_afterwards: None }).unwrap();
    assert_eq!(checked.status, ActionStatus::Succeeded);
    assert_eq!(t.git(&["symbolic-ref", "HEAD"]), "refs/heads/feature");
}

fn confirmed_request(f: &ActionFixture, action: Action) -> RunActionRequest {
    RunActionRequest {
        request_id: "confirmed".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: f.graph.as_ref().expect("graph query").query_id.clone(),
        action,
    }
}

#[test]
fn confirmed_workspace_identity_refuses_a_post_consent_edit() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"staged\n");
    t.git(&["add", "a"]);
    let f = ActionFixture::open_graph(&t);
    let workspace = f
        .service
        .capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None)
        .unwrap();
    // An external writer changes the index after consent was captured.
    t.write(b"a", b"outside\n");
    t.git(&["add", "a"]);
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::ResetUncommitted { mode: UncommittedResetMode::Mixed }),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(t.git(&["show", ":a"]), "outside", "the refused reset must not touch the index");
    assert_eq!(t.git(&["status", "--porcelain"]), "M  a");
}

#[test]
fn confirmed_file_reset_refuses_a_changed_index_or_worktree() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"m", b"one\n");
    t.commit("base");
    t.write(b"m", b"two\n");
    let target = t.commit("change");
    let f = ActionFixture::open_graph(&t);
    let changes = details(&f, &f.graph.as_ref().unwrap().query_id, ChangeTarget::Commit { oid: target.clone() });
    let file = find_file(&changes, "m");
    let workspace = f
        .service
        .capture_workspace_identity(
            &f.repo.repo_id,
            &f.graph.as_ref().unwrap().query_id,
            Some((&changes.details_id, &file.file_id)),
        )
        .unwrap();
    let request = confirmed_request(
        &f,
        Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() },
    );
    // Staging a different version after consent must stop the reset; a
    // worktree-only restore would otherwise look successful while the user's
    // staged state changed underneath the confirmation.
    t.write(b"m", b"staged-later\n");
    t.git(&["add", "m"]);
    let error = f
        .service
        .run_confirmed_action_workspace(
            request.clone(),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(t.git(&["show", ":m"]), "staged-later", "the index must be untouched");

    // A fresh capture succeeds and preserves the newly staged entry while
    // restoring only the worktree to the commit version.
    let workspace = f
        .service
        .capture_workspace_identity(
            &f.repo.repo_id,
            &f.graph.as_ref().unwrap().query_id,
            Some((&changes.details_id, &file.file_id)),
        )
        .unwrap();
    let result = f
        .service
        .run_confirmed_action_workspace(
            request,
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap();
    assert_eq!(result.status, ActionStatus::Succeeded, "{:?}", result.steps);
    assert_eq!(read(&t, b"m"), b"two\n");
    assert_eq!(t.git(&["show", ":m"]), "staged-later", "staged entries survive a worktree-only restore");
}

#[test]
fn confirmed_hard_reset_refuses_an_edit_with_the_same_status() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"first edit\n");
    let f = ActionFixture::open_graph(&t);
    let workspace = f
        .service
        .capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None)
        .unwrap();
    // The file is already reported as modified; changing it again leaves the
    // coarse porcelain status (` M a`) byte-for-byte identical.
    t.write(b"a", b"second edit\n");
    assert_eq!(t.git(&["status", "--porcelain"]), " M a");
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::ResetUncommitted { mode: UncommittedResetMode::Hard }),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(read(&t, b"a"), b"second edit\n", "the refused hard reset must not touch the worktree");
}

#[test]
fn confirmed_hard_resets_leave_ignored_destination_obstructions_intact() {
    for mode in ["branch", "uncommitted"] {
        for obstruction in ["ignored", "parent", "parent/file/local"] {
            let t = TestRepo::new(ObjectFormat::Sha1);
            t.write(b".gitignore", b"/ignored\n/parent\n");
            let base = t.commit("base");
            t.write(b"ignored", b"tracked in target\n");
            t.write(b"parent/file", b"tracked in target\n");
            t.git(&["add", "--force", "ignored", "parent/file"]);
            let target = t.commit("target");
            let action = if mode == "branch" {
                t.git(&["branch", "retain-target", &target]);
                t.git(&["reset", "--hard", &base]);
                Action::ResetBranch { oid: target, mode: ResetMode::Hard }
            } else {
                t.git(&["rm", "ignored", "parent/file"]);
                Action::ResetUncommitted { mode: UncommittedResetMode::Hard }
            };
            let head = t.oid("HEAD");
            let f = ActionFixture::open_graph(&t);
            let workspace = f.service.capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None).unwrap();
            let status = t.git(&["status", "--porcelain"]);
            let index = t.git(&["ls-files", "--stage"]);
            // Introduce a file at a destination/ancestor, or a directory where
            // Git needs to write a file. None are visible to ordinary status.
            t.write(obstruction.as_bytes(), b"local bytes\n");
            assert_eq!(t.git(&["status", "--porcelain"]), status);
            let result = f.service.run_confirmed_action_workspace(
                confirmed_request(&f, action), treering_core::exec::CancelToken::new(), Some(workspace),
            );
            assert_eq!(t.oid("HEAD"), head, "{mode}, {obstruction}");
            assert_eq!(t.git(&["ls-files", "--stage"]), index, "{mode}, {obstruction}");
            assert_eq!(read(&t, obstruction.as_bytes()), b"local bytes\n");
            let error = result.unwrap_err();
            // A branch reset has no status-visible path at these ignored
            // destinations, so the destination check names the obstruction.
            // An uncommitted reset already bound the deleted paths by content;
            // recreating them under the same status is a workspace change.
            let expected = match (mode, obstruction) {
                ("uncommitted", "ignored" | "parent/file/local") => ErrorCode::RepositoryChanged,
                _ => ErrorCode::InvalidFile,
            };
            assert_eq!(error.code, expected);
        }
    }
}

#[test]
fn file_reset_refuses_an_ignored_directory_at_the_destination() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b".gitignore", b"/m/local\n");
    t.write(b"m", b"base\n");
    t.commit("base");
    t.write(b"m", b"target\n");
    let target = t.commit("change");
    t.write(b"m", b"staged\n");
    t.git(&["add", "m"]);
    std::fs::remove_file(t.root.join("m")).unwrap();
    t.write(b"m/local", b"local bytes\n");
    let f = ActionFixture::open_graph(&t);
    let query_id = &f.graph.as_ref().unwrap().query_id;
    let changes = details(&f, query_id, ChangeTarget::Commit { oid: target });
    let file = find_file(&changes, "m");
    let capture = f.service.capture_workspace_identity(&f.repo.repo_id, query_id, Some((&changes.details_id, &file.file_id)));
    let result = f.run_on_graph(Action::ResetFileToRevision { details_id: changes.details_id.clone(), file_id: file.file_id.clone() });
    assert_eq!(t.git(&["show", ":m"]), "staged");
    assert_eq!(read(&t, b"m/local"), b"local bytes\n");
    assert_eq!(capture.unwrap_err().code, ErrorCode::InvalidFile);
    assert_eq!(result.unwrap_err().code, ErrorCode::InvalidFile);
}

#[test]
fn confirmed_clean_refuses_an_untracked_file_edit_with_the_same_status() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"u", b"first\n");
    let f = ActionFixture::open_graph(&t);
    let workspace = f
        .service
        .capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None)
        .unwrap();
    // Still the same `?? u` record, but the bytes a clean would delete changed.
    t.write(b"u", b"second\n");
    assert_eq!(t.git(&["status", "--porcelain"]), "?? u");
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::CleanUntracked { directories: false }),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(read(&t, b"u"), b"second\n", "the refused clean must not delete the file");
}

#[test]
fn confirmed_clean_refuses_a_removal_eligible_directory_edit_with_the_same_status() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"dir/file", b"first\n");
    let f = ActionFixture::open_graph(&t);
    let workspace = f
        .service
        .capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None)
        .unwrap();
    // The collapsed `?? dir/` record does not change when a file inside it is
    // edited; `clean -d` would delete the edited bytes.
    t.write(b"dir/file", b"second\n");
    assert_eq!(t.git(&["status", "--porcelain"]), "?? dir/");
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::CleanUntracked { directories: true }),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(read(&t, b"dir/file"), b"second\n", "the refused clean must not remove the directory");
}

#[test]
fn confirmed_clean_refuses_a_new_empty_untracked_directory_with_the_same_status() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    let f = ActionFixture::open_graph(&t);
    let workspace = f
        .service
        .capture_workspace_identity(&f.repo.repo_id, &f.graph.as_ref().unwrap().query_id, None)
        .unwrap();
    // `git status` never lists an empty untracked directory; `clean -d` still
    // removes it, so the fingerprint must cover it.
    std::fs::create_dir_all(t.root.join("empty")).unwrap();
    assert_eq!(t.git(&["status", "--porcelain"]), "");
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::CleanUntracked { directories: true }),
            treering_core::exec::CancelToken::new(),
            Some(workspace),
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert!(t.root.join("empty").is_dir(), "the refused clean must not remove the directory");
}

#[test]
fn confirmed_stash_selector_shift_is_rejected_before_git_runs() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a", b"base\n");
    t.commit("base");
    t.write(b"a", b"first\n");
    t.git(&["stash", "push", "-m", "first"]);
    let first_oid = t.oid("refs/stash@{0}");
    let f = ActionFixture::open_graph(&t);
    let stash = f.stash_id(0);
    // Renumber the stored stash by pushing a new entry after the menu opened.
    t.write(b"a", b"second\n");
    t.git(&["stash", "push", "-m", "outside"]);
    let error = f
        .service
        .run_confirmed_action_workspace(
            confirmed_request(&f, Action::StashDrop { stash_id: stash }),
            treering_core::exec::CancelToken::new(),
            None,
        )
        .unwrap_err();
    assert_eq!(error.code, ErrorCode::RepositoryChanged, "{}", error.message);
    assert_eq!(t.oid("refs/stash@{1}"), first_oid);
    assert_eq!(stash_count(&t), 2);
}
