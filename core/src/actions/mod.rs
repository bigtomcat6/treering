//! Action preconditions, step execution and the shared pipeline types.

use std::{ffi::OsString, sync::Arc, time::{Duration, Instant}};

use crate::{exec::{CancelToken, OpOutput, OpPolicy, UserEnv}, git::{GitExec, Repo, Runner}, opener::Opener, settings::Settings, types::*};
use crate::exec::OpRunner;

mod branch;
mod checks;
mod commit;
mod merge;
mod remote;
mod repo;
mod stash;
mod tag;

pub use checks::{check_branch_name,check_tag_name,current_branch,has_staged_changes,head_commit,is_ancestor_of_head,parent_count,validate_new_name,verify_commit,verify_ref};
use crate::session::{ResolvedAction,ResolvedRef};

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum SquashFormat { #[default] Default, GitSquashMsg }

#[derive(Clone, Copy, Default)]
pub struct WriteSettings {
    pub sign_commits: bool,
    pub sign_tags: bool,
    pub merge_squash_format: SquashFormat,
    pub pull_squash_format: SquashFormat,
}

impl WriteSettings {
    /// Reads the four write-action settings. Any other value is impossible here
    /// because the settings layer validates the enumerations on the way in.
    pub fn from_settings(s: &Settings) -> Self {
        let squash = |key: &str| if s.str(key) == "Git SQUASH_MSG" { SquashFormat::GitSquashMsg } else { SquashFormat::Default };
        Self {
            sign_commits: s.bool("repository.sign.commits"),
            sign_tags: s.bool("repository.sign.tags"),
            merge_squash_format: squash("dialog.merge.squashMessageFormat"),
            pull_squash_format: squash("dialog.pullBranch.squashMessageFormat"),
        }
    }
}

/// The commit-producing steps sign with `-S` only when the setting is on. When
/// it is off Git's own `commit.gpgSign` keeps working because no flag is added.
pub(crate) fn sign_flag(write: &WriteSettings, kind: StepKind) -> Option<&'static str> {
    if write.sign_commits && matches!(kind, StepKind::Merge | StepKind::CommitSquash | StepKind::CherryPick | StepKind::Revert | StepKind::Rebase | StepKind::DropCommit | StepKind::Pull) {
        Some("-S")
    } else {
        None
    }
}

/// Action-time services the session layer does not own. Only the create-PR
/// action consumes them; every other action receives the defaults.
#[derive(Clone, Default)]
pub struct ActionExtras {
    pub opener: Option<Arc<dyn Opener>>,
    pub pull_request: Option<PrContext>,
}

#[derive(Clone)]
pub struct PrContext {
    pub config: PullRequestConfig,
    pub custom: Vec<CustomPullRequestTemplate>,
}

pub struct ActionCtx<'a> {
    pub reads: &'a Runner,
    pub ops: &'a OpRunner,
    pub git: &'a GitExec,
    pub repo: &'a Repo,
    pub env: &'a UserEnv,
    pub network_env: &'a UserEnv,
    pub cancel: &'a CancelToken,
    pub deadline: Instant,
    pub write: WriteSettings,
    pub extras: &'a ActionExtras,
}

pub(crate) struct StepOutcome {
    pub step: ActionStep,
    pub output: Option<OpOutput>,
    pub started: bool,
}

pub(crate) fn error(code: ErrorCode, message: &str) -> AppError { AppError::new("", code, message, false) }

/// Local actions share one 120 s budget from the moment the request is accepted.
pub fn deadline() -> Instant { Instant::now() + Duration::from_secs(120) }

/// Actions with any network step share one 600 s budget.
pub(crate) fn network_deadline() -> Instant { Instant::now() + Duration::from_secs(600) }

fn lossy_message(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    if text.is_empty() { return None; }
    let mut end = text.len().min(DIAGNOSTIC_BYTES);
    while !text.is_char_boundary(end) { end -= 1; }
    Some(text[..end].to_owned())
}

fn step_message(out: &OpOutput) -> Option<String> {
    if out.stderr.is_empty() { lossy_message(&out.stdout) } else { lossy_message(&out.stderr) }
}

