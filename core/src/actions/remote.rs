//! Remote actions shared by fetch, fetch-into-local-branch, pull and the later
//! SP3 push/delete/remote-management tasks.
use std::{ffi::OsString, os::unix::ffi::OsStringExt, time::Instant};

use super::{checks, error, finish, net_step, ref_target, sign_flag, step, ActionCtx, SquashFormat, StepOutcome};
use crate::{
    git::{display_bytes, strict_failed, strict_run, Budget, ProcessOutput},
    session::{ResolvedAction, ResolvedRef},
    types::*,
};

const REMOTE_CAP: usize = 1024 * 1024;
const REMOTE_SECONDS: u64 = 10;

fn query(ctx: &ActionCtx, values: &[&str]) -> Result<ProcessOutput, AppError> {
    let seconds = ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(REMOTE_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    let args = values.iter().map(OsString::from).collect::<Vec<_>>();
    let budget = Budget::with_duration(seconds);
    strict_run(ctx.reads, ctx.git, ctx.repo, &args, &[], REMOTE_CAP, seconds.as_secs().max(1), &budget)
}

/// Reads the current remote names from the repository-local config. Names are
/// raw bytes so an action can compare them byte-for-byte with its request.
pub(crate) fn live_remotes(ctx: &ActionCtx) -> Result<Vec<Vec<u8>>, AppError> {
    let out = query(ctx, &["config", "--local", "--name-only", "-z", "--get-regexp", r"^remote\..*\.(url|fetch)$"])?;
    match out.status {
        0 => parse_remote_names(&out.stdout),
        1 if out.stdout.is_empty() && out.stderr.is_empty() => Ok(vec![]),
        _ => Err(strict_failed(&out)),
    }
}

fn parse_remote_names(bytes: &[u8]) -> Result<Vec<Vec<u8>>, AppError> {
    let malformed = || error(ErrorCode::ParseError, "无法解析远程列表");
    let mut names: Vec<Vec<u8>> = Vec::new();
    for record in bytes.split(|byte| *byte == 0) {
        if record.is_empty() { continue; }
        let rest = record.strip_prefix(b"remote.").ok_or_else(malformed)?;
        let dot = rest.iter().rposition(|byte| *byte == b'.').ok_or_else(malformed)?;
        let (name, suffix) = rest.split_at(dot);
        if name.is_empty() || !matches!(&suffix[1..], b"url" | b"fetch") { return Err(malformed()); }
        if !names.iter().any(|seen| seen.as_slice() == name) { names.push(name.to_vec()); }
    }
    Ok(names)
}

pub(crate) fn require_remote(remotes: &[Vec<u8>], name: &str) -> Result<Vec<u8>, AppError> {
    remotes.iter().find(|remote| remote.as_slice() == name.as_bytes()).cloned()
        .ok_or_else(|| error(ErrorCode::InvalidRequest, "未知的远程"))
}

/// Validates every requested name against the live local configuration before
/// the action performs any step. Duplicate names collapse to their first
/// position; the configured remote table itself is never capped.
pub(super) fn select_remotes(ctx: &ActionCtx, names: &[String]) -> Result<Vec<Vec<u8>>, AppError> {
    let remotes = live_remotes(ctx)?;
    let mut selected: Vec<Vec<u8>> = Vec::new();
    for name in names {
        if selected.iter().any(|seen| seen.as_slice() == name.as_bytes()) { continue; }
        selected.push(require_remote(&remotes, name)?);
    }
    Ok(selected)
}

/// Splits a remote-tracking reference at the longest configured remote name.
/// `origin` and `origin/sub` can coexist: `refs/remotes/origin/sub/x` belongs
/// to `origin/sub`, never to `origin`.
pub(crate) fn split_tracking(remotes: &[Vec<u8>], raw: &[u8]) -> Result<(Vec<u8>, Vec<u8>), AppError> {
    let rest = raw.strip_prefix(b"refs/remotes/").ok_or_else(|| error(ErrorCode::InvalidRef, "引用不是远程跟踪分支"))?;
    let index = crate::git::remote_of(remotes, raw).ok_or_else(|| error(ErrorCode::InvalidRef, "引用不属于已知远程"))?;
    let remote = remotes[index].clone();
    let branch = &rest[remote.len() + 1..];
    if branch.is_empty() { return Err(error(ErrorCode::InvalidRef, "远程分支名为空")); }
    Ok((remote, branch.to_vec()))
}

pub(crate) fn validate_url(url: &str) -> Result<(), AppError> {
    if url.is_empty() || url.len() > 2048 || url.starts_with('-') || url.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(error(ErrorCode::InvalidRequest, "URL 不合法"));
    }
    Ok(())
}

pub(crate) fn check_remote_name(ctx: &ActionCtx, name: &str) -> Result<(), AppError> {
    checks::validate_new_name(name)?;
    let full = format!("refs/remotes/{name}/x");
    let out = query(ctx, &["check-ref-format", &full])?;
    if out.status != 0 { return Err(error(ErrorCode::InvalidName, "远程名不合法")); }
    Ok(())
}

/// #507 preflight: a requested remote is missing the commit when none of its
/// remote-tracking references contains it. Refs that do not belong to a
/// configured remote are ignored here; a target remote ref still goes through
/// `split_tracking` and remains `InvalidRef`.
pub(crate) fn remotes_missing_commit(ctx: &ActionCtx, remotes: &[Vec<u8>], commit: &str) -> Result<Vec<String>, AppError> {
    let known = live_remotes(ctx)?;
    let contains = format!("--contains={commit}");
    let out = query(ctx, &["for-each-ref", contains.as_str(), "--format=%(refname)", "refs/remotes/"])?;
    if out.status != 0 { return Err(strict_failed(&out)); }
    let mut containing: Vec<Vec<u8>> = Vec::new();
    for raw in out.stdout.split(|byte| *byte == b'\n') {
        if raw.is_empty() { continue; }
        let Ok((remote, _)) = split_tracking(&known, raw) else { continue; };
        if !containing.iter().any(|seen| seen == &remote) { containing.push(remote); }
    }
    let mut missing = Vec::new();
    for remote in remotes {
        if containing.iter().any(|seen| seen == remote) { continue; }
        let name = std::str::from_utf8(remote).map_err(|_| error(ErrorCode::ParseError, "无法显示远程名"))?;
        missing.push(name.to_owned());
    }
    Ok(missing)
}

