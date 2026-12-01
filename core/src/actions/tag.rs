//! Tag actions: add (lightweight or annotated) and delete.
use std::{
    ffi::OsString, fs::{File, OpenOptions}, io::Read,
    os::unix::{ffi::OsStringExt, fs::OpenOptionsExt}, path::PathBuf,
};

use super::{checks, error, finish, ref_target, step, ActionCtx, StepOutcome};
use crate::{session::{ReplacementDestination, ResolvedAction}, types::*};

fn fail(code: ErrorCode, message: &str) -> AppError { error(code, message) }

struct CreationTrace {
    token: String,
    path: PathBuf,
    file: File,
}

impl CreationTrace {
    fn open() -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos();
        let token = format!("treering-add-tag-{}-{nanos}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(&token);
        if !path.is_absolute() || path.to_str().is_none() { return None; }
        // Keep proof separate from hook/signer diagnostics and read the same
        // file we created, not a pathname reopened after Git returns.
        let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&path).ok()?;
        Some(Self { token, path, file })
    }

    fn created_oid(&self, raw: &str, expected_old: Option<&str>, format: ObjectFormat) -> Option<String> {
        const CAP: usize = 1024 * 1024;
        let mut trace = Vec::new();
        (&self.file).take(CAP as u64 + 1).read_to_end(&mut trace).ok()?;
        if trace.len() > CAP || !trace.ends_with(b"\n") { return None; }

        // Git's ref transaction trace includes the marker AND old/new OIDs
        // in one record, even when there is no reflog or this is a no-op.
        // This debug format is not a stable API; unknown output fails closed.
        let mut records = trace.split(|&byte| byte == b'\n').filter_map(|line| {
            let (_, source) = std::str::from_utf8(line).ok()?.split_once(' ')?;
            let location = source.strip_prefix("refs/debug.c:")?;
            let (line_number, record) = location.split_once(' ')?;
            line_number.parse::<u32>().ok()?;
            Some(record.trim_start_matches(' '))
        });
        let prefix = format!("0: {raw} ");
        let marker = format!("\"{} (", self.token);
        let mut created = None;
        while let Some(record) = records.next() {
            if record != "transaction {" { continue; }
            let Some(row) = records.next()?.strip_prefix(&prefix) else { continue; };
            let (old, rest) = row.split_once(" -> ")?;
            let (new, rest) = rest.split_once(" (F=")?;
            let (_, message) = rest.split_once(") ")?;
            if !message.starts_with(&marker) || !message.ends_with('"') { continue; }
            validate_oid(old, format).ok()?;
            validate_oid(new, format).ok()?;
            let old_matches = match expected_old {
                Some(expected) => old == expected,
                None => old.bytes().all(|b| b == b'0'),
            };
            if !old_matches || new.bytes().all(|b| b == b'0') || created.is_some()
                || records.next() != Some("}") || records.next() != Some("finish: 0")
            {
                return None;
            }
            created = Some(new.to_owned());
        }
        created
    }
}

impl Drop for CreationTrace {
    fn drop(&mut self) { let _ = std::fs::remove_file(&self.path); }
}

