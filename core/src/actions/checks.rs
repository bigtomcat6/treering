//! Read-only preconditions for write actions. Every query uses the dedicated
//! `action_reads` runner so it never competes with the two history slots.
use std::{ffi::OsString, time::Instant};

use super::{error, ActionCtx};
use crate::{
    git::{strict_failed, strict_run, Budget, ProcessOutput},
    session::{ReplacementDestination,ResolvedRef,ResolvedStash},
    types::*,
};

const CHECK_CAP: usize = 1024 * 1024;
const CHECK_SECONDS: u64 = 10;

/// Runs one strict read with the action budget, never longer than the action's
/// own deadline.
fn query(ctx: &ActionCtx, values: &[&str], input: &[u8]) -> Result<ProcessOutput, AppError> {
    let args = values.iter().map(OsString::from).collect::<Vec<_>>();
    let seconds = ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(CHECK_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    let budget = Budget::with_duration(seconds);
    strict_run(ctx.reads, ctx.git, ctx.repo, &args, input, CHECK_CAP, seconds.as_secs().max(1), &budget)
}

/// Validates a new reference name without asking Git: non-empty, at most 255
/// bytes, no ASCII control characters or whitespace, and not starting with `-`.
pub fn validate_new_name(name: &str) -> Result<(), AppError> {
    let invalid = || error(ErrorCode::InvalidName, "名称不合法");
    if name.is_empty() || name.len() > 255 || name.starts_with('-') { return Err(invalid()); }
    if name.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) { return Err(invalid()); }
    Ok(())
}

pub fn check_branch_name(ctx: &ActionCtx, name: &str) -> Result<(), AppError> {
    validate_new_name(name)?;
    // `--branch` expands checkout expressions such as `@{-1}` to another
    // branch. Validate the literal full reference too, so a force-create can
    // never replace the branch hiding behind an expression.
    let full = format!("refs/heads/{name}");
    let literal = query(ctx, &["check-ref-format", &full], &[])?;
    if literal.status != 0 { return Err(error(ErrorCode::InvalidName, "名称不合法")); }
    let out = query(ctx, &["check-ref-format", "--branch", name], &[])?;
    if out.status != 0 { return Err(error(ErrorCode::InvalidName, "名称不合法")); }
    Ok(())
}

pub fn check_tag_name(ctx: &ActionCtx, name: &str) -> Result<(), AppError> {
    validate_new_name(name)?;
    let full = format!("refs/tags/{name}");
    let out = query(ctx, &["check-ref-format", &full], &[])?;
    if out.status != 0 { return Err(error(ErrorCode::InvalidName, "名称不合法")); }
    Ok(())
}

/// Reads the live ref catalog with the action's own remaining budget.
fn live_refs(ctx: &ActionCtx) -> Result<crate::git::RefSnapshot, AppError> {
    let seconds = ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(CHECK_SECONDS));
    if seconds.is_zero() { return Err(error(ErrorCode::Timeout, "动作已超时")); }
    let budget = Budget::with_duration(seconds);
    crate::git::read_refs(ctx.reads, ctx.git, ctx.repo, &budget)
}

/// The reference must still exist with the snapshot's kind and identity. A move
/// or a deletion both mean the graph the user acted on is gone. For tags the
/// unpeeled object is compared too: re-annotating at the same commit creates a
/// different tag object that must never inherit the snapshot's push binding.
pub fn verify_ref(ctx: &ActionCtx, r: &ResolvedRef) -> Result<(), AppError> {
    let current = live_refs(ctx)?;
    let now = current.refs.iter().find(|n| n.raw_name == r.raw)
        .ok_or_else(|| error(ErrorCode::RepositoryChanged, "引用已在快照后删除"))?;
    if now.kind != r.kind || now.object_oid != r.object_oid || now.commit_oid.as_deref() != Some(r.oid.as_str()) {
        return Err(error(ErrorCode::RepositoryChanged, "引用已在快照后移动"));
    }
    // The snapshot had a direct remote-tracking ref. A symbolic ref can resolve
    // to the same OID yet is a different value: pull/fetch must not follow an
    // alias that reappeared after the snapshot.
    if r.kind == RefType::Remote && now.symbolic_target.is_some() {
        return Err(error(ErrorCode::RepositoryChanged, "引用已在快照后变为符号引用"));
    }
    Ok(())
}