fn push_branch(ctx: &ActionCtx, r: &ResolvedRef, remotes: &[String], set_upstream: bool, mode: PushMode) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    let selected = select_remotes(ctx, remotes)?;
    let name = r.short.as_encoded_bytes().to_vec();
    let mut refspec = b"refs/heads/".to_vec();
    refspec.extend_from_slice(&name);
    refspec.extend_from_slice(b":refs/heads/");
    refspec.extend_from_slice(&name);
    let mut outcomes = Vec::new();
    for remote in selected {
        let mut args = vec![OsString::from("push")];
        if set_upstream { args.push(OsString::from("--set-upstream")); }
        match mode {
            PushMode::Normal => {}
            PushMode::Force => args.push(OsString::from("--force")),
            PushMode::ForceWithLease => args.push(OsString::from("--force-with-lease")),
        }
        args.push(OsString::from("--end-of-options"));
        args.push(OsString::from_vec(remote));
        args.push(OsString::from_vec(refspec.clone()));
        let outcome = net_step(ctx, StepKind::PushBranch, Some(ref_target(r)), &args, &[]);
        let stop = outcome.step.status != StepStatus::Succeeded;
        outcomes.push(outcome);
        if stop { break; }
    }
    Ok(finish(&outcomes))
}

fn push_tag(ctx: &ActionCtx, r: &ResolvedRef, remotes: &[String], skip_remote_check: bool) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    let selected = select_remotes(ctx, remotes)?;
    push_tag_target(ctx, &ref_target(r), r.short.as_encoded_bytes(), &r.oid, &r.object_oid, &selected, skip_remote_check)
}

/// Shared by `pushTag` and `addTag.pushToRemote`. The caller has already
/// validated the tag identity and selected remote names. `object_oid` is the
/// immutable tag/commit object to push; the refspec names it directly so a
/// local `refs/tags/...` move between resolution and the network step cannot
/// redirect which object reaches the fully qualified destination.
pub(super) fn push_tag_target(ctx: &ActionCtx, tag_display: &str, tag_name: &[u8], commit: &str, object_oid: &str, selected: &[Vec<u8>], skip_remote_check: bool) -> Result<ActionResult, AppError> {
    validate_oid(object_oid, ctx.repo.format)
        .map_err(|_| error(ErrorCode::InvalidOid, "标签对象标识不合法"))?;
    if !skip_remote_check {
        let missing = remotes_missing_commit(ctx, selected, commit)?;
        if !missing.is_empty() {
            return Ok(ActionResult {
                status: ActionStatus::ConfirmationRequired,
                steps: vec![],
                confirmation: Some(Confirmation::PushTagCommitNotOnRemote {
                    tag: tag_display.to_owned(), remotes: missing, object_oid: object_oid.to_owned(),
                }),
                notices: vec![],
                refresh: false,
            });
        }
    }
    let mut refspec = object_oid.as_bytes().to_vec();
    // A bare hex source can match a ref named after the OID before Git tries
    // object lookup. ^{object} forces lookup without peeling an annotated tag.
    refspec.extend_from_slice(b"^{object}:refs/tags/");
    refspec.extend_from_slice(tag_name);
    let mut outcomes = Vec::new();
    for remote in selected {
        let args = vec![
            OsString::from("push"), OsString::from("--end-of-options"),
            OsString::from_vec(remote.clone()), OsString::from_vec(refspec.clone()),
        ];
        let outcome = net_step(ctx, StepKind::PushTag, Some(tag_display.to_owned()), &args, &[]);
        let stop = outcome.step.status != StepStatus::Succeeded;
        outcomes.push(outcome);
        if stop { break; }
    }
    Ok(finish(&outcomes))
}

fn contains_ascii_case_insensitive(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() { return true; }
    let lowered = haystack.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    lowered.windows(needle.len()).any(|window| window == needle)
}

/// Deletes one remote branch. A `remote ref does not exist` rejection falls
/// back to deleting the local remote-tracking ref and reports success with a
/// notice; any other rejection stays failed.
pub(super) fn delete_remote_branch_step(ctx: &ActionCtx, remote: &[u8], branch: &[u8], target: String) -> (Vec<StepOutcome>, Option<Warning>) {
    let mut refspec = b"refs/heads/".to_vec();
    refspec.extend_from_slice(branch);
    let args = vec![
        OsString::from("push"), OsString::from("--delete"), OsString::from("--end-of-options"),
        OsString::from_vec(remote.to_vec()), OsString::from_vec(refspec),
    ];
    let outcome = net_step(ctx, StepKind::DeleteRemoteBranch, Some(target.clone()), &args, &[]);
    if outcome.step.status == StepStatus::Failed && outcome.output.as_ref().is_some_and(|out| {
        contains_ascii_case_insensitive(&out.stderr, b"remote ref does not exist")
            || contains_ascii_case_insensitive(&out.stdout, b"remote ref does not exist")
    }) {
        let mut tracking = remote.to_vec();
        tracking.push(b'/');
        tracking.extend_from_slice(branch);
        let args = vec![
            OsString::from("branch"), OsString::from("--delete"), OsString::from("--remotes"),
            OsString::from("--end-of-options"), OsString::from_vec(tracking),
        ];
        let fallback = step(ctx, StepKind::DeleteTrackingBranch, Some(target), &args, &[]);
        let notice = (fallback.step.status == StepStatus::Succeeded).then(|| Warning {
            code: "remoteBranchAlreadyDeleted".into(),
            message: "远程上已没有该分支，已删除本地的远程跟踪分支".into(),
        });
        return (vec![outcome, fallback], notice);
    }
    (vec![outcome], None)
}

fn delete_remote_branch(ctx: &ActionCtx, remote_ref: &ResolvedRef) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, remote_ref)?;
    let remotes = live_remotes(ctx)?;
    let (remote, branch) = split_tracking(&remotes, &remote_ref.raw)?;
    let (outcomes, notice) = delete_remote_branch_step(ctx, &remote, &branch, ref_target(remote_ref));
    let mut result = finish(&outcomes);
    if let Some(notice) = notice { result.notices.push(notice); }
    Ok(result)
}

pub(super) struct PullPlan {
    remote: Vec<u8>, branch: Vec<u8>, target: String, no_fast_forward: bool, squash: bool,
}

/// Verifies the remote-tracking reference and resolves the remote/branch split
/// before the caller changes the working tree.
pub(super) fn prepare_pull(ctx: &ActionCtx, remote_ref: &ResolvedRef, no_fast_forward: bool, squash: bool) -> Result<PullPlan, AppError> {
    checks::verify_ref(ctx, remote_ref)?;
    let remotes = live_remotes(ctx)?;
    let (remote, branch) = split_tracking(&remotes, &remote_ref.raw)?;
    Ok(PullPlan { remote, branch, target: ref_target(remote_ref), no_fast_forward, squash })
}