pub(crate) fn execute(ctx: &ActionCtx, action: &ResolvedAction) -> Result<ActionResult, AppError> {
    match action {
        ResolvedAction::AddTag { name, target_oid, tag_type, message, force, push_to_remote, skip_remote_check, destination } => {
            add(ctx, name, target_oid, *tag_type, message, *force, push_to_remote.as_deref(), *skip_remote_check, destination.as_ref())
        }
        ResolvedAction::DeleteTag { r#ref, delete_on_remote } => delete(ctx, r#ref, delete_on_remote.as_deref()),
        _ => Err(fail(ErrorCode::NotConfigured, "该动作尚未实现")),
    }
}

fn push_failure(outcomes: Vec<StepOutcome>, name: &str, e: AppError) -> ActionResult {
    // The local tag is already written. A failed post-write read must stay a
    // diagnosable failed step, never discard the successful step or the refresh
    // flag.
    let (status, message) = match e.code {
        ErrorCode::Timeout => (StepStatus::Cancelled, "已超时".to_owned()),
        ErrorCode::Cancelled => (StepStatus::Cancelled, "已取消".to_owned()),
        _ => (StepStatus::Failed, e.message),
    };
    let mut failed = outcomes;
    failed.push(StepOutcome {
        step: ActionStep { step: StepKind::PushTag, target: Some(name.to_owned()), status, message: Some(message) },
        output: None,
        started: false,
    });
    finish(&failed)
}

fn add(ctx: &ActionCtx, name: &str, target_oid: &str, tag_type: TagType, message: &str, force: bool, push_to_remote: Option<&str>, skip_remote_check: bool, destination: Option<&ReplacementDestination>) -> Result<ActionResult, AppError> {
    checks::check_tag_name(ctx, name)?;
    checks::verify_commit(ctx, target_oid)?;
    if message.len() > 65_536 { return Err(fail(ErrorCode::InvalidRequest, "标签消息超过 64 KiB")); }
    if message.contains('\0') { return Err(fail(ErrorCode::InvalidRequest, "标签消息不能包含 NUL")); }
    match tag_type {
        TagType::Annotated if message.is_empty() => return Err(fail(ErrorCode::InvalidRequest, "附注标签消息不能为空")),
        TagType::Lightweight if !message.is_empty() => return Err(fail(ErrorCode::InvalidRequest, "轻量标签不能带消息")),
        _ => {}
    }
    // A force tag replaces whichever tag now owns this name. The snapshot's
    // destination state (including absence) must still hold, or the write would
    // discard a tag the user never saw.
    if force {
        checks::verify_replacement(ctx, &format!("refs/tags/{name}"), destination)?;
    }
    // Validate the remote before creating the local tag, so an unknown name
    // cannot leave a confirmed local-only side effect behind.
    let selected = match push_to_remote {
        Some(remote) => { let names = [remote.to_owned()]; Some(super::remote::select_remotes(ctx, &names)?) }
        None => None,
    };
    let mut args = vec![OsString::from("tag")];
    if force { args.push(OsString::from("--force")); }
    let input;
    match tag_type {
        TagType::Annotated => {
            args.push(OsString::from(if ctx.write.sign_tags { "--sign" } else { "--annotate" }));
            // The action contract preserves the message byte-for-byte. Git's
            // default tag cleanup strips trailing blanks and spaces, so keep the
            // stdin payload verbatim instead of weakening the contract.
            args.extend([OsString::from("--cleanup=verbatim"), OsString::from("--file=-")]);
            input = message.as_bytes();
        }
        TagType::Lightweight => input = &[],
    }
    args.extend([OsString::from("--end-of-options"), OsString::from(name), OsString::from(target_oid)]);
    // Trace both requested types: Git config may turn a lightweight force
    // request into a signed tag, reusing the previous tag's message.
    let trace = selected.as_ref().and_then(|_| CreationTrace::open());
    let outcomes = vec![match &trace {
        Some(trace) => {
            let env = ctx.env.with_var("GIT_REFLOG_ACTION", &trace.token)
                .with_var("GIT_TRACE_REFS", trace.path.to_str().expect("validated trace path"));
            super::step_with_env(ctx, &env, false, StepKind::AddTag, Some(name.to_owned()), &args, input)
        }
        None => step(ctx, StepKind::AddTag, Some(name.to_owned()), &args, input),
    }];
    if outcomes[0].step.status != StepStatus::Succeeded { return Ok(finish(&outcomes)); }
    let Some(selected) = selected else { return Ok(finish(&outcomes)); };
    let raw = format!("refs/tags/{name}");
    let expected_old = destination.filter(|_| force).map(|d| d.object_oid.as_str());
    let Some(created) = trace.and_then(|trace| trace.created_oid(&raw, expected_old, ctx.repo.format)) else {
        return Ok(push_failure(outcomes, name, fail(ErrorCode::RepositoryChanged, "标签创建后无法证明本次创建的对象（缺少可验证的 Git 引用事务记录）")));
    };
    if let Err(e) = checks::verify_created_tag(ctx, &raw, &created, target_oid) {
        return Ok(push_failure(outcomes, name, e));
    }
    let pushed = match super::remote::push_tag_target(ctx, name, name.as_bytes(), target_oid, &created, &selected, skip_remote_check) {
        Ok(pushed) => pushed,
        Err(e) => return Ok(push_failure(outcomes, name, e)),
    };
    if pushed.status == ActionStatus::ConfirmationRequired {
        // The local tag was created; the caller confirms a separate pushTag.
        let mut result = finish(&outcomes);
        result.status = ActionStatus::ConfirmationRequired;
        result.confirmation = pushed.confirmation;
        result.notices = pushed.notices;
        return Ok(result);
    }
    let mut result = finish(&outcomes);
    result.status = pushed.status;
    result.steps.extend(pushed.steps);
    result.notices.extend(pushed.notices);
    result.refresh = result.refresh || pushed.refresh;
    Ok(result)
}

fn delete(ctx: &ActionCtx, r: &crate::session::ResolvedRef, delete_on_remote: Option<&str>) -> Result<ActionResult, AppError> {
    checks::verify_ref(ctx, r)?;
    let remote = match delete_on_remote {
        Some(name) => { let names = [name.to_owned()]; Some(super::remote::select_remotes(ctx, &names)?.into_iter().next().expect("one remote")) }
        None => None,
    };
    let mut outcomes = Vec::new();
    if let Some(remote) = remote {
        let mut refspec = b"refs/tags/".to_vec();
        refspec.extend_from_slice(r.short.as_encoded_bytes());
        let args = vec![
            OsString::from("push"), OsString::from("--delete"), OsString::from("--end-of-options"),
            OsString::from_vec(remote), OsString::from_vec(refspec),
        ];
        let outcome = super::net_step(ctx, StepKind::DeleteRemoteTag, Some(ref_target(r)), &args, &[]);
        let stop = outcome.step.status != StepStatus::Succeeded;
        outcomes.push(outcome);
        if stop { return Ok(finish(&outcomes)); }
    }
    let args = vec![OsString::from("tag"), OsString::from("--delete"), OsString::from("--end-of-options"), r.short.clone()];
    outcomes.push(step(ctx, StepKind::DeleteTag, Some(ref_target(r)), &args, &[]));
    Ok(finish(&outcomes))
}
