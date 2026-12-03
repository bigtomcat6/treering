//! Stash and worktree actions: create, apply, pop, drop, branch, reset the
//! uncommitted state, clean untracked files and restore a file from a revision.
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use super::{checks, error, finish, step, ActionCtx};
use crate::{session::{ResolvedAction, ResolvedStash}, types::*};

fn fail(code: ErrorCode, message: &str) -> AppError { error(code, message) }

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::StashPush { message, include_untracked } => push(ctx, message, *include_untracked),
        ResolvedAction::StashApply { stash, reinstate_index } => apply(ctx, stash, *reinstate_index, false),
        ResolvedAction::StashPop { stash, reinstate_index } => apply(ctx, stash, *reinstate_index, true),
        ResolvedAction::StashDrop { stash } => drop_stash(ctx, stash),
        ResolvedAction::StashBranch { stash, branch_name } => branch(ctx, stash, branch_name),
        ResolvedAction::ResetUncommitted { mode, head } => reset_uncommitted(ctx, *mode, head),
        ResolvedAction::CleanUntracked { directories } => clean(ctx, *directories),
        ResolvedAction::ResetFileToRevision { commit_oid, path } => reset_file(ctx, commit_oid, path),
        _ => Err(fail(ErrorCode::NotConfigured, "该动作尚未实现")),
    }
}

fn push(ctx: &ActionCtx, message: &str, include_untracked: bool) -> Result<ActionResult, AppError> {
    let mut args = vec![OsString::from("stash"), OsString::from("push")];
    if include_untracked { args.push(OsString::from("--include-untracked")); }
    if !message.is_empty() { args.push(OsString::from(format!("--message={message}"))); }
    // Standard whole-repository `stash push`, with no pathspec. `step` omits
    // the global literal-pathspecs mode for this fixed step so Git's internal
    // `:/` cleanup still removes what --include-untracked saves.
    Ok(finish(&[step(ctx, StepKind::Stash, None, &args, &[])]))
}

fn apply(ctx: &ActionCtx, stash: &ResolvedStash, reinstate_index: bool, pop: bool) -> Result<ActionResult, AppError> {
    checks::verify_stash(ctx, stash)?;
    let kind = if pop { StepKind::StashPop } else { StepKind::StashApply };
    let mut args = vec![OsString::from("stash"), OsString::from(if pop { "pop" } else { "apply" })];
    if reinstate_index { args.push(OsString::from("--index")); }
    args.extend([OsString::from("--end-of-options"), OsString::from(&stash.selector)]);
    Ok(finish(&[step(ctx, kind, Some(stash.selector.clone()), &args, &[])]))
}

fn drop_stash(ctx: &ActionCtx, stash: &ResolvedStash) -> Result<ActionResult, AppError> {
    checks::verify_stash(ctx, stash)?;
    let args = vec![OsString::from("stash"), OsString::from("drop"), OsString::from("--end-of-options"), OsString::from(&stash.selector)];
    Ok(finish(&[step(ctx, StepKind::StashDrop, Some(stash.selector.clone()), &args, &[])]))
}

fn branch(ctx: &ActionCtx, stash: &ResolvedStash, name: &str) -> Result<ActionResult, AppError> {
    checks::verify_stash(ctx, stash)?;
    checks::check_branch_name(ctx, name)?;
    let args = vec![
        OsString::from("stash"), OsString::from("branch"), OsString::from("--end-of-options"),
        OsString::from(name), OsString::from(&stash.selector),
    ];
    Ok(finish(&[step(ctx, StepKind::StashBranch, Some(stash.selector.clone()), &args, &[])]))
}

fn reset_uncommitted(ctx: &ActionCtx, mode: UncommittedResetMode, head: &HeadState) -> Result<ActionResult, AppError> {
    if checks::head_commit(ctx)?.is_none() {
        return Err(fail(ErrorCode::InvalidRequest, "HEAD 无提交，无法重置未提交改动"));
    }
    // Reset moves whatever HEAD names now; it must still be the exact snapshot
    // HEAD, not merely some commit.
    checks::verify_head(ctx, head)?;
    let name = match mode { UncommittedResetMode::Mixed => "mixed", UncommittedResetMode::Hard => "hard" };
    let mut args = vec![OsString::from("reset"), OsString::from(format!("--{name}"))];
    if mode == UncommittedResetMode::Hard {
        let oid = head.oid.as_deref().ok_or_else(|| fail(ErrorCode::InvalidRequest, "HEAD 无提交，无法重置未提交改动"))?;
        args.extend(["--no-recurse-submodules".into(), OsString::from(oid)]);
        checks::verify_hard_reset_destination(ctx, oid)?;
    } else {
        args.push("HEAD".into());
    }
    args.push("--".into());
    Ok(finish(&[step(ctx, StepKind::Reset, Some("HEAD".into()), &args, &[])]))
}

fn clean(ctx: &ActionCtx, directories: bool) -> Result<ActionResult, AppError> {
    if checks::head_commit(ctx)?.is_none() {
        return Err(fail(ErrorCode::InvalidRequest, "HEAD 无提交，无法清理未跟踪文件"));
    }
    let mut args = vec![OsString::from("clean"), OsString::from("--force")];
    if directories { args.push(OsString::from("-d")); }
    Ok(finish(&[step(ctx, StepKind::Clean, None, &args, &[])]))
}

/// Working-tree-only restore. `git restore --worktree` never touches the
/// index, so staged entries for this path survive even when the file is also
/// staged. The exact raw path is validated by core before Git sees it.
fn reset_file(ctx: &ActionCtx, commit_oid: &str, path: &[u8]) -> Result<ActionResult, AppError> {
    checks::verify_commit(ctx, commit_oid)?;
    crate::git::existing_reset_destination(&ctx.repo.root, path)?;
    let args = vec![
        OsString::from("restore"), OsString::from("--worktree"), OsString::from("--no-overlay"),
        OsString::from("--no-recurse-submodules"),
        OsString::from("--source"), OsString::from(commit_oid), OsString::from("--"),
        OsString::from_vec(path.to_vec()),
    ];
    let target = OsString::from_vec(path.to_vec()).to_string_lossy().into_owned();
    Ok(finish(&[step(ctx, StepKind::ResetFile, Some(target), &args, &[])]))
}