pub(super) fn run_pull(ctx: &ActionCtx, plan: PullPlan) -> Vec<StepOutcome> {
    let mut args = vec![OsString::from("pull")];
    if let Some(flag) = sign_flag(&ctx.write, StepKind::Pull) { args.push(OsString::from(flag)); }
    if plan.squash { args.push(OsString::from("--squash")); }
    else if plan.no_fast_forward { args.push(OsString::from("--no-ff")); }
    args.push(OsString::from("--end-of-options"));
    args.push(OsString::from_vec(plan.remote.clone()));
    let mut refspec = b"refs/heads/".to_vec();
    refspec.extend_from_slice(&plan.branch);
    args.push(OsString::from_vec(refspec));
    let mut outcomes = vec![net_step(ctx, StepKind::Pull, Some(plan.target.clone()), &args, &[])];
    if plan.squash && outcomes[0].step.status == StepStatus::Succeeded {
        if let Some(outcome) = squash_commit(ctx, &plan) { outcomes.push(outcome); }
    }
    outcomes
}

/// Pull-squash follows the same staged-change gate as SP1 merge-squash; a
/// changed target is committed only when the pull actually staged something.
fn squash_commit(ctx: &ActionCtx, plan: &PullPlan) -> Option<StepOutcome> {
    match checks::has_staged_changes(ctx) {
        Ok(true) => {
            let mut commit = vec![OsString::from("commit")];
            if let Some(flag) = sign_flag(&ctx.write, StepKind::CommitSquash) { commit.push(OsString::from(flag)); }
            let input;
            if ctx.write.pull_squash_format == SquashFormat::GitSquashMsg {
                commit.push(OsString::from("--no-edit"));
                input = Vec::new();
            } else {
                commit.push(OsString::from("--file=-"));
                input = format!("Merge branch '{}/{}'", display_bytes(&plan.remote).0, display_bytes(&plan.branch).0).into_bytes();
            }
            Some(super::step(ctx, StepKind::CommitSquash, Some(plan.target.clone()), &commit, &input))
        }
        Ok(false) => None,
        Err(e) => {
            let (status, message) = match e.code {
                ErrorCode::Timeout => (StepStatus::Cancelled, "已超时".to_owned()),
                ErrorCode::Cancelled => (StepStatus::Cancelled, "已取消".to_owned()),
                _ => (StepStatus::Failed, e.message),
            };
            Some(StepOutcome {
                step: ActionStep { step: StepKind::CommitSquash, target: Some(plan.target.clone()), status, message: Some(message) },
                output: None,
                started: false,
            })
        }
    }
}

fn fetch_into_local_branch(ctx: &ActionCtx, remote_ref: &ResolvedRef, local_branch_name: &str, force: bool) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, remote_ref)?;
    checks::check_branch_name(ctx, local_branch_name)?;
    let remotes = live_remotes(ctx)?;
    let (remote, branch) = split_tracking(&remotes, &remote_ref.raw)?;
    let mut args = vec![OsString::from("fetch")];
    if force { args.push(OsString::from("--force")); }
    args.push(OsString::from("--end-of-options"));
    args.push(OsString::from_vec(remote));
    let mut refspec = b"refs/heads/".to_vec();
    refspec.extend_from_slice(&branch);
    refspec.extend_from_slice(b":refs/heads/");
    refspec.extend_from_slice(local_branch_name.as_bytes());
    args.push(OsString::from_vec(refspec));
    let outcome = net_step(ctx, StepKind::FetchIntoLocalBranch, Some(local_branch_name.to_owned()), &args, &[]);
    Ok(finish(&[outcome]))
}

enum UrlEdit { Unchanged, Add(String), Replace(Vec<u8>, String), Unset(Vec<u8>) }

/// Plans one URL list without modifying it. Only the first value can be edited;
/// a duplicated first value cannot be replaced uniquely, and deleting the last
/// fetch URL would leave Git without any fetch target. Push URLs may fall back
/// to the fetch list, so deleting the last one is allowed.
fn plan_url_edit(current: &[Vec<u8>], requested: Option<&str>, fetch: bool) -> Result<UrlEdit, AppError> {
    match requested {
        None => {
            if current.is_empty() { return Ok(UrlEdit::Unchanged); }
            let first = &current[0];
            if current.iter().filter(|item| item.as_slice() == first.as_slice()).count() != 1 {
                return Err(error(ErrorCode::InvalidRequest, "首个 URL 重复，无法单独替换"));
            }
            if fetch && current.iter().all(|value| value == first) {
                return Err(error(ErrorCode::InvalidRequest, "不能删除最后一个 fetch URL"));
            }
            Ok(UrlEdit::Unset(first.clone()))
        }
        Some(value) => {
            if current.is_empty() { return Ok(UrlEdit::Add(value.to_owned())); }
            if current[0].as_slice() == value.as_bytes() { return Ok(UrlEdit::Unchanged); }
            if current.iter().filter(|item| item.as_slice() == current[0].as_slice()).count() != 1 {
                return Err(error(ErrorCode::InvalidRequest, "首个 URL 重复，无法单独替换"));
            }
            Ok(UrlEdit::Replace(current[0].clone(), value.to_owned()))
        }
    }
}

/// Maps the explicit wire intent to an exact-value edit plan.
fn plan_intent(current: &[Vec<u8>], intent: &UrlIntent, fetch: bool) -> Result<UrlEdit, AppError> {
    match intent {
        UrlIntent::Unchanged {} => Ok(UrlEdit::Unchanged),
        UrlIntent::Replace { value } => {
            validate_url(value)?;
            plan_url_edit(current, Some(value), fetch)
        }
        UrlIntent::Clear {} => plan_url_edit(current, None, fetch),
    }
}

/// The resulting ordered URL list for a plan, without touching config.
fn planned_values(current: &[Vec<u8>], edit: &UrlEdit) -> Vec<Vec<u8>> {
    match edit {
        UrlEdit::Unchanged => current.to_vec(),
        UrlEdit::Add(value) => {
            let mut values = current.to_vec();
            values.push(value.as_bytes().to_vec());
            values
        }
        UrlEdit::Replace(old, value) => current.iter().map(|item| {
            if item == old { value.as_bytes().to_vec() } else { item.clone() }
        }).collect(),
        UrlEdit::Unset(old) => current.iter().filter(|item| *item != old).cloned().collect(),
    }
}

