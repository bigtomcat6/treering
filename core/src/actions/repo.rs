//! User identity and create-PR actions: write or remove the repository-local
//! or global `user.name` / `user.email` entries, and push/open a pull request.
use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;
use std::time::Instant;

use super::remote::{live_remotes, require_remote, split_tracking};
use super::{error, finish, net_step, ref_target, step, verify_ref, ActionCtx, StepOutcome};
use crate::{session::{ResolvedAction, ResolvedRef}, types::*};

fn location_flag(location: ConfigLocation) -> &'static str {
    match location { ConfigLocation::Global => "global", ConfigLocation::Local => "local" }
}

fn set_step(ctx: &ActionCtx, location: ConfigLocation, key: &str, value: &str) -> StepOutcome {
    let args = vec![
        OsString::from("config"),
        OsString::from(format!("--{}", location_flag(location))),
        OsString::from("--end-of-options"),
        OsString::from(key),
        OsString::from(value),
    ];
    step(ctx, StepKind::SetConfig, Some(key.to_owned()), &args, &[])
}

fn unset_step(ctx: &ActionCtx, location: ConfigLocation, key: &str) -> StepOutcome {
    let args = vec![
        OsString::from("config"),
        OsString::from(format!("--{}", location_flag(location))),
        OsString::from("--unset-all"),
        OsString::from("--end-of-options"),
        OsString::from(key),
    ];
    let mut outcome = step(ctx, StepKind::UnsetConfig, Some(key.to_owned()), &args, &[]);
    // A missing key is the normal outcome of unsetting it, not a failed action.
    if outcome.step.status == StepStatus::Failed && outcome.output.as_ref().is_some_and(|out| out.status == 5) {
        outcome.step.status = StepStatus::Skipped;
        outcome.step.message = None;
    }
    outcome
}

fn stopped(outcome: &StepOutcome) -> bool {
    matches!(outcome.step.status, StepStatus::Failed | StepStatus::Cancelled)
}

fn set_user_details(ctx: &ActionCtx, location: ConfigLocation, name: &str, email: &str, delete_local_override: bool) -> ActionResult {
    let mut outcomes = Vec::new();
    for (key, value) in [("user.name", name), ("user.email", email)] {
        let outcome = set_step(ctx, location, key, value);
        let stop = stopped(&outcome);
        outcomes.push(outcome);
        if stop { return finish(&outcomes); }
    }
    if delete_local_override {
        for key in ["user.name", "user.email"] {
            let outcome = unset_step(ctx, ConfigLocation::Local, key);
            let stop = stopped(&outcome);
            outcomes.push(outcome);
            if stop { break; }
        }
    }
    finish(&outcomes)
}

fn unset_user_details(ctx: &ActionCtx, location: ConfigLocation, name: bool, email: bool) -> ActionResult {
    let mut outcomes = Vec::new();
    for (key, requested) in [("user.name", name), ("user.email", email)] {
        if !requested { continue; }
        let outcome = unset_step(ctx, location, key);
        let stop = stopped(&outcome);
        outcomes.push(outcome);
        if stop { break; }
    }
    finish(&outcomes)
}

fn open_url_outcome(ctx: &ActionCtx, url: Option<String>, generation: Result<(), AppError>) -> StepOutcome {
    // Opening a URL is the one action step that does not run Git, so it must
    // repeat the shared step's cancel/deadline guard before touching the Opener.
    let (status, message) = if ctx.deadline.saturating_duration_since(Instant::now()).is_zero() {
        (StepStatus::Cancelled, Some("已超时".to_owned()))
    } else if ctx.cancel.is_cancelled() {
        (StepStatus::Cancelled, Some("已取消".to_owned()))
    } else {
        match generation {
            Err(error) => (StepStatus::Failed, Some(error.message)),
            Ok(()) => match &ctx.extras.opener {
                None => (StepStatus::Failed, Some("URL 打开器未初始化".to_owned())),
                Some(opener) => match opener.open_url(url.as_deref().expect("generated URL")) {
                    Ok(()) => (StepStatus::Succeeded, None),
                    Err(error) => (StepStatus::Failed, Some(error.message)),
                },
            },
        }
    };
    StepOutcome {
        step: ActionStep { step: StepKind::OpenUrl, target: url, status, message },
        output: None,
        started: false,
    }
}

