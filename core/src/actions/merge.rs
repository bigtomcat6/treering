//! Merge and rebase actions, including the automatic squash commit.
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use super::{checks, error, finish, ref_target, sign_flag, step, ActionCtx, SquashFormat, StepOutcome};
use crate::{session::{ResolvedAction, ResolvedTarget}, types::*};

fn fail(code: ErrorCode, message: &str) -> AppError { error(code, message) }

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::Merge { target, no_fast_forward, squash, no_commit } => merge(ctx, target, *no_fast_forward, *squash, *no_commit),
        ResolvedAction::Rebase { target, ignore_date } => rebase(ctx, target, *ignore_date),
        _ => Err(fail(ErrorCode::NotConfigured, "该动作尚未实现")),
    }
}

/// Verifies every input before execution and returns Git's target: the full
/// raw reference name for refs (never the ambiguous short name), or the OID.
fn target_arg(ctx: &ActionCtx, target: &ResolvedTarget) -> Result<OsString, AppError> {
    match target {
        ResolvedTarget::Ref(r) => {
            checks::verify_ref(ctx, r)?;
            Ok(OsString::from_vec(r.raw.clone()))
        }
        ResolvedTarget::Commit(oid) => {
            checks::verify_commit(ctx, oid)?;
            Ok(OsString::from(oid))
        }
    }
}

fn target_label(target: &ResolvedTarget) -> String {
    match target {
        ResolvedTarget::Ref(r) => ref_target(r),
        ResolvedTarget::Commit(oid) => oid.clone(),
    }
}

pub(crate) fn squash_message(target: &ResolvedTarget) -> String {
    match target {
        ResolvedTarget::Ref(r) => match r.kind {
            RefType::Head => format!("Merge branch '{}'", ref_target(r)),
            RefType::Remote => format!("Merge remote-tracking branch '{}'", ref_target(r)),
            RefType::Tag => format!("Merge tag '{}'", ref_target(r)),
        },
        ResolvedTarget::Commit(oid) => format!("Merge commit '{oid}'"),
    }
}

fn merge(ctx: &ActionCtx, target: &ResolvedTarget, no_fast_forward: bool, squash: bool, no_commit: bool) -> Result<ActionResult, AppError> {
    let value = target_arg(ctx, target)?;
    let label = target_label(target);
    let mut args = vec![OsString::from("merge")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::Merge) { args.push(OsString::from(flag)); }
    if squash {
        args.push(OsString::from("--squash"));
    } else if no_fast_forward {
        args.push(OsString::from("--no-ff"));
    }
    if no_commit { args.push(OsString::from("--no-commit")); }
    args.push(OsString::from("--end-of-options"));
    args.push(value);
    let mut outcomes = vec![step(ctx, StepKind::Merge, Some(label.clone()), &args, &[])];
    if squash && !no_commit && outcomes[0].step.status == StepStatus::Succeeded {
        match checks::has_staged_changes(ctx) {
            Ok(true) => {
                let mut commit = vec![OsString::from("commit")];
                if let Some(flag) = sign_flag(&ctx.write, StepKind::CommitSquash) { commit.push(OsString::from(flag)); }
                let input;
                if ctx.write.merge_squash_format == SquashFormat::GitSquashMsg {
                    commit.push(OsString::from("--no-edit"));
                    input = Vec::new();
                } else {
                    commit.extend([OsString::from("--file=-")]);
                    input = squash_message(target).into_bytes();
                }
                outcomes.push(step(ctx, StepKind::CommitSquash, Some(label), &commit, &input));
            }
            Ok(false) => {}
            Err(e) => {
                let (status, message) = match e.code {
                    ErrorCode::Timeout => (StepStatus::Cancelled, "已超时".to_owned()),
                    ErrorCode::Cancelled => (StepStatus::Cancelled, "已取消".to_owned()),
                    _ => (StepStatus::Failed, e.message),
                };
                outcomes.push(StepOutcome {
                    step: ActionStep { step: StepKind::CommitSquash, target: Some(label), status, message: Some(message) },
                    output: None,
                    started: false,
                });
            }
        }
    }
    Ok(finish(&outcomes))
}

fn rebase(ctx: &ActionCtx, target: &ResolvedTarget, ignore_date: bool) -> Result<ActionResult, AppError> {
    let value = target_arg(ctx, target)?;
    let mut args = vec![OsString::from("rebase")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::Rebase) { args.push(OsString::from(flag)); }
    if ignore_date { args.push(OsString::from("--ignore-date")); }
    args.push(OsString::from("--end-of-options"));
    args.push(value);
    let outcomes = vec![step(ctx, StepKind::Rebase, Some(target_label(target)), &args, &[])];
    Ok(finish(&outcomes))
}