/// Adds one exact value through the staging file. `--no-includes` keeps the
/// write path from resolving or executing an included file.
fn stage_add(ctx: &ActionCtx, path: &std::path::Path, key: &str, value: &str) -> Result<(), AppError> {
    let mut values = vec![OsString::from("--no-includes"), OsString::from("--add"), OsString::from("--end-of-options"), OsString::from(key), OsString::from(value)];
    let seconds = ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(REMOTE_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    let mut args = vec![OsString::from("config"), OsString::from("--file"), path.as_os_str().to_owned()];
    args.append(&mut values);
    let budget = Budget::with_duration(seconds);
    let out = strict_run(ctx.reads, ctx.git, ctx.repo, &args, &[], REMOTE_CAP, seconds.as_secs().max(1), &budget)
        .map_err(|e| match e.code {
            ErrorCode::Timeout => error(ErrorCode::Timeout, "动作已超时"),
            ErrorCode::Cancelled => error(ErrorCode::Cancelled, "动作已取消"),
            ErrorCode::Busy => error(ErrorCode::Busy, "Git 正在忙"),
            _ => error(ErrorCode::GitFailed, "无法写入仓库配置"),
        })?;
    if out.status != 0 || !out.stderr.is_empty() {
        return Err(error(ErrorCode::GitFailed, "无法写入仓库配置"));
    }
    Ok(())
}

/// Replaces/removes only the exact first value through the staging file.
fn stage_edit(ctx: &ActionCtx, path: &std::path::Path, key: &str, edit: &UrlEdit, value: Option<&str>) -> Result<(), AppError> {
    let seconds = ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(REMOTE_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    let mut args = vec![OsString::from("config"), OsString::from("--file"), path.as_os_str().to_owned()];
    match edit {
        UrlEdit::Unchanged => return Ok(()),
        UrlEdit::Add(value) => {
            args.extend([OsString::from("--no-includes"), OsString::from("--add"), OsString::from("--end-of-options"), OsString::from(key), OsString::from(value)]);
        }
        UrlEdit::Replace(current, _) => {
            args.extend([
                OsString::from("--no-includes"), OsString::from("--fixed-value"), OsString::from("--replace-all"),
                OsString::from("--end-of-options"), OsString::from(key), OsString::from(value.unwrap_or_default()),
                OsString::from_vec(current.clone()),
            ]);
        }
        UrlEdit::Unset(current) => {
            args.extend([
                OsString::from("--no-includes"), OsString::from("--fixed-value"), OsString::from("--unset-all"),
                OsString::from("--end-of-options"), OsString::from(key), OsString::from_vec(current.clone()),
            ]);
        }
    }
    let budget = Budget::with_duration(seconds);
    let out = strict_run(ctx.reads, ctx.git, ctx.repo, &args, &[], REMOTE_CAP, seconds.as_secs().max(1), &budget)
        .map_err(|e| match e.code {
            ErrorCode::Timeout => error(ErrorCode::Timeout, "动作已超时"),
            ErrorCode::Cancelled => error(ErrorCode::Cancelled, "动作已取消"),
            ErrorCode::Busy => error(ErrorCode::Busy, "Git 正在忙"),
            _ => error(ErrorCode::GitFailed, "无法写入仓库配置"),
        })?;
    if out.status != 0 || !out.stderr.is_empty() {
        return Err(error(ErrorCode::GitFailed, "无法写入仓库配置"));
    }
    Ok(())
}

fn remote_key_is(name: &str, entry: &crate::git::config::ConfigEntry, key: &[u8]) -> bool {
    entry.section == b"remote" && entry.subsection.as_deref() == Some(name.as_bytes()) && entry.name == key
}

fn verify_added(before: &[crate::git::config::ConfigEntry], after: &[crate::git::config::ConfigEntry], name: &str, url: &str, push_url: Option<&str>) -> Result<(), AppError> {
    let ours = |entry: &crate::git::config::ConfigEntry| {
        entry.section == b"remote" && entry.subsection.as_deref() == Some(name.as_bytes())
    };
    let before_unrelated: Vec<_> = before.iter().filter(|entry| !ours(entry)).cloned().collect();
    let after_unrelated: Vec<_> = after.iter().filter(|entry| !ours(entry)).cloned().collect();
    if before_unrelated != after_unrelated {
        return Err(error(ErrorCode::GitFailed, "仓库配置写入未能保留原有内容"));
    }
    let urls: Vec<_> = after.iter().filter(|e| remote_key_is(name, e, b"url")).filter_map(|e| e.value.clone()).collect();
    let pushes: Vec<_> = after.iter().filter(|e| remote_key_is(name, e, b"pushurl")).filter_map(|e| e.value.clone()).collect();
    let fetches: Vec<_> = after.iter().filter(|e| remote_key_is(name, e, b"fetch")).filter_map(|e| e.value.clone()).collect();
    let refspec = format!("+refs/heads/*:refs/remotes/{name}/*");
    let expected_push = push_url.map(|value| vec![value.as_bytes().to_vec()]).unwrap_or_default();
    if urls != vec![url.as_bytes().to_vec()] || pushes != expected_push || fetches != vec![refspec.into_bytes()] {
        return Err(error(ErrorCode::GitFailed, "仓库配置写入结果与请求不一致"));
    }
    Ok(())
}

fn verify_edited(before: &[crate::git::config::ConfigEntry], after: &[crate::git::config::ConfigEntry], name: &str, url: &[Vec<u8>], push_url: &[Vec<u8>]) -> Result<(), AppError> {
    let ours = |entry: &crate::git::config::ConfigEntry| {
        entry.section == b"remote" && entry.subsection.as_deref() == Some(name.as_bytes()) && matches!(entry.name.as_slice(), b"url" | b"pushurl")
    };
    let before_unrelated: Vec<_> = before.iter().filter(|entry| !ours(entry)).cloned().collect();
    let after_unrelated: Vec<_> = after.iter().filter(|entry| !ours(entry)).cloned().collect();
    if before_unrelated != after_unrelated {
        return Err(error(ErrorCode::GitFailed, "仓库配置写入未能保留原有内容"));
    }
    let actual_urls: Vec<_> = after.iter().filter(|e| remote_key_is(name, e, b"url")).filter_map(|e| e.value.clone()).collect();
    let actual_pushes: Vec<_> = after.iter().filter(|e| remote_key_is(name, e, b"pushurl")).filter_map(|e| e.value.clone()).collect();
    if actual_urls != url || actual_pushes != push_url {
        return Err(error(ErrorCode::GitFailed, "仓库配置写入结果与请求不一致"));
    }
    Ok(())
}

fn add_remote(ctx: &ActionCtx, name: &str, url: &str, push_url: Option<&str>, fetch: bool) -> Result<ActionResult, AppError> {
    check_remote_name(ctx, name)?;
    validate_url(url)?;
    if let Some(push_url) = push_url { validate_url(push_url)?; }
    let lock = crate::remote_config::ConfigLock::acquire(ctx.repo)?;
    let main = crate::remote_config::read_main_config(ctx.repo)?;
    let entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, &main.path, ctx.deadline)?;
    crate::remote_config::ensure_unused(ctx.reads, ctx.git, ctx.repo, &main, &entries, name.as_bytes(), ctx.deadline)?;
    check_effective_remote_keys(ctx, &main, &[name], false)?;
    let mut stage = crate::remote_config::ConfigStage::create(ctx.repo)?;
    stage.write_bytes(&main.bytes)?;
    let result: Result<(), AppError> = (|| {
        stage_add(ctx, stage.path(), &format!("remote.{name}.url"), url)?;
        stage.staged()?;
        stage_add(ctx, stage.path(), &format!("remote.{name}.fetch"), &format!("+refs/heads/*:refs/remotes/{name}/*"))?;
        stage.staged()?;
        if let Some(push_url) = push_url {
            stage_add(ctx, stage.path(), &format!("remote.{name}.pushurl"), push_url)?;
            stage.staged()?;
        }
        let staged_entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, stage.path(), ctx.deadline)?;
        verify_added(&entries, &staged_entries, name, url, push_url)?;
        stage.install(ctx.repo, &main, &lock)
    })();
    if let Err(e) = result {
        return Ok(finish(&[StepOutcome {
            step: ActionStep { step: StepKind::AddRemote, target: Some(name.to_owned()), status: StepStatus::Failed, message: Some(e.message) },
            output: None,
            started: false,
        }]));
    }
    // Installing the URL can activate conditional includes. Recheck the fetch
    // target under its native environment while the added remote is still locked.
    let fetch_check = if fetch {
        check_effective_remote_keys(ctx, &main, &[name], true)
            .and_then(|()| resolved_remote_url(ctx, name, true))
            .and_then(|actual| {
                if actual.as_slice() == url.as_bytes() { Ok(()) }
                else { Err(error(ErrorCode::GitFailed, "无法确认新增远程的抓取地址")) }
            })
    } else {
        Ok(())
    };
    drop(lock);
    let mut outcomes = vec![StepOutcome {
        step: ActionStep { step: StepKind::AddRemote, target: Some(name.to_owned()), status: StepStatus::Succeeded, message: None },
        output: None, started: true,
    }];
    if push_url.is_some() {
        outcomes.push(StepOutcome {
            step: ActionStep { step: StepKind::SetPushUrl, target: Some(name.to_owned()), status: StepStatus::Succeeded, message: None },
            output: None, started: false,
        });
    }
    if fetch {
        if let Err(e) = fetch_check {
            outcomes.push(preflight_failure(e, StepKind::Fetch, Some(name.to_owned()), "无法确认新增远程的抓取地址，未执行抓取"));
        } else {
            let args = vec![OsString::from("fetch"), OsString::from("--end-of-options"), OsString::from(name)];
            outcomes.push(sanitize_native_failure(
                net_step(ctx, StepKind::Fetch, Some(name.to_owned()), &args, &[]),
                "新增远程后抓取失败",
            ));
        }
    }
    Ok(finish(&outcomes))
}