fn create_pull_request(ctx: &ActionCtx, branch: &ResolvedRef, push: bool) -> Result<ActionResult, AppError> {
    let pr = ctx.extras.pull_request.as_ref()
        .ok_or_else(|| error(ErrorCode::NotConfigured, "未配置 PR 提供方"))?;
    verify_ref(ctx, branch)?;
    // Remote-tracking branches must belong to the configured source remote;
    // pushing is only defined for local branches.
    let source = match branch.kind {
        RefType::Head => branch.short.as_encoded_bytes().to_vec(),
        RefType::Remote => {
            let remotes = live_remotes(ctx)?;
            let (remote, name) = split_tracking(&remotes, &branch.raw)?;
            if remote != pr.config.source_remote.as_bytes() {
                return Err(error(ErrorCode::InvalidRequest, "远程分支不属于 PR 配置的源远程"));
            }
            if push { return Err(error(ErrorCode::InvalidRequest, "远程分支不能推送")); }
            name
        }
        _ => return Err(error(ErrorCode::InvalidRef, "PR 动作只支持分支")),
    };
    let mut outcomes = Vec::new();
    if push {
        // The remote list is read again for the write itself, so a remote
        // removed since the snapshot is rejected instead of pushed to.
        let remotes = live_remotes(ctx)?;
        let remote = require_remote(&remotes, &pr.config.source_remote)?;
        let mut refspec = b"refs/heads/".to_vec();
        refspec.extend_from_slice(&source);
        refspec.extend_from_slice(b":refs/heads/");
        refspec.extend_from_slice(&source);
        let args = vec![
            OsString::from("push"),
            OsString::from("--set-upstream"),
            OsString::from("--end-of-options"),
            OsString::from_vec(remote),
            OsString::from_vec(refspec),
        ];
        let outcome = net_step(ctx, StepKind::PushBranch, Some(ref_target(branch)), &args, &[]);
        let stop = outcome.step.status != StepStatus::Succeeded;
        outcomes.push(outcome);
        if stop { return Ok(finish(&outcomes)); }
    }
    let url = match std::str::from_utf8(&source) {
        Ok(source) => crate::integrations::pull_request::pull_request_url(
            &pr.config, &pr.custom, &pr.config.source_owner, &pr.config.source_repo, source,
        ),
        Err(_) => Err(error(ErrorCode::InvalidRequest, "生成的 PR URL 无效")),
    };
    outcomes.push(match url {
        Ok(url) => open_url_outcome(ctx, Some(url), Ok(())),
        Err(error) => open_url_outcome(ctx, None, Err(error)),
    });
    Ok(finish(&outcomes))
}

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::SetUserDetails { location, name, email, delete_local_override } =>
            Ok(set_user_details(ctx, *location, name, email, *delete_local_override)),
        ResolvedAction::UnsetUserDetails { location, name, email } =>
            Ok(unset_user_details(ctx, *location, *name, *email)),
        ResolvedAction::CreatePullRequest { branch, push } => create_pull_request(ctx, branch, *push),
        _ => Err(error(ErrorCode::NotConfigured, "用户信息动作尚未实现")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicUsize, Ordering}, Arc};
    use std::time::Instant;

    use crate::actions::{ActionExtras, WriteSettings};
    use crate::exec::{CancelToken, OpRunner, UserEnv};
    use crate::git::{discover_git, Budget, DiscoveryEnv, Runner};
    use crate::opener::Opener;
    use crate::test_common::{git_binary, TestRepo};

    struct CountingOpener(Arc<AtomicUsize>);

    impl Opener for CountingOpener {
        fn open_path(&self, _path: &std::path::Path, _app: Option<&str>) -> Result<(), AppError> { Ok(()) }
        fn open_url(&self, _url: &str) -> Result<(), AppError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[test]
    fn exhausted_deadline_cancels_open_url_without_opening() {
        let t = TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a", b"root\n");
        t.commit("root");
        let reads = Runner::new();
        let git = discover_git(&reads, &DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] }, &Budget::rpc()).unwrap();
        let repo = t.repo(&reads, &git);
        let env = UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
        let ops = OpRunner::new();
        let cancel = CancelToken::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let extras = ActionExtras { opener: Some(Arc::new(CountingOpener(calls.clone()))), pull_request: None };
        let ctx = ActionCtx {
            reads: &reads, ops: &ops, git: &git, repo: &repo, env: &env, network_env: &env,
            cancel: &cancel, deadline: Instant::now(), write: WriteSettings::default(), extras: &extras,
        };
        let outcome = open_url_outcome(&ctx, Some("https://github.example/x".into()), Ok(()));
        assert_eq!(outcome.step.status, StepStatus::Cancelled);
        assert_eq!(outcome.step.message.as_deref(), Some("已超时"));
        assert!(!outcome.started);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "an exhausted budget must not open the URL");
    }
}
