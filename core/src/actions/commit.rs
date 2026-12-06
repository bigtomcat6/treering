//! Commit actions: detached checkout, cherry-pick, revert, drop and reset.
use std::ffi::OsString;

use super::{checks, error, finish, sign_flag, step, ActionCtx};
use crate::{session::ResolvedAction, types::*};

fn fail(code: ErrorCode, message: &str) -> AppError { error(code, message) }

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::CheckoutCommit { oid } => checkout_commit(ctx, oid),
        ResolvedAction::CherryPick { oid, parent_index, record_origin, no_commit } => {
            cherry_pick(ctx, oid, *parent_index, *record_origin, *no_commit)
        }
        ResolvedAction::Revert { oid, parent_index } => revert(ctx, oid, *parent_index),
        ResolvedAction::DropCommit { oid, head } => drop_commit(ctx, oid, head),
        ResolvedAction::ResetBranch { oid, mode, head } => reset(ctx, oid, *mode, head),
        _ => Err(fail(ErrorCode::NotConfigured, "该动作尚未实现")),
    }
}

/// Merge commits require a 1-based mainline; ordinary commits must leave it
/// unset. The count comes from the object itself, never from the snapshot.
fn check_parent_index(ctx: &ActionCtx, oid: &str, parent_index: Option<u8>) -> Result<(), AppError> {
    let parents = checks::parent_count(ctx, oid)?;
    match (parents, parent_index) {
        (0 | 1, None) => Ok(()),
        (0 | 1, Some(_)) => Err(fail(ErrorCode::InvalidRequest, "普通提交不能指定 parentIndex")),
        (count, Some(index)) if usize::from(index) <= count => Ok(()),
        (_, Some(_)) => Err(fail(ErrorCode::InvalidRequest, "parentIndex 超出父提交数量")),
        (_, None) => Err(fail(ErrorCode::InvalidRequest, "合并提交必须指定 parentIndex")),
    }
}

fn checkout_commit(ctx: &ActionCtx, oid: &str) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, oid)?;
    let args = vec![OsString::from("switch"), OsString::from("--detach"), OsString::from("--end-of-options"), OsString::from(oid)];
    let outcomes = vec![step(ctx, StepKind::Checkout, Some(oid.to_owned()), &args, &[])];
    Ok(finish(&outcomes))
}

fn cherry_pick(ctx: &ActionCtx, oid: &str, parent_index: Option<u8>, record_origin: bool, no_commit: bool) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, oid)?;
    check_parent_index(ctx, oid, parent_index)?;
    let mut args = vec![OsString::from("cherry-pick")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::CherryPick) { args.push(OsString::from(flag)); }
    if no_commit { args.push(OsString::from("--no-commit")); }
    if record_origin { args.push(OsString::from("-x")); }
    if let Some(index) = parent_index { args.extend([OsString::from("--mainline"), OsString::from(index.to_string())]); }
    args.extend([OsString::from("--end-of-options"), OsString::from(oid)]);
    let mut result = finish(&[step(ctx, StepKind::CherryPick, Some(oid.to_owned()), &args, &[])]);
    if no_commit && result.status == ActionStatus::Succeeded {
        result.notices.push(Warning {
            code: "cherryPickNoCommit".into(),
            message: "改动已应用到工作区和暂存区，请提交".into(),
        });
    }
    Ok(result)
}

fn revert(ctx: &ActionCtx, oid: &str, parent_index: Option<u8>) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, oid)?;
    check_parent_index(ctx, oid, parent_index)?;
    let mut args = vec![OsString::from("revert")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::Revert) { args.push(OsString::from(flag)); }
    args.push(OsString::from("--no-edit"));
    if let Some(index) = parent_index { args.extend([OsString::from("--mainline"), OsString::from(index.to_string())]); }
    args.extend([OsString::from("--end-of-options"), OsString::from(oid)]);
    let outcomes = vec![step(ctx, StepKind::Revert, Some(oid.to_owned()), &args, &[])];
    Ok(finish(&outcomes))
}

fn drop_commit(ctx: &ActionCtx, oid: &str, head: &HeadState) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, oid)?;
    // The drop rewrites whatever HEAD is now; bind the exact full HEAD OID and
    // attached branch from the snapshot, not a re-read.
    checks::verify_head(ctx, head)?;
    if checks::head_commit(ctx)?.is_none() {
        return Err(fail(ErrorCode::InvalidRequest, "HEAD 无提交，无法丢弃提交"));
    }
    match checks::parent_count(ctx, oid)? {
        0 => return Err(fail(ErrorCode::InvalidRequest, "根提交不能丢弃")),
        1 => {}
        _ => return Err(fail(ErrorCode::InvalidRequest, "合并提交不能丢弃")),
    }
    if !checks::is_ancestor_of_head(ctx, oid)? {
        return Err(fail(ErrorCode::InvalidRequest, "只能丢弃 HEAD 的祖先提交"));
    }
    // A plain rebase replay flattens merges and can lose their merge-only
    // changes. Refuse rather than silently changing what the range means.
    if checks::has_merge_after(ctx, oid)? {
        return Err(fail(ErrorCode::InvalidRequest, "丢弃提交会改写其后的合并提交，无法安全重放"));
    }
    let onto = format!("{oid}^");
    let mut args = vec![OsString::from("rebase")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::DropCommit) { args.push(OsString::from(flag)); }
    args.extend([OsString::from("--onto"), OsString::from(onto), OsString::from(oid)]);
    let outcomes = vec![step(ctx, StepKind::DropCommit, Some(oid.to_owned()), &args, &[])];
    Ok(finish(&outcomes))
}

fn reset(ctx: &ActionCtx, oid: &str, mode: ResetMode, head: &HeadState) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, oid)?;
    // The reset moves whatever HEAD names now; it must still be the head the
    // user saw when the action was bound to the snapshot.
    checks::verify_head(ctx, head)?;
    let name = match mode { ResetMode::Soft => "soft", ResetMode::Mixed => "mixed", ResetMode::Hard => "hard" };
    let mut args = vec![OsString::from("reset"), OsString::from(format!("--{name}"))];
    if mode == ResetMode::Hard {
        args.push("--no-recurse-submodules".into());
        checks::verify_hard_reset_destination(ctx, oid)?;
    }
    args.extend([OsString::from(oid), OsString::from("--")]);
    let outcomes = vec![step(ctx, StepKind::Reset, Some(oid.to_owned()), &args, &[])];
    Ok(finish(&outcomes))
}
