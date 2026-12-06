//! Action preconditions, step execution and the shared pipeline types.

use std::{ffi::OsString, sync::Arc, time::{Duration, Instant}};

use crate::{exec::{CancelToken, OpOutput, OpPolicy, UserEnv}, git::{GitExec, Repo, Runner}, opener::Opener, types::*};
use crate::exec::OpRunner;

mod branch;
pub(crate) mod checks;
mod commit;
mod merge;
mod remote;
mod repo;
mod stash;
mod tag;

pub use checks::{check_branch_name,check_tag_name,current_branch,has_merge_after,has_staged_changes,head_commit,is_ancestor_of_head,parent_count,validate_new_name,verify_commit,verify_ref};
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

/// The commit-producing steps sign with `-S` only when the operation default is
/// on. When it is off Git's own `commit.gpgSign` keeps working because no flag
/// is added.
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

/// A step runs with the askpass grant only when the network environment carries
/// the one marker [`UserEnv::with_askpass`] installs. The marker is never
/// inherited from the process (it is not whitelisted), so no ordinary step can
/// be misclassified.
fn askpass_step(network: bool, env: &UserEnv) -> bool {
    network && env.var("TREERING_ASKPASS").is_some_and(|value| value == "1")
}

/// Published instead of raw process text for an askpass-backed step. The step
/// status, kind, target and internal `OpOutput` are retained for decisions;
/// only the untrusted native text is withheld from the result.
const WITHHELD_ASKPASS_DIAGNOSTIC: &str =
    "Git 失败；已隐藏可能包含凭据信息的输出。请重试，或检查远程与凭据配置。";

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
    let credentials = askpass_step(network, env);
    let mut full = vec![OsString::from("--no-pager")];
    // `stash push` is the one fixed action that must keep Git's native pathspec
    // mode: it has no pathspec argument, and its internal `:/` cleanup must not
    // be made literal or --include-untracked saves files without removing them.
    if kind != StepKind::Stash {
        full.push(OsString::from("--literal-pathspecs"));
    }
    // Replay and reset must use the original objects inspected by the strict
    // preflight. Use the environment so Git children see the same graph too.
    let original_objects = matches!(kind, StepKind::DropCommit | StepKind::Reset | StepKind::ResetFile)
        .then(|| env.with_var("GIT_NO_REPLACE_OBJECTS", "1"));
    let env = original_objects.as_ref().unwrap_or(env);
    full.extend(args.iter().cloned());
    let policy = step_policy(remaining, network);
    match ctx.ops.run_tracked(&ctx.git.path, &ctx.repo.root, &full, env, input, policy, ctx.cancel) {
        (Ok(out), _) => {
            let (status, message) = if out.status == 0 {
                (StepStatus::Succeeded, None)
            } else if credentials {
                (StepStatus::Failed, Some(WITHHELD_ASKPASS_DIAGNOSTIC.to_owned()))
            } else {
                (StepStatus::Failed, step_message(&out))
            };
            StepOutcome { step: ActionStep { step: kind, target, status, message }, output: Some(out), started: true }
        }
        (Err(e), spawned) => {
            let (status, message) = match e.code {
                ErrorCode::Cancelled => (StepStatus::Cancelled, "已取消".to_owned()),
                ErrorCode::Timeout => (StepStatus::Cancelled, "已超时".to_owned()),
                _ if credentials => (StepStatus::Failed, WITHHELD_ASKPASS_DIAGNOSTIC.to_owned()),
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
        askpass::AskpassBroker,
        exec::{CancelToken, OpRunner},
        git::{discover_git, Budget, DiscoveryEnv},
        test_common::{git_binary, TestRepo},
    };
    use std::path::PathBuf;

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

    fn action_ctx<'a>(
        git: &'a GitExec,
        env: &'a UserEnv,
        network_env: &'a UserEnv,
        ops: &'a OpRunner,
        reads: &'a Runner,
        repo: &'a Repo,
        cancel: &'a CancelToken,
        extras: &'a ActionExtras,
    ) -> ActionCtx<'a> {
        ActionCtx {
            reads, ops, git, repo, env, network_env, cancel,
            deadline: deadline(), write: WriteSettings::default(), extras,
        }
    }

    fn failing_script(t: &TestRepo, body: &str) -> PathBuf {
        t.executable(b"fixture-git", format!("#!/bin/sh\n{body}").as_bytes())
    }

    /// Native Git output from a step that ran with the askpass grant may quote
    /// the credential prompt or an answer echoed by a failing remote. The step
    /// keeps its status and the internal output used for decisions, but the
    /// published step/result diagnostics must not carry that raw text.
    #[test]
    fn askpass_step_withholds_raw_native_output_from_the_result() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let sentinel = "SENTINEL-STEP-RAW-OUTPUT";
        let script = failing_script(&t, &format!("printf '%s\\n' '{sentinel}' >&2\nexit 1\n"));
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let broker = AskpassBroker::start_in(&t.root, PathBuf::from("/usr/bin/true"), None).unwrap();
        let grant = broker.grant("fixture-action").unwrap();
        let network_env = env.with_askpass(&grant);
        let ctx = action_ctx(&git, &env, &network_env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        assert!(
            outcome.output.as_ref().is_some_and(|out| String::from_utf8_lossy(&out.stderr).contains(sentinel)),
            "the internal output must stay available to the action"
        );
        let message = outcome.step.message.as_deref().unwrap_or("");
        assert!(!message.contains(sentinel), "the askpass step leaked raw output: {message}");
        assert!(message.contains("凭据"), "the withheld message must explain why: {message}");
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Failed);
        let debug = format!("{result:?}");
        assert!(!debug.contains(sentinel), "the result debug leaked raw output: {debug}");
        drop(grant);
        broker.shutdown();
    }

    /// The same failure without a credential grant keeps ordinary native
    /// diagnostics, because no prompt or answer ever belonged to that process.
    #[test]
    fn non_askpass_step_keeps_safe_native_diagnostics() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let sentinel = "SENTINEL-NON-ASKPASS";
        let script = failing_script(&t, &format!("printf '%s\\n' '{sentinel}' >&2\nexit 1\n"));
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let ctx = action_ctx(&git, &env, &env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        let message = outcome.step.message.as_deref().unwrap_or("");
        assert!(message.contains(sentinel), "a safe native diagnostic must stay visible: {message}");
    }

    /// A local step in the same network action never runs under the askpass
    /// grant, so its ordinary native diagnostics stay visible.
    #[test]
    fn local_step_keeps_native_diagnostics_when_the_action_has_an_askpass_grant() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let sentinel = "SENTINEL-LOCAL-STEP";
        let script = failing_script(&t, &format!("printf '%s\\n' '{sentinel}' >&2\nexit 1\n"));
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let broker = AskpassBroker::start_in(&t.root, PathBuf::from("/usr/bin/true"), None).unwrap();
        let grant = broker.grant("fixture-action").unwrap();
        let network_env = env.with_askpass(&grant);
        let ctx = action_ctx(&git, &env, &network_env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = step(&ctx, StepKind::Checkout, None, &[OsString::from("status")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        let message = outcome.step.message.as_deref().unwrap_or("");
        assert!(message.contains(sentinel), "a local step must keep its native diagnostic: {message}");
        drop(grant);
        broker.shutdown();
    }

    /// A successful askpass-granted step publishes no diagnostic, and its
    /// native output remains only in the internal step outcome.
    #[test]
    fn successful_askpass_step_keeps_status_and_native_output_without_a_message() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let sentinel = "SENTINEL-ASKPASS-SUCCESS";
        let script = failing_script(&t, &format!("printf '%s\\n' '{sentinel}'\nexit 0\n"));
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let broker = AskpassBroker::start_in(&t.root, PathBuf::from("/usr/bin/true"), None).unwrap();
        let grant = broker.grant("fixture-action").unwrap();
        let network_env = env.with_askpass(&grant);
        let ctx = action_ctx(&git, &env, &network_env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Succeeded);
        assert_eq!(outcome.step.message, None);
        assert!(
            outcome.output.as_ref().is_some_and(|out| String::from_utf8_lossy(&out.stdout).contains(sentinel)),
            "a successful step keeps its internal output"
        );
        let result = finish(&[outcome]);
        assert_eq!(result.status, ActionStatus::Succeeded);
        let debug = format!("{result:?}");
        assert!(!debug.contains(sentinel), "the published result debug must not carry output: {debug}");
        drop(grant);
        broker.shutdown();
    }

    /// A runner-level diagnostic (the stderr overflow message quotes the first
    /// capped bytes) is just as untrusted as ordinary stderr when the process
    /// ran with the askpass grant.
    #[test]
    fn askpass_step_withholds_runner_diagnostic_text() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let sentinel = "SENTINEL-RUNNER-DIAGNOSTIC";
        let script = failing_script(
            &t,
            &format!("printf '%s\\n' '{sentinel}' >&2\n/usr/bin/head -c 300000 /dev/zero >&2\nexit 1\n"),
        );
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let extras = ActionExtras::default();
        let broker = AskpassBroker::start_in(&t.root, PathBuf::from("/usr/bin/true"), None).unwrap();
        let grant = broker.grant("fixture-action").unwrap();
        let network_env = env.with_askpass(&grant);
        let ctx = action_ctx(&git, &env, &network_env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Failed);
        let message = outcome.step.message.as_deref().unwrap_or("");
        assert!(!message.contains(sentinel), "the runner diagnostic leaked raw output: {message}");
        assert!(!message.contains("动作进程输出超出上限"), "raw runner text leaked: {message}");
        assert!(message.contains("凭据"), "the withheld message must explain why: {message}");
        drop(grant);
        broker.shutdown();
    }

    #[test]
    fn askpass_step_keeps_cancel_and_timeout_messages() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"one\n");
        t.commit("one");
        let script = failing_script(&t, "exit 1\n");
        let reads = Runner::new();
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let repo = t.repo(&reads, &GitExec { path: git_binary(), version: "fixture".into() });
        let git = GitExec { path: script, version: "fixture".into() };
        let ops = OpRunner::new();
        let extras = ActionExtras::default();
        let broker = AskpassBroker::start_in(&t.root, PathBuf::from("/usr/bin/true"), None).unwrap();
        let grant = broker.grant("fixture-action").unwrap();
        let network_env = env.with_askpass(&grant);

        let cancel = CancelToken::new();
        cancel.cancel();
        let ctx = action_ctx(&git, &env, &network_env, &ops, &reads, &repo, &cancel, &extras);
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert_eq!(outcome.step.message.as_deref(), Some("已取消"));

        let cancel = CancelToken::new();
        let ctx = ActionCtx {
            reads: &reads, ops: &ops, git: &git, repo: &repo, env: &env, network_env: &network_env,
            cancel: &cancel, deadline: Instant::now(), write: WriteSettings::default(), extras: &extras,
        };
        let outcome = net_step(&ctx, StepKind::Fetch, None, &[OsString::from("fetch")], &[]);
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert_eq!(outcome.step.message.as_deref(), Some("已超时"));
        drop(grant);
        broker.shutdown();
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
}