/// Confirm the local ref still names the proven transaction object. The live
/// ref is only a check, never the source of the object identity for the push.
pub(super) fn verify_created_tag(ctx: &ActionCtx, raw: &str, oid: &str, commit: &str) -> Result<(), AppError> {
    let changed = || error(ErrorCode::RepositoryChanged, "标签创建后无法证明本次创建的对象");
    let out = query(ctx, &[
        "for-each-ref", "--format=%(refname)%00%(objectname)%00%(symref)", raw,
    ], &[])?;
    let record = format!("{raw}\0{oid}\0");
    if out.status != 0 || !out.stderr.is_empty()
        || !out.stdout.split(|&byte| byte == b'\n').any(|line| line == record.as_bytes()) {
        return Err(changed());
    }
    let peel = query(ctx, &["rev-parse", "--verify", "--quiet", &format!("{oid}^{{commit}}")], &[])?;
    if peel.status != 0 || peel.stdout.strip_suffix(b"\n") != Some(commit.as_bytes()) {
        return Err(changed());
    }
    Ok(())
}

/// Compare the destination ref value, not the peeled commit used by sources.
pub(super) fn verify_replacement(ctx: &ActionCtx, raw: &str, expected: Option<&ReplacementDestination>) -> Result<(), AppError> {
    if let Some(expected) = expected {
        let current = live_refs(ctx)?;
        let now = current.refs.iter().find(|n| n.raw_name == raw.as_bytes())
            .ok_or_else(|| error(ErrorCode::RepositoryChanged, "引用已在快照后删除"))?;
        if now.object_oid != expected.object_oid || now.symbolic_target != expected.symbolic_target {
            return Err(error(ErrorCode::RepositoryChanged, "引用已在快照后移动"));
        }
        return Ok(());
    }
    // A dangling symbolic ref is omitted by for-each-ref but still exists.
    let out = query(ctx, &["show-ref", "--exists", raw], &[])?;
    match out.status {
        0 => Err(error(ErrorCode::RepositoryChanged, "引用在快照后出现")),
        2 => Ok(()),
        _ => Err(strict_failed(&out)),
    }
}

/// Compare one Git ref record so a checkout cannot mix another branch's OID
/// with this branch's name. This preflight does not lock HEAD for the reset.
pub(crate) fn verify_head(ctx: &ActionCtx, head: &HeadState) -> Result<(), AppError> {
    let out = query(ctx, &[
        "for-each-ref", "--include-root-refs", "--format=%(refname)%00%(objectname)%00%(symref)", "HEAD",
    ], &[])?;
    if out.status != 0 || !out.stderr.is_empty() { return Err(strict_failed(&out)); }
    let changed = || error(ErrorCode::RepositoryChanged, "HEAD 已在快照后移动");
    if out.stdout.is_empty() {
        return Err(if head.kind == HeadKind::Unborn {
            error(ErrorCode::InvalidRequest, "HEAD 无提交，无法重置")
        } else { changed() });
    }
    let record = out.stdout.strip_suffix(b"\n").filter(|s| !s.contains(&b'\n'))
        .ok_or_else(|| error(ErrorCode::ParseError, "HEAD 引用格式异常"))?;
    let mut fields = record.split(|&b| b == 0);
    let (Some(b"HEAD"), Some(oid), Some(target), None) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
        return Err(error(ErrorCode::ParseError, "HEAD 引用格式异常"));
    };
    let same_branch = match head.kind {
        HeadKind::Attached => target.strip_prefix(b"refs/heads/").is_some_and(|raw| {
            head.branch_name.as_deref() == Some(crate::git::display_bytes(raw).0.as_str())
        }),
        HeadKind::Detached => target.is_empty(),
        HeadKind::Unborn => false,
    };
    if same_branch && head.oid.as_deref().map(str::as_bytes) == Some(oid) { Ok(()) } else { Err(changed()) }
}

