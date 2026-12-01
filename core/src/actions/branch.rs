//! Branch actions: checkout (local and remote-tracking), create, rename and delete.
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use super::{checks, error, finish, ref_target, step, ActionCtx};
use crate::{session::{ReplacementDestination, ResolvedAction, ResolvedPull, ResolvedRef}, types::*};

fn fail(code: ErrorCode, message: &str) -> AppError { error(code, message) }

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::CheckoutBranch { r#ref, pull_afterwards } => checkout(ctx, r#ref, pull_afterwards.as_ref()),
        ResolvedAction::CheckoutRemoteBranch { r#ref, branch_name } => checkout_remote(ctx, r#ref, branch_name),
        ResolvedAction::CreateBranch { name, target_oid, checkout, force, destination } => create(ctx, name, target_oid, *checkout, *force, destination.as_ref()),
        ResolvedAction::RenameBranch { r#ref, new_name } => rename(ctx, r#ref, new_name),
        ResolvedAction::DeleteBranch { r#ref, force, delete_on_remotes } => delete(ctx, r#ref, *force, delete_on_remotes),
        _ => Err(fail(ErrorCode::NotConfigured, "该动作尚未实现")),
    }
}

fn checkout(ctx: &ActionCtx, r: &ResolvedRef, pull_afterwards: Option<&ResolvedPull>) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    // Resolve every pull precondition before the checkout changes the branch.
    let pull = match pull_afterwards {
        Some(pull) => Some(super::remote::prepare_pull(ctx, &pull.remote_ref, pull.no_fast_forward, pull.squash)?),
        None => None,
    };
    let args = vec![OsString::from("switch"), OsString::from("--no-guess"), OsString::from("--end-of-options"), r.short.clone()];
    let mut outcomes = vec![step(ctx, StepKind::Checkout, Some(ref_target(r)), &args, &[])];
    if outcomes[0].step.status == StepStatus::Succeeded {
        if let Some(plan) = pull { outcomes.extend(super::remote::run_pull(ctx, plan)); }
    }
    Ok(finish(&outcomes))
}

fn checkout_remote(ctx: &ActionCtx, r: &ResolvedRef, branch_name: &str) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    checks::check_branch_name(ctx, branch_name)?;
    if checks::local_branch_exists(ctx, branch_name)? {
        return Err(fail(ErrorCode::InvalidName, "本地分支已存在"));
    }
    let args = vec![
        OsString::from("switch"), OsString::from("--create"), OsString::from(branch_name),
        OsString::from("--track"), OsString::from("--end-of-options"), OsString::from_vec(r.raw.clone()),
    ];
    let outcomes = vec![step(ctx, StepKind::Checkout, Some(branch_name.to_owned()), &args, &[])];
    Ok(finish(&outcomes))
}

fn create(ctx: &ActionCtx, name: &str, target_oid: &str, checkout: bool, force: bool, destination: Option<&ReplacementDestination>) -> Result<ActionResult, AppError> {
    checks::check_branch_name(ctx, name)?;
    checks::verify_commit(ctx, target_oid)?;
    if force {
        // A force create replaces whichever branch now owns this name. The
        // snapshot's destination state (including absence) must still hold, or
        // the write would discard a change the user never saw.
        let raw = format!("refs/heads/{name}");
        checks::verify_replacement(ctx, &raw, destination)?;
        let current = checks::current_branch(ctx)?;
        if current.as_deref() == Some(raw.as_bytes()) {
            return Err(fail(ErrorCode::InvalidRequest, "不能替换当前检出的分支"));
        }
    }
    let target = Some(name.to_owned());
    let outcomes = if checkout {
        let mut args = vec![OsString::from("switch")];
        args.push(OsString::from(if force { "--force-create" } else { "--create" }));
        args.extend([OsString::from(name), OsString::from("--end-of-options"), OsString::from(target_oid)]);
        vec![step(ctx, StepKind::CreateBranch, target, &args, &[])]
    } else {
        let mut args = vec![OsString::from("branch")];
        if force { args.push(OsString::from("--force")); }
        args.extend([OsString::from("--end-of-options"), OsString::from(name), OsString::from(target_oid)]);
        vec![step(ctx, StepKind::CreateBranch, target, &args, &[])]
    };
    Ok(finish(&outcomes))
}

fn rename(ctx: &ActionCtx, r: &ResolvedRef, new_name: &str) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    checks::check_branch_name(ctx, new_name)?;
    let args = vec![
        OsString::from("branch"), OsString::from("--move"), OsString::from("--end-of-options"),
        r.short.clone(), OsString::from(new_name),
    ];
    let outcomes = vec![step(ctx, StepKind::RenameBranch, Some(ref_target(r)), &args, &[])];
    Ok(finish(&outcomes))
}

fn delete(ctx: &ActionCtx, r: &ResolvedRef, force: bool, delete_on_remotes: &[String]) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    // Validate every remote before the local branch can disappear, then delete
    // locally first. Each remote failure stops the remaining remotes.
    let selected = if delete_on_remotes.is_empty() { Vec::new() } else { super::remote::select_remotes(ctx, delete_on_remotes)? };
    let mut args = vec![OsString::from("branch"), OsString::from("--delete")];
    if force { args.push(OsString::from("--force")); }
    args.extend([OsString::from("--end-of-options"), r.short.clone()]);
    let outcome = step(ctx, StepKind::DeleteBranch, Some(ref_target(r)), &args, &[]);
    // A plain `branch -d` refuses an unmerged branch without changing anything;
    // the caller must explicitly retry with force.
    if !force && outcome.step.status == StepStatus::Failed && outcome.output.as_ref().is_some_and(|o| contains(&o.stderr, b"not fully merged") || contains(&o.stdout, b"not fully merged")) {
        let mut result = finish(std::slice::from_ref(&outcome));
        result.status = ActionStatus::ConfirmationRequired;
        result.confirmation = Some(Confirmation::ForceDeleteBranch { branch: ref_target(r) });
        result.refresh = false;
        return Ok(result);
    }
    if outcome.step.status != StepStatus::Succeeded { return Ok(finish(&[outcome])); }
    let mut outcomes = vec![outcome];
    let mut notices = Vec::new();
    for remote in selected {
        let (steps, notice) = super::remote::delete_remote_branch_step(ctx, &remote, r.short.as_encoded_bytes(), ref_target(r));
        let stop = steps.last().is_some_and(|step| step.step.status != StepStatus::Succeeded);
        outcomes.extend(steps);
        if let Some(notice) = notice { notices.push(notice); }
        if stop { break; }
    }
    let mut result = finish(&outcomes);
    result.notices.extend(notices);
    Ok(result)
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool { haystack.windows(needle.len()).any(|w| w == needle) }