/// A target remote whose confirmed revision still matches the fresh common
/// config read under the sentinel. The caller must drop the lock before any
/// native Git command that may write the same config.
struct ConfirmedRemote {
    lock: crate::remote_config::ConfigLock,
    main: crate::remote_config::MainConfig,
    entries: Vec<crate::git::config::ConfigEntry>,
    state: crate::remote_config::RemoteState,
}

/// Re-reads the real common config under the SP3.3 sentinel, proves the target
/// is writable and that the opaque revision still describes it, and returns the
/// locked snapshot. A missing/foreign/stale token is `StaleRequest` before any
/// staged or native write.
fn confirm_remote(ctx: &ActionCtx, name: &str, expected_revision: &str, unused: Option<&str>) -> Result<ConfirmedRemote, AppError> {
    validate_id(expected_revision, 128)
        .map_err(|_| error(ErrorCode::InvalidRequest, "配置修订号不合法"))?;
    let lock = crate::remote_config::ConfigLock::acquire(ctx.repo)?;
    let main = crate::remote_config::read_main_config(ctx.repo)?;
    let entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, &main.path, ctx.deadline)?;
    // A removed target or newly added include changes the confirmed local
    // snapshot; report that staleness before checking writable/effective scopes.
    let state = crate::remote_config::locked_state(&main, &entries, name.as_bytes());
    if !crate::remote_config::revisions().verify(ctx.repo, name.as_bytes(), expected_revision, &state) {
        return Err(error(ErrorCode::StaleRequest, "仓库配置已变化，请重新读取"));
    }
    crate::remote_config::ensure_writable(ctx.reads, ctx.git, ctx.repo, &main, &entries, name.as_bytes(), ctx.deadline)?;
    if let Some(new_name) = unused {
        crate::remote_config::ensure_unused(ctx.reads, ctx.git, ctx.repo, &main, &entries, new_name.as_bytes(), ctx.deadline)?;
    }
    let mut names = vec![name];
    if let Some(new_name) = unused { names.push(new_name); }
    check_effective_remote_keys(ctx, &main, &names, false)?;
    Ok(ConfirmedRemote { lock, main, entries, state })
}

fn failed_after_start(kind: StepKind, target: Option<String>, message: String) -> StepOutcome {
    StepOutcome {
        step: ActionStep { step: kind, target, status: StepStatus::Failed, message: Some(message) },
        output: None,
        started: true,
    }
}

fn failed_before_start(kind: StepKind, target: Option<String>, message: &str) -> StepOutcome {
    StepOutcome {
        step: ActionStep { step: kind, target, status: StepStatus::Failed, message: Some(message.to_owned()) },
        output: None,
        started: false,
    }
}

/// A preflight read failed before any network step. Timeout/cancel keep their
/// status and safe message; every other failure folds to the fixed operation
/// message.
fn preflight_failure(e: AppError, kind: StepKind, target: Option<String>, message: &str) -> StepOutcome {
    let text = match e.code {
        ErrorCode::Timeout => Some("已超时"),
        ErrorCode::Cancelled => Some("已取消"),
        _ => return failed_before_start(kind, target, message),
    };
    StepOutcome {
        step: ActionStep { step: kind, target, status: StepStatus::Cancelled, message: text.map(str::to_owned) },
        output: None,
        started: false,
    }
}

/// Native diagnostics from newly exposed remote actions may quote configured
/// URLs or credentials. Keep the real step status/refresh signal but never the
/// raw output. Timeout/cancel keep their existing safe messages.
fn sanitize_native_failure(mut outcome: StepOutcome, message: &'static str) -> StepOutcome {
    if outcome.step.status == StepStatus::Failed {
        // Match Git's fixed C-locale diagnostic, never forward its path or payload.
        let message = if outcome.output.as_ref().is_some_and(|out| {
            out.stderr.split(|byte| *byte == b'\n').any(|line| line.starts_with(b"error: could not lock config file "))
        }) { "Git 无法获取仓库配置锁" } else { message };
        outcome.step.message = Some(message.to_owned());
    }
    outcome
}