/// Runs one Git step with the action environment and the remaining budget.
/// A step that never starts (budget already exhausted) is `cancelled` and does
/// not count as a refresh reason.
pub(crate) fn step(ctx: &ActionCtx, kind: StepKind, target: Option<String>, args: &[OsString], input: &[u8]) -> StepOutcome {
    step_with_env(ctx, ctx.env, false, kind, target, args, input)
}

/// Network steps are identical to local steps except that they use the
/// environment carrying the askpass grant (when one exists).
pub(crate) fn net_step(ctx: &ActionCtx, kind: StepKind, target: Option<String>, args: &[OsString], input: &[u8]) -> StepOutcome {
    step_with_env(ctx, ctx.network_env, true, kind, target, args, input)
}

fn step_policy(remaining: Duration, network: bool) -> OpPolicy {
    let mut policy = OpPolicy::local();
    policy.timeout = if network { remaining } else { remaining.min(policy.timeout) };
    policy
}

fn step_with_env(ctx: &ActionCtx, env: &UserEnv, network: bool, kind: StepKind, target: Option<String>, args: &[OsString], input: &[u8]) -> StepOutcome {
    let remaining = ctx.deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return StepOutcome { step: ActionStep { step: kind, target, status: StepStatus::Cancelled, message: Some("已超时".into()) }, output: None, started: false };
    }
    if ctx.cancel.is_cancelled() {
        return StepOutcome { step: ActionStep { step: kind, target, status: StepStatus::Cancelled, message: Some("已取消".into()) }, output: None, started: false };
    }
    let mut full = vec![OsString::from("--no-pager")];
    // `stash push` is the one fixed action that must keep Git's native pathspec
    // mode: it has no pathspec argument, and its internal `:/` cleanup must not
    // be made literal or --include-untracked saves files without removing them.
    if kind != StepKind::Stash {
        full.push(OsString::from("--literal-pathspecs"));
    }
    full.extend(args.iter().cloned());
    let policy = step_policy(remaining, network);
    match ctx.ops.run_tracked(&ctx.git.path, &ctx.repo.root, &full, env, input, policy, ctx.cancel) {
        (Ok(out), _) => {
            let (status, message) = if out.status == 0 { (StepStatus::Succeeded, None) } else { (StepStatus::Failed, step_message(&out)) };
            StepOutcome { step: ActionStep { step: kind, target, status, message }, output: Some(out), started: true }
        }
        (Err(e), spawned) => {
            let (status, message) = match e.code {
                ErrorCode::Cancelled => (StepStatus::Cancelled, "已取消".to_owned()),
                ErrorCode::Timeout => (StepStatus::Cancelled, "已超时".to_owned()),
                _ => (StepStatus::Failed, e.message.clone()),
            };
            // Only a call that actually spawned a process may have changed the
            // repository; `spawned` is tracked per call, never inferred from the
            // error code (a shut-down executor can fail before or after spawn).
            StepOutcome { step: ActionStep { step: kind, target, status, message: Some(message) }, output: None, started: spawned }
        }
    }
}

pub(crate) fn finish(outcomes: &[StepOutcome]) -> ActionResult {
    let status = match outcomes.last().map(|o| o.step.status) {
        None | Some(StepStatus::Succeeded) => ActionStatus::Succeeded,
        Some(StepStatus::Failed) => ActionStatus::Failed,
        Some(StepStatus::Cancelled) => ActionStatus::Cancelled,
        Some(StepStatus::Skipped) => ActionStatus::Succeeded,
    };
    ActionResult {
        status,
        steps: outcomes.iter().map(|o| o.step.clone()).collect(),
        confirmation: None,
        notices: vec![],
        refresh: outcomes.iter().any(|o| o.started),
    }
}

pub(crate) fn ref_target(r: &ResolvedRef) -> String { crate::git::display_bytes(r.short.as_encoded_bytes()).0 }