pub fn verify_commit(ctx: &ActionCtx, oid: &str) -> Result<(), AppError> {
    let spec = format!("{oid}^{{commit}}");
    let out = query(ctx, &["cat-file", "-e", &spec], &[])?;
    if out.status == 0 { Ok(()) } else { Err(error(ErrorCode::RepositoryChanged, "提交已不存在")) }
}

/// Stash selectors are positional: dropping another stash renumbers them while
/// `refs/stash` itself stays put. The selector must still name the snapshot OID.
pub fn verify_stash(ctx: &ActionCtx, s: &ResolvedStash) -> Result<(), AppError> {
    let out = query(ctx, &["rev-parse", "--verify", "--quiet", s.selector.as_str()], &[])?;
    match out.status {
        0 => {
            if String::from_utf8_lossy(out.stdout.trim_ascii()) == s.oid { Ok(()) }
            else { Err(error(ErrorCode::RepositoryChanged, "stash 已在快照后移动")) }
        }
        // `rev-parse --verify --quiet` exits 128 for an out-of-range selector
        // and 1 for some other missing forms; both mean the stash is gone.
        _ => Err(error(ErrorCode::RepositoryChanged, "stash 已不存在")),
    }
}

pub fn is_ancestor_of_head(ctx: &ActionCtx, oid: &str) -> Result<bool, AppError> {
    let out = query(ctx, &["merge-base", "--is-ancestor", oid, "HEAD"], &[])?;
    match out.status {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(strict_failed(&out)),
    }
}

pub fn parent_count(ctx: &ActionCtx, oid: &str) -> Result<usize, AppError> {
    let spec = format!("{oid}^{{commit}}");
    let out = query(ctx, &["rev-list", "--parents", "-n", "1", &spec], &[])?;
    if out.status != 0 { return Err(strict_failed(&out)); }
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.split_whitespace().count().saturating_sub(1))
}

/// True when any commit in `oid..HEAD` is a merge. A plain `git rebase` replay
/// flattens merge commits, which can silently drop the merge-only portion of
/// their changes, so a drop spanning one is refused instead.
pub fn has_merge_after(ctx: &ActionCtx, oid: &str) -> Result<bool, AppError> {
    let range = format!("{oid}..HEAD");
    let out = query(ctx, &["rev-list", "--merges", "--max-count=1", &range, "--"], &[])?;
    if out.status != 0 || !out.stderr.is_empty() { return Err(strict_failed(&out)); }
    Ok(!out.stdout.trim_ascii().is_empty())
}

pub(super) fn verify_hard_reset_destination(ctx: &ActionCtx, oid: &str) -> Result<(), AppError> {
    let budget = Budget::with_duration(ctx.deadline.saturating_duration_since(Instant::now()).min(std::time::Duration::from_secs(CHECK_SECONDS)));
    crate::git::verify_hard_reset_destination(ctx.reads, ctx.git, ctx.repo, oid, &budget)
}

pub fn has_staged_changes(ctx: &ActionCtx) -> Result<bool, AppError> {
    // `diff.external` with `diff.trustExitCode` would run a repository helper
    // even with `--quiet`, and textconv filters are likewise user code.
    let out = query(ctx, &["diff", "--cached", "--quiet", "--no-ext-diff", "--no-textconv"], &[])?;
    match out.status {
        0 => Ok(false),
        1 => Ok(true),
        status => Err(error(ErrorCode::GitFailed, &format!("无法检查暂存区（退出码 {status}）"))),
    }
}