fn native_config_seconds(ctx: &ActionCtx) -> Result<std::time::Duration, AppError> {
    let seconds = ctx.deadline.saturating_duration_since(Instant::now())
        .min(std::time::Duration::from_secs(REMOTE_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    Ok(seconds)
}

fn safe_config_read_error(e: AppError) -> AppError {
    match e.code {
        ErrorCode::Timeout => error(ErrorCode::Timeout, "动作已超时"),
        ErrorCode::Cancelled => error(ErrorCode::Cancelled, "动作已取消"),
        ErrorCode::Busy => error(ErrorCode::Busy, "Git 正在忙"),
        _ => error(ErrorCode::GitFailed, "无法读取 Git 配置"),
    }
}

/// Read the config scopes native Git will see, including includes, under this
/// action's exact `UserEnv`. Only origins/keys are read; values never leave this
/// function.
fn read_effective_remote_keys(ctx: &ActionCtx, for_fetch: bool) -> Result<Vec<(Vec<u8>, Vec<u8>)>, AppError> {
    let seconds = native_config_seconds(ctx)?;
    let pattern = if for_fetch { r"^remotes?\." } else { r"^remote\." };
    let args = vec![
        OsString::from("--no-pager"), OsString::from("config"), OsString::from("--includes"),
        OsString::from("--show-origin"), OsString::from("--name-only"), OsString::from("-z"),
        OsString::from("--get-regexp"), OsString::from(pattern),
    ];
    let mut policy = crate::exec::OpPolicy::local();
    policy.timeout = seconds;
    policy.stdout_cap = REMOTE_CAP;
    let env = if for_fetch { ctx.network_env } else { ctx.env };
    let out = ctx.ops.run(&ctx.git.path, &ctx.repo.root, &args, env, &[], policy, ctx.cancel)
        .map_err(safe_config_read_error)?;
    if !out.stderr.is_empty() {
        return Err(error(ErrorCode::GitFailed, "无法读取 Git 配置"));
    }
    match out.status {
        0 => {}
        1 if out.stdout.is_empty() => return Ok(Vec::new()),
        _ => return Err(error(ErrorCode::GitFailed, "无法读取 Git 配置")),
    }
    if out.stdout.is_empty() { return Ok(Vec::new()); }
    let body = out.stdout.strip_suffix(&[0]).ok_or_else(|| error(ErrorCode::ParseError, "无法解析 Git 配置"))?;
    let fields = body.split(|byte| *byte == 0).collect::<Vec<_>>();
    if fields.len() % 2 != 0 {
        return Err(error(ErrorCode::ParseError, "无法解析 Git 配置"));
    }
    Ok(fields.chunks_exact(2).map(|pair| (pair[0].to_vec(), pair[1].to_vec())).collect())
}

fn remote_name_of_key(key: &[u8]) -> Option<Vec<u8>> {
    let rest = key.strip_prefix(b"remote.")?;
    let dot = rest.iter().rposition(|byte| *byte == b'.')?;
    if dot == 0 { return None; }
    Some(rest[..dot].to_vec())
}

fn origin_is_main(origin: &[u8], repo: &crate::git::Repo, main: &crate::remote_config::MainConfig) -> bool {
    let Ok(raw) = std::str::from_utf8(origin) else { return false; };
    let Some(raw) = raw.strip_prefix("file:") else { return false; };
    let path = std::path::PathBuf::from(OsString::from_vec(raw.as_bytes().to_vec()));
    let path = if path.is_absolute() { path } else { repo.root.join(path) };
    let Ok(path) = std::fs::canonicalize(path) else { return false; };
    let main_path = std::fs::canonicalize(&main.path).unwrap_or_else(|_| main.path.clone());
    path == main_path
}

/// Reject foreign same-name keys. For fetch, also reject a legacy group that
/// would make `git fetch <name>` select more than the newly added remote.
fn check_effective_remote_keys(ctx: &ActionCtx, main: &crate::remote_config::MainConfig, names: &[&str], for_fetch: bool) -> Result<(), AppError> {
    for (origin, key) in read_effective_remote_keys(ctx, for_fetch)? {
        if for_fetch && key.strip_prefix(b"remotes.").is_some_and(|group| names.iter().any(|name| group == name.as_bytes())) {
            return Err(error(ErrorCode::NotConfigured, "新增远程与抓取组同名"));
        }
        let Some(name) = remote_name_of_key(&key) else { continue; };
        if !names.iter().any(|candidate| name == candidate.as_bytes()) { continue; }
        if !origin_is_main(&origin, ctx.repo, main) {
            return Err(error(ErrorCode::NotConfigured, "该远程配置来自其他配置源，无法安全修改"));
        }
    }
    Ok(())
}

/// Resolve the fetch URL native Git will use, including `url.*.insteadOf`
/// rewrites, under the same environment as the network step. Read-only.
fn resolved_remote_url(ctx: &ActionCtx, name: &str, network: bool) -> Result<Vec<u8>, AppError> {
    let seconds = native_config_seconds(ctx)?;
    let args = vec![
        OsString::from("--no-pager"), OsString::from("remote"), OsString::from("get-url"),
        OsString::from("--"), OsString::from(name),
    ];
    let mut policy = crate::exec::OpPolicy::local();
    policy.timeout = seconds;
    let env = if network { ctx.network_env } else { ctx.env };
    let out = ctx.ops.run(&ctx.git.path, &ctx.repo.root, &args, env, &[], policy, ctx.cancel)
        .map_err(safe_config_read_error)?;
    if out.status != 0 || !out.stderr.is_empty() {
        return Err(error(ErrorCode::GitFailed, "无法确认远程抓取地址"));
    }
    let value = out.stdout.strip_suffix(b"\n").ok_or_else(|| error(ErrorCode::GitFailed, "无法确认远程抓取地址"))?;
    if value.is_empty() || value.contains(&b'\n') {
        return Err(error(ErrorCode::GitFailed, "无法确认远程抓取地址"));
    }
    Ok(value.to_vec())
}

/// Native rename proof: the old section is gone and the new section carries
/// exactly the URL lists captured before the rename. Fetch refspecs and branch
/// config are left to Git: a custom refspec or destination namespace is valid
/// and must not be judged by the remote name.
fn rename_entries_match(
    main: &crate::remote_config::MainConfig,
    entries: &[crate::git::config::ConfigEntry],
    old: &str,
    new: &str,
    urls: &[Vec<u8>],
    pushes: &[Vec<u8>],
) -> Result<(), &'static str> {
    let section = |entry: &crate::git::config::ConfigEntry, name: &str| {
        entry.section == b"remote" && entry.subsection.as_deref() == Some(name.as_bytes())
    };
    if entries.iter().any(|entry| section(entry, old)) {
        return Err("远程重命名后仍存在旧名称配置");
    }
    if !entries.iter().any(|entry| section(entry, new)) {
        return Err("远程重命名后缺少新名称配置");
    }
    let state = crate::remote_config::locked_state(main, entries, new.as_bytes());
    if state.url != urls || state.pushurl != pushes {
        return Err("远程重命名后的配置与确认内容不一致");
    }
    Ok(())
}

fn verify_renamed(ctx: &ActionCtx, old: &str, new: &str, urls: &[Vec<u8>], pushes: &[Vec<u8>]) -> Result<(), String> {
    let after = crate::remote_config::read_main_config(ctx.repo).map_err(|e| e.message)?;
    let entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, &after.path, ctx.deadline).map_err(|e| e.message)?;
    rename_entries_match(&after, &entries, old, new, urls, pushes).map_err(str::to_owned)
}