pub fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::CheckoutBranch { .. } | ResolvedAction::CheckoutRemoteBranch { .. }
        | ResolvedAction::CreateBranch { .. } | ResolvedAction::RenameBranch { .. }
        | ResolvedAction::DeleteBranch { .. } => branch::execute(ctx, action),
        ResolvedAction::Merge { .. } | ResolvedAction::Rebase { .. } => merge::execute(ctx, action),
        ResolvedAction::CheckoutCommit { .. } | ResolvedAction::CherryPick { .. }
        | ResolvedAction::Revert { .. } | ResolvedAction::DropCommit { .. }
        | ResolvedAction::ResetBranch { .. } => commit::execute(ctx, action),
        ResolvedAction::AddTag { .. } | ResolvedAction::DeleteTag { .. } => tag::execute(ctx, action),
        ResolvedAction::Fetch { .. } | ResolvedAction::FetchIntoLocalBranch { .. }
        | ResolvedAction::Pull { .. } | ResolvedAction::PushBranch { .. }
        | ResolvedAction::PushTag { .. } | ResolvedAction::DeleteRemoteBranch { .. }
        | ResolvedAction::AddRemote { .. } | ResolvedAction::EditRemote { .. }
        | ResolvedAction::DeleteRemote { .. } | ResolvedAction::PruneRemote { .. } => remote::execute(ctx, action),
        ResolvedAction::StashPush { .. } | ResolvedAction::StashApply { .. } | ResolvedAction::StashPop { .. }
        | ResolvedAction::StashDrop { .. } | ResolvedAction::StashBranch { .. } | ResolvedAction::ResetUncommitted { .. }
        | ResolvedAction::CleanUntracked { .. } | ResolvedAction::ResetFileToRevision { .. } => stash::execute(ctx, action),
        ResolvedAction::SetUserDetails { .. } | ResolvedAction::UnsetUserDetails { .. }
        | ResolvedAction::CreatePullRequest { .. } => repo::execute(ctx, action),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::{CancelToken, OpRunner},
        git::{discover_git, Budget, DiscoveryEnv},
        test_common::{git_binary, TestRepo},
    };

    #[test]
    fn network_steps_use_the_remaining_network_budget() {
        assert_eq!(step_policy(Duration::from_secs(600), true).timeout, Duration::from_secs(600));
        assert_eq!(step_policy(Duration::from_secs(600), false).timeout, Duration::from_secs(120));
        assert_eq!(step_policy(Duration::from_secs(30), true).timeout, Duration::from_secs(30));
        assert_eq!(step_policy(Duration::from_secs(30), false).timeout, Duration::from_secs(30));
    }

    #[test]
    fn exhausted_deadline_never_spawns_or_refreshes() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let git = discover_git(&reads, &DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}, &Budget::rpc()).unwrap();
        let repo = t.repo(&reads, &git);
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let ctx = ActionCtx {reads:&reads,ops:&ops,git:&git,repo:&repo,env:&env,network_env:&env,cancel:&cancel,deadline:Instant::now(),write:WriteSettings::default(),extras:&extras};
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert_eq!(outcome.step.message.as_deref(), Some("已超时"));
        assert!(!outcome.started, "an exhausted budget must not count as a started step");
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Cancelled);
        assert!(!result.refresh);
    }

    #[test]
    fn pre_cancelled_step_is_not_a_refresh_reason() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let git = discover_git(&reads, &DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}, &Budget::rpc()).unwrap();
        let repo = t.repo(&reads, &git);
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        cancel.cancel();
        let extras = ActionExtras::default();
        let ctx = ActionCtx {reads:&reads,ops:&ops,git:&git,repo:&repo,env:&env,network_env:&env,cancel:&cancel,deadline:deadline(),write:WriteSettings::default(),extras:&extras};
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert!(!outcome.started);
        assert!(!finish(&[outcome]).refresh);
    }

    #[test]
    fn shutdown_before_start_is_not_a_refresh_reason() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let git = discover_git(&reads, &DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}, &Budget::rpc()).unwrap();
        let repo = t.repo(&reads, &git);
        let ops = OpRunner::new();
        ops.shutdown();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let ctx = ActionCtx {reads:&reads,ops:&ops,git:&git,repo:&repo,env:&env,network_env:&env,cancel:&cancel,deadline:deadline(),write:WriteSettings::default(),extras:&extras};
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        assert_eq!(outcome.step.message.as_deref(), Some("动作进程已关闭"));
        assert!(!outcome.started, "a shut-down executor that never spawned must not request a refresh");
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Failed);
        assert!(!result.refresh);
    }

    #[test]
    fn unlaunchable_step_fails_without_claiming_a_refresh() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let real = discover_git(&reads, &DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}, &Budget::rpc()).unwrap();
        let repo = t.repo(&reads, &real);
        let missing = GitExec {path:t.root.join("no-such-git"),version:"fixture".into()};
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let ctx = ActionCtx {reads:&reads,ops:&ops,git:&missing,repo:&repo,env:&env,network_env:&env,cancel:&cancel,deadline:deadline(),write:WriteSettings::default(),extras:&extras};
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        assert!(!outcome.started, "a process that never spawned must not request a refresh");
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Failed);
        assert!(!result.refresh);
    }

    #[test]
    fn step_timeout_maps_to_a_cancelled_step() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let slow = t.executable(b"slow-git", b"#!/bin/sh\n/bin/sleep 30\n");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec {path:git_binary(),version:"fixture".into()});
        let git = GitExec {path:slow,version:"fixture".into()};
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let ctx = ActionCtx {reads:&reads,ops:&ops,git:&git,repo:&repo,env:&env,network_env:&env,cancel:&cancel,deadline:Instant::now()+Duration::from_millis(300),write:WriteSettings::default(),extras:&extras};
        let started = Instant::now();
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert_eq!(outcome.step.message.as_deref(), Some("已超时"));
        assert!(outcome.started);
        assert!(started.elapsed() < Duration::from_secs(5));
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Cancelled);
        assert!(result.refresh);
    }

    #[test]
    fn lossy_message_truncates_on_a_character_boundary() {
        let mut bytes = vec![b'a'; DIAGNOSTIC_BYTES - 1];
        bytes.extend_from_slice("é".as_bytes()); // straddles the byte limit
        bytes.extend_from_slice(b"tail");
        let message = lossy_message(&bytes).unwrap();
        assert!(message.len() <= DIAGNOSTIC_BYTES);
        assert!(message.is_char_boundary(message.len()));
        assert_eq!(message.len(), DIAGNOSTIC_BYTES - 1);
    }

    #[test]
    fn sign_flag_kinds() {
        let signed = WriteSettings { sign_commits: true, ..Default::default() };
        for kind in [
            StepKind::Merge, StepKind::CommitSquash, StepKind::CherryPick, StepKind::Revert,
            StepKind::Rebase, StepKind::DropCommit, StepKind::Pull,
        ] {
            assert_eq!(sign_flag(&signed, kind), Some("-S"), "{kind:?}");
        }
        for kind in [StepKind::Checkout, StepKind::AddTag, StepKind::Fetch] {
            assert_eq!(sign_flag(&signed, kind), None, "{kind:?}");
        }
        let unsigned = WriteSettings::default();
        for kind in [
            StepKind::Merge, StepKind::CommitSquash, StepKind::CherryPick, StepKind::Revert,
            StepKind::Rebase, StepKind::DropCommit, StepKind::Pull,
        ] {
            assert_eq!(sign_flag(&unsigned, kind), None, "{kind:?}");
        }
    }

    #[test]
    fn from_settings_mapping() {
        let defaults = WriteSettings::from_settings(&crate::settings::Settings::defaults());
        assert!(!defaults.sign_commits);
        assert!(!defaults.sign_tags);
        assert_eq!(defaults.merge_squash_format, SquashFormat::Default);
        assert_eq!(defaults.pull_squash_format, SquashFormat::Default);

        let repo = TestRepo::empty();
        let mut state = crate::settings::SettingsState::open(&repo.root).unwrap();
        let changes = [
            ("repository.sign.commits", serde_json::json!(true)),
            ("repository.sign.tags", serde_json::json!(true)),
            ("dialog.merge.squashMessageFormat", serde_json::json!("Git SQUASH_MSG")),
            ("dialog.pullBranch.squashMessageFormat", serde_json::json!("Git SQUASH_MSG")),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect();
        state.apply(&changes, None).unwrap();
        let write = WriteSettings::from_settings(&state.effective());
        assert!(write.sign_commits);
        assert!(write.sign_tags);
        assert_eq!(write.merge_squash_format, SquashFormat::GitSquashMsg);
        assert_eq!(write.pull_squash_format, SquashFormat::GitSquashMsg);
    }
}