/// True when a local head with exactly this name exists right now. Used by
/// `checkoutRemoteBranch` before Git is allowed to create the tracking branch.
pub(super) fn local_branch_exists(ctx: &ActionCtx, name: &str) -> Result<bool, AppError> {
    let raw = format!("refs/heads/{name}");
    let out = query(ctx, &["show-ref", "--verify", "--quiet", &raw], &[])?;
    match out.status {
        0 => Ok(true),
        1 => Ok(false),
        _ => Err(strict_failed(&out)),
    }
}

pub fn current_branch(ctx: &ActionCtx) -> Result<Option<Vec<u8>>, AppError> {
    let out = query(ctx, &["symbolic-ref", "-q", "HEAD"], &[])?;
    match out.status {
        0 => {
            let raw = out.stdout.strip_suffix(b"\n").unwrap_or(&out.stdout);
            if !raw.starts_with(b"refs/heads/") { return Err(error(ErrorCode::GitFailed, "HEAD 不是分支引用")); }
            Ok(Some(raw.to_vec()))
        }
        1 => Ok(None),
        _ => Err(strict_failed(&out)),
    }
}

pub fn head_commit(ctx: &ActionCtx) -> Result<Option<String>, AppError> {
    let out = query(ctx, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"], &[])?;
    match out.status {
        0 => Ok(Some(String::from_utf8_lossy(out.stdout.trim_ascii()).into_owned())),
        1 => Ok(None),
        _ => Err(strict_failed(&out)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        exec::{CancelToken, OpRunner},
        git::{discover_git, DiscoveryEnv, GitExec},
        test_common::{git_binary, TestRepo},
    };

    struct Fx { _t: TestRepo, reads: crate::git::Runner, ops: OpRunner, git: GitExec, repo: crate::git::Repo, env: crate::exec::UserEnv, extras: crate::actions::ActionExtras }
    impl Fx {
        fn new() -> Self {
            let t = TestRepo::new(ObjectFormat::Sha1);
            t.write(b"a", b"one\n");
            t.commit("one");
            let reads = crate::git::Runner::new();
            let env = crate::exec::UserEnv::for_test(&t.root, &t.root.join("gitconfig"), &git_binary());
            let git = discover_git(&reads, &DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}, &Budget::rpc()).unwrap();
            let repo = t.repo(&reads, &git);
            Self {_t:t, reads, ops:OpRunner::new(), git, repo, env, extras:crate::actions::ActionExtras::default()}
        }
        fn ctx<'a>(&'a self, cancel:&'a CancelToken) -> ActionCtx<'a> {
            ActionCtx {reads:&self.reads,ops:&self.ops,git:&self.git,repo:&self.repo,env:&self.env,network_env:&self.env,cancel,deadline:crate::actions::deadline(),write:crate::actions::WriteSettings::default(),extras:&self.extras}
        }
    }

    #[test]
    fn validate_new_name_rules() {
        let long = "a".repeat(256);
        for bad in ["", long.as_str(), "with space", "tab\there", "ctrl\u{7f}", "-leading"] {
            assert_eq!(validate_new_name(bad).unwrap_err().code, ErrorCode::InvalidName, "{bad:?}");
        }
        for good in ["feature", "feature/x", "a.b", "v1.0"] { assert!(validate_new_name(good).is_ok(), "{good:?}"); }
    }

    #[test]
    fn git_name_checks_reject_invalid_shapes() {
        let f = Fx::new();
        let cancel = CancelToken::new();
        let ctx = f.ctx(&cancel);
        assert!(check_branch_name(&ctx, "feature/x").is_ok());
        assert_eq!(check_branch_name(&ctx, "a..b").unwrap_err().code, ErrorCode::InvalidName);
        assert_eq!(check_branch_name(&ctx, "bad name").unwrap_err().code, ErrorCode::InvalidName);
        assert!(check_tag_name(&ctx, "v1").is_ok());
        assert_eq!(check_tag_name(&ctx, "a..b").unwrap_err().code, ErrorCode::InvalidName);
    }

    #[test]
    fn branch_name_check_rejects_checkout_expressions() {
        let f = Fx::new();
        // A user who has checked out master previously makes `@{-1}` resolve
        // to master; `--branch` accepts that expansion.
        f._t.git(&["branch", "other"]);
        f._t.git(&["switch", "-q", "other"]);
        f._t.git(&["switch", "-q", "master"]);
        f._t.git(&["switch", "-q", "master"]);
        let cancel = CancelToken::new();
        let ctx = f.ctx(&cancel);
        assert_eq!(query(&ctx, &["check-ref-format", "--branch", "@{-1}"], &[]).unwrap().status, 0);
        assert_eq!(check_branch_name(&ctx, "@{-1}").unwrap_err().code, ErrorCode::InvalidName);
        assert_eq!(check_branch_name(&ctx, "x@{y}").unwrap_err().code, ErrorCode::InvalidName);
        // Ordinary names keep working through both checks.
        assert!(check_branch_name(&ctx, "feature/x").is_ok());
        assert!(check_branch_name(&ctx, "release-1.0").is_ok());
    }

    #[test]
    fn staged_check_does_not_run_external_diff_or_textconv() {
        let f = Fx::new();
        let external = f._t.root.join("diff-external-ran");
        let textconv = f._t.root.join("textconv-ran");
        let hostile = f._t.executable(b"hostile-diff.sh", format!("#!/bin/sh\ntouch '{}'\nexit 7\n", external.display()).as_bytes());
        let converter = f._t.executable(b"hostile-textconv.sh", format!("#!/bin/sh\ntouch '{}'\n/bin/cat \"$1\"\n", textconv.display()).as_bytes());
        f._t.git(&["config", "diff.external", hostile.to_str().unwrap()]);
        f._t.git(&["config", "diff.trustExitCode", "true"]);
        f._t.git(&["config", "diff.evil.textconv", converter.to_str().unwrap()]);
        f._t.write(b".gitattributes", b"*.bin diff=evil\n");
        f._t.write(b"payload.bin", b"\0staged\n");
        f._t.git(&["add", "."]);
        let cancel = CancelToken::new();
        let ctx = f.ctx(&cancel);
        let staged = has_staged_changes(&ctx);
        assert!(!external.exists(), "has_staged_changes ran diff.external");
        assert!(!textconv.exists(), "has_staged_changes ran a textconv filter");
        assert!(staged.unwrap());
    }

    #[test]
    fn head_commit_and_current_branch_observe_unborn() {
        let f = Fx::new();
        let cancel = CancelToken::new();
        let ctx = f.ctx(&cancel);
        let branch=String::from_utf8(current_branch(&ctx).unwrap().unwrap()).unwrap();
        assert_eq!(branch,f._t.git(&["symbolic-ref","HEAD"]));
        assert!(head_commit(&ctx).unwrap().is_some());
        f._t.git(&["switch", "-q", "--orphan", "empty"]);
        assert_eq!(current_branch(&ctx).unwrap(), Some(b"refs/heads/empty".to_vec()));
        assert_eq!(head_commit(&ctx).unwrap(), None);
    }

    #[test]
    fn ancestor_and_parent_count() {
        let f = Fx::new();
        let cancel = CancelToken::new();
        let ctx = f.ctx(&cancel);
        let root = f._t.oid("HEAD");
        f._t.git(&["commit", "--allow-empty", "-m", "two"]);
        assert!(is_ancestor_of_head(&ctx, &root).unwrap());
        assert!(!is_ancestor_of_head(&ctx, "b".repeat(40).as_str()).is_ok());
        assert_eq!(parent_count(&ctx, &f._t.oid("HEAD")).unwrap(), 1);
        let no_parents = parent_count(&ctx, &root).unwrap();
        assert_eq!(no_parents, 0);
    }
}