/// Applies already-validated URL intents through the private staging file and
/// installs them once. The caller holds the lock and has verified the target.
fn install_url_edits(
    ctx: &ActionCtx,
    main: &crate::remote_config::MainConfig,
    entries: &[crate::git::config::ConfigEntry],
    name: &str,
    fetch_edit: &UrlEdit,
    push_edit: &UrlEdit,
    final_urls: &[Vec<u8>],
    final_pushes: &[Vec<u8>],
    lock: &crate::remote_config::ConfigLock,
) -> Result<(), AppError> {
    let mut stage = crate::remote_config::ConfigStage::create(ctx.repo)?;
    stage.write_bytes(&main.bytes)?;
    if !matches!(fetch_edit, UrlEdit::Unchanged) {
        let value = match fetch_edit { UrlEdit::Add(v) | UrlEdit::Replace(_, v) => Some(v.as_str()), _ => None };
        stage_edit(ctx, stage.path(), &format!("remote.{name}.url"), fetch_edit, value)?;
        stage.staged()?;
    }
    if !matches!(push_edit, UrlEdit::Unchanged) {
        let value = match push_edit { UrlEdit::Add(v) | UrlEdit::Replace(_, v) => Some(v.as_str()), _ => None };
        stage_edit(ctx, stage.path(), &format!("remote.{name}.pushurl"), push_edit, value)?;
        stage.staged()?;
    }
    let staged_entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, stage.path(), ctx.deadline)?;
    verify_edited(entries, &staged_entries, name, final_urls, final_pushes)?;
    stage.install(ctx.repo, main, lock)
}

fn url_edit_outcomes(name: &str, fetch_edit: &UrlEdit, push_edit: &UrlEdit) -> Vec<StepOutcome> {
    let mut outcomes = Vec::new();
    if !matches!(fetch_edit, UrlEdit::Unchanged) {
        outcomes.push(StepOutcome {
            step: ActionStep { step: StepKind::SetUrl, target: Some(name.to_owned()), status: StepStatus::Succeeded, message: None },
            output: None, started: true,
        });
    }
    if !matches!(push_edit, UrlEdit::Unchanged) {
        outcomes.push(StepOutcome {
            step: ActionStep { step: StepKind::SetPushUrl, target: Some(name.to_owned()), status: StepStatus::Succeeded, message: None },
            output: None, started: true,
        });
    }
    outcomes
}

fn url_edit_failure(fetch_edit: &UrlEdit, name: &str, message: String) -> StepOutcome {
    let step = if !matches!(fetch_edit, UrlEdit::Unchanged) { StepKind::SetUrl } else { StepKind::SetPushUrl };
    StepOutcome {
        step: ActionStep { step, target: Some(name.to_owned()), status: StepStatus::Failed, message: Some(message) },
        output: None, started: false,
    }
}

fn verify_removed(ctx: &ActionCtx, name: &str) -> Result<(), String> {
    let after = crate::remote_config::read_main_config(ctx.repo).map_err(|e| e.message)?;
    let entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, &after.path, ctx.deadline).map_err(|e| e.message)?;
    if entries.iter().any(|entry| {
        entry.section == b"remote" && entry.subsection.as_deref() == Some(name.as_bytes())
    }) {
        return Err("远程删除后配置中仍存在该远程".to_owned());
    }
    Ok(())
}

/// Prune is a network operation that never edits config. Git's exit status owns
/// the ref result; the only local postcondition is that the config snapshot did
/// not change. No stdout abbreviation parsing and no extra remote query.
fn verify_pruned(ctx: &ActionCtx, main: &crate::remote_config::MainConfig) -> Result<(), String> {
    let after = crate::remote_config::read_main_config(ctx.repo).map_err(|e| e.message)?;
    if after.dev != main.dev || after.ino != main.ino || after.mode != main.mode || after.bytes != main.bytes {
        return Err("剪枝后仓库配置发生了变化".to_owned());
    }
    Ok(())
}

fn edit_remote(ctx: &ActionCtx, name: &str, new_name: &str, expected_revision: &str, url: &UrlIntent, push_url: &UrlIntent) -> Result<ActionResult, AppError> {
    let rename = new_name != name;
    if rename { check_remote_name(ctx, new_name)?; }
    let ConfirmedRemote { lock, main, entries, state } = confirm_remote(ctx, name, expected_revision, rename.then_some(new_name))?;
    // Validate every promised URL intent under the original confirmation lock,
    // but do not write it for a rename: SP3 renames first and edits the new name.
    let fetch_edit = plan_intent(&state.url, url, true)?;
    let push_edit = plan_intent(&state.pushurl, push_url, false)?;
    let edits = !matches!(fetch_edit, UrlEdit::Unchanged) || !matches!(push_edit, UrlEdit::Unchanged);
    if !rename {
        if !edits {
            return Ok(finish(&[]));
        }
        if let Err(e) = install_url_edits(ctx, &main, &entries, name, &fetch_edit, &push_edit,
            &planned_values(&state.url, &fetch_edit), &planned_values(&state.pushurl, &push_edit), &lock)
        {
            return Ok(finish(&[url_edit_failure(&fetch_edit, name, e.message)]));
        }
        return Ok(finish(&url_edit_outcomes(name, &fetch_edit, &push_edit)));
    }

    let original_urls = state.url;
    let original_pushes = state.pushurl;
    let final_urls = planned_values(&original_urls, &fetch_edit);
    let final_pushes = planned_values(&original_pushes, &push_edit);
    // Drop the sentinel immediately before the native command: Git takes its own
    // config lock for rename, and this action never retries or rolls back.
    drop(lock);
    let args = vec![
        OsString::from("remote"), OsString::from("rename"), OsString::from("--"),
        OsString::from(name), OsString::from(new_name),
    ];
    let mut outcome = sanitize_native_failure(
        step(ctx, StepKind::RenameRemote, Some(name.to_owned()), &args, &[]),
        "远程重命名失败",
    );
    if outcome.step.status == StepStatus::Succeeded {
        if let Err(message) = verify_renamed(ctx, name, new_name, &original_urls, &original_pushes) {
            outcome = failed_after_start(StepKind::RenameRemote, Some(name.to_owned()), message);
        }
    }
    let renamed = outcome.step.status == StepStatus::Succeeded;
    let mut outcomes = vec![outcome];
    if !renamed || !edits {
        return Ok(finish(&outcomes));
    }

    // The native rename is proven. Apply the promised URL intents to the new
    // name under a fresh lock, but only while the target still shows exactly the
    // native rename result (original URLs/push URLs, old name absent).
    let applied: Result<(), AppError> = (|| {
        let lock = crate::remote_config::ConfigLock::acquire(ctx.repo)?;
        let main = crate::remote_config::read_main_config(ctx.repo)?;
        let entries = crate::remote_config::file_entries(ctx.reads, ctx.git, ctx.repo, &main.path, ctx.deadline)?;
        crate::remote_config::ensure_writable(ctx.reads, ctx.git, ctx.repo, &main, &entries, new_name.as_bytes(), ctx.deadline)?;
        check_effective_remote_keys(ctx, &main, &[new_name], false)?;
        rename_entries_match(&main, &entries, name, new_name, &original_urls, &original_pushes)
            .map_err(|_| error(ErrorCode::StaleRequest, "仓库配置已变化，请重新读取"))?;
        install_url_edits(ctx, &main, &entries, new_name, &fetch_edit, &push_edit, &final_urls, &final_pushes, &lock)
    })();
    if let Err(e) = applied {
        outcomes.push(url_edit_failure(&fetch_edit, new_name, e.message));
        return Ok(finish(&outcomes));
    }
    outcomes.extend(url_edit_outcomes(new_name, &fetch_edit, &push_edit));
    Ok(finish(&outcomes))
}

fn delete_remote(ctx: &ActionCtx, name: &str, expected_revision: &str) -> Result<ActionResult, AppError> {
    let ConfirmedRemote { lock, main: _, entries: _, state: _ } = confirm_remote(ctx, name, expected_revision, None)?;
    drop(lock);
    let args = vec![OsString::from("remote"), OsString::from("remove"), OsString::from("--"), OsString::from(name)];
    let mut outcome = sanitize_native_failure(
        step(ctx, StepKind::DeleteRemote, Some(name.to_owned()), &args, &[]),
        "远程删除失败",
    );
    if outcome.step.status == StepStatus::Succeeded {
        if let Err(message) = verify_removed(ctx, name) {
            outcome = failed_after_start(StepKind::DeleteRemote, Some(name.to_owned()), message);
        }
    }
    Ok(finish(&[outcome]))
}

fn prune_remote(ctx: &ActionCtx, name: &str, expected_revision: &str) -> Result<ActionResult, AppError> {
    let ConfirmedRemote { lock, main, entries: _, state } = confirm_remote(ctx, name, expected_revision, None)?;
    // Prove Git's effective fetch URL equals the locally confirmed first URL
    // before any network access. An empty/absent URL cannot be verified.
    let url_check = state.url.first().ok_or_else(|| error(ErrorCode::GitFailed, "无法确认远程抓取地址")).and_then(|expected| {
        resolved_remote_url(ctx, name, true).and_then(|actual| {
            if actual.as_slice() == expected.as_slice() { Ok(()) } else { Err(error(ErrorCode::GitFailed, "无法确认远程抓取地址")) }
        })
    });
    if let Err(e) = url_check {
        drop(lock);
        return Ok(finish(&[preflight_failure(e, StepKind::PruneRemote, Some(name.to_owned()), "无法确认远程抓取地址，未执行剪枝")]));
    }
    drop(lock);
    let args = vec![OsString::from("remote"), OsString::from("prune"), OsString::from("--"), OsString::from(name)];
    let mut outcome = sanitize_native_failure(
        net_step(ctx, StepKind::PruneRemote, Some(name.to_owned()), &args, &[]),
        "剪枝远程失败",
    );
    if outcome.step.status == StepStatus::Succeeded {
        if let Err(message) = verify_pruned(ctx, &main) {
            outcome = failed_after_start(StepKind::PruneRemote, Some(name.to_owned()), message);
        }
    }
    Ok(finish(&[outcome]))
}

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::Fetch { remote, prune, prune_tags } => {
            let remotes = live_remotes(ctx)?;
            let target = match remote {
                Some(name) => { require_remote(&remotes, name)?; Some(name.clone()) }
                None => None,
            };
            let mut args = vec![OsString::from("fetch")];
            if *prune { args.push(OsString::from("--prune")); }
            if *prune_tags { args.push(OsString::from("--prune-tags")); }
            match &target {
                Some(name) => { args.push(OsString::from("--end-of-options")); args.push(OsString::from(name)); }
                None => args.push(OsString::from("--all")),
            }
            let outcome = net_step(ctx, StepKind::Fetch, target, &args, &[]);
            Ok(finish(&[outcome]))
        }
        ResolvedAction::FetchIntoLocalBranch { remote_ref, local_branch_name, force } => {
            fetch_into_local_branch(ctx, remote_ref, local_branch_name, *force)
        }
        ResolvedAction::Pull { remote_ref, no_fast_forward, squash } => {
            let plan = prepare_pull(ctx, remote_ref, *no_fast_forward, *squash)?;
            Ok(finish(&run_pull(ctx, plan)))
        }
        ResolvedAction::PushBranch { r#ref, remotes, set_upstream, mode } => push_branch(ctx, r#ref, remotes, *set_upstream, *mode),
        ResolvedAction::PushTag { r#ref, remotes, skip_remote_check } => push_tag(ctx, r#ref, remotes, *skip_remote_check),
        ResolvedAction::DeleteRemoteBranch { remote_ref } => delete_remote_branch(ctx, remote_ref),
        ResolvedAction::AddRemote { name, url, push_url, fetch } => add_remote(ctx, name, url, push_url.as_deref(), *fetch),
        ResolvedAction::EditRemote { name, new_name, expected_revision, url, push_url } =>
            edit_remote(ctx, name, new_name, expected_revision, url, push_url),
        ResolvedAction::DeleteRemote { name, expected_revision } => delete_remote(ctx, name, expected_revision),
        ResolvedAction::PruneRemote { name, expected_revision } => prune_remote(ctx, name, expected_revision),
        _ => Err(error(ErrorCode::NotConfigured, "远程动作尚未实现")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_url_rules() {
        let remotes = vec![b"origin".to_vec(), b"origin/sub".to_vec()];
        assert_eq!(
            split_tracking(&remotes, b"refs/remotes/origin/sub/x").unwrap(),
            (b"origin/sub".to_vec(), b"x".to_vec()),
        );
        assert_eq!(
            split_tracking(&remotes, b"refs/remotes/origin/x").unwrap(),
            (b"origin".to_vec(), b"x".to_vec()),
        );
        for raw in [
            b"refs/heads/origin/x".as_slice(),
            b"refs/remotes/other/x",
            b"refs/remotes/origin",
            b"refs/remotes/origin/",
        ] {
            assert_eq!(split_tracking(&remotes, raw).unwrap_err().code, ErrorCode::InvalidRef, "{}", String::from_utf8_lossy(raw));
        }
        let too_long = "a".repeat(2049);
        for bad in ["", too_long.as_str(), "a\nb", "a\tb", "\u{7f}", "-x"] {
            assert_eq!(validate_url(bad).unwrap_err().code, ErrorCode::InvalidRequest, "{bad:?}");
        }
        assert!(validate_url("https://example.invalid/r.git").is_ok());
        let max = "a".repeat(2048);
        assert!(validate_url(&max).is_ok());
    }
}
