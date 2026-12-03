use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

use crate::types::{AppError,DiffStatus,ErrorCode,Warning,Comparison,ComparisonFrom,ComparisonTo,validate_oid};
use super::{Runner,GitExec,Repo,Budget,WorktreeGuard};

const LIST_CAP:usize=8*1024*1024;
const PATCH_CAP:usize=2*1024*1024;
const BLOB_CAP:usize=2*1024*1024;
const NUL_SCAN:usize=8000;
const WORKTREE_LIST_CAP:usize=16*1024*1024;
const WORKTREE_PATCH_CAP:usize=2*1024*1024;

fn compare_oid(oid:&str,repo:&Repo)->Result<(),AppError> {
    validate_oid(oid,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid compare commit ID"))
}
fn mismatch()->AppError {super::process::error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison")}
fn comparison(from:&ComparisonFrom,to:&str)->Comparison {
    Comparison {from:from.clone(),to:ComparisonTo::Commit{oid:to.into()},parent_index:None}
}
fn selected_paths(change:&super::details::NativeChange)->Result<Vec<OsString>,AppError> {
    let mut paths=Vec::new();for side in [&change.from,&change.to].into_iter().flatten() {
        super::validate_tree_path(&side.path)?;
        let path=OsString::from_vec(side.path.clone());if !paths.contains(&path) {paths.push(path);}
    }
    if paths.is_empty() {return Err(mismatch());}Ok(paths)
}
fn patch_args(comparison:&Comparison,selected:&[OsString])->Vec<OsString> {
    // Start from the same comparison and rename policy as the raw/numstat list,
    // then swap the list format for a bounded patch. `--attr-source` precedes
    // the subcommand because Git only accepts it as a global option.
    let mut args=super::details::diff_args(comparison,true);
    args.retain(|arg|arg!="--raw"&&arg!="-z"&&arg!="--no-abbrev");
    let boundary=args.iter().position(|arg|arg=="--").expect("diff args always contain a path boundary");
    args.splice(boundary..boundary,["-p","--unified=3","--diff-algorithm=myers","--src-prefix=a/","--dst-prefix=b/"].iter().map(OsString::from));
    args.extend(selected.iter().cloned());args
}

/// File list and numstat for any two commits, independent of ancestry.
pub(crate) fn read_compare(r:&Runner,g:&GitExec,repo:&Repo,from:&str,to:&str,b:&Budget)->Result<(Vec<super::details::NativeChange>,Vec<Warning>),AppError> {
    compare_oid(from,repo)?;compare_oid(to,repo)?;
    let comparison=comparison(&ComparisonFrom::Commit{oid:from.into()},to);
    let mut warnings=Vec::new();
    let raw=super::history::run(r,g,repo,&super::details::diff_args(&comparison,true),&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&raw,&mut warnings)?;
    let mut changes=super::parse_raw(&raw.stdout,repo.format)?;
    let stats=super::history::run(r,g,repo,&super::details::diff_args(&comparison,false),&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&stats,&mut warnings)?;
    super::details::pair_numstat(&stats.stdout,&mut changes)?;
    Ok((changes,warnings))
}

/// Patch for one change in a comparison. The changed path is re-listed first
/// and must match the frozen binding; the first-parent rule of read_file_diff
/// deliberately does not apply here.
pub(crate) fn read_compare_diff(r:&Runner,g:&GitExec,repo:&Repo,from:&ComparisonFrom,to:&str,change:&super::details::NativeChange,decoder:&crate::encoding::TextDecoder,b:&Budget)->Result<(DiffStatus,Option<String>,Vec<Warning>),AppError> {
    compare_oid(to,repo)?;
    if let ComparisonFrom::Commit{oid}=from {compare_oid(oid,repo)?;}
    let comparison=comparison(from,to);
    let selected=selected_paths(change)?;
    let mut warnings=Vec::new();
    let mut args=super::details::diff_args(&comparison,true);args.extend(selected.iter().cloned());
    let raw=super::history::run(r,g,repo,&args,&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&raw,&mut warnings)?;
    let mut actual=super::parse_raw(&raw.stdout,repo.format)?;
    let mut args=super::details::diff_args(&comparison,false);args.extend(selected.iter().cloned());
    let stats=super::history::run(r,g,repo,&args,&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&stats,&mut warnings)?;
    super::details::pair_numstat(&stats.stdout,&mut actual)?;
    super::verify_selected_change(&actual,change)?;
    if [&change.from,&change.to].into_iter().flatten().any(|side|side.kind==crate::types::ObjectKind::Gitlink) {return Ok((DiffStatus::Submodule,None,warnings));}
    if change.additions.is_none()&&change.deletions.is_none() {return Ok((DiffStatus::Binary,None,warnings));}
    match super::history::run(r,g,repo,&patch_args(&comparison,&selected),&[],PATCH_CAP,15,b) {
        Err(e) if super::diff::patch_stdout_limit(&e)=>Ok((DiffStatus::TooLarge,None,warnings)),
        Err(e)=>Err(e),
        Ok(output)=>{
            super::details::accept_diff_output(&output,&mut warnings)?;
            match decoder.decode(output.stdout) {
                Some(patch)=>Ok((DiffStatus::Text,Some(patch),warnings)),
                None=>Ok((DiffStatus::UnsupportedEncoding,None,warnings)),
            }
        },
    }
}

#[derive(Debug,Clone,PartialEq,Eq)]
pub(crate) enum WorkingPath {Same(Vec<u8>),Renamed(Vec<u8>),Deleted}

fn working_oid(commit:&str,repo:&Repo)->Result<(),AppError> {
    validate_oid(commit,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid working-tree base commit ID"))
}
fn selected_working_paths(paths:&[Vec<u8>])->Result<Vec<OsString>,AppError> {
    let mut selected=Vec::new();
    for path in paths {
        super::validate_tree_path(path)?;
        let value=OsString::from_vec(path.clone());
        if !selected.contains(&value) {selected.push(value);}
    }
    if selected.is_empty() {return Err(super::process::error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison"));}
    Ok(selected)
}
/// A literal path operand is also a directory prefix to Git. Require the raw
/// records to be exactly the requested single path or rename pair so a staged
/// child like `a/child` can never change the target's status or patch.
fn verify_working_selection(actual:&[super::details::NativeChange],paths:&[Vec<u8>])->Result<(),AppError> {
    if actual.is_empty() {return Ok(());}
    let matches=match (actual,paths) {
        ([change],[path])=>{
            change.from.as_ref().is_some_and(|side|side.path==*path)
                && change.to.as_ref().is_none_or(|side|side.path==*path)
        },
        ([change],[from,to])=>{
            from!=to
                && change.from.as_ref().is_some_and(|side|side.path==*from)
                && change.to.as_ref().is_some_and(|side|side.path==*to)
        },
        _=>false,
    };
    if matches {Ok(())} else {Err(mismatch())}
}
fn working_list_args(guard:&WorktreeGuard,commit:&str,raw:bool,paths:&[OsString])->Vec<OsString> {
    let mut values:Vec<OsString>=vec![OsString::from("diff-index")];
    values.push(OsString::from(if raw {"--raw"}else{"--numstat"}));values.push(OsString::from("-z"));
    if raw {values.push(OsString::from("--no-abbrev"));}
    values.extend(["--find-renames=50%","-l200","--no-ext-diff","--no-textconv","--ignore-submodules=dirty"].iter().map(OsString::from));
    values.push(OsString::from(commit));values.push(OsString::from("--"));values.extend(paths.iter().cloned());
    guard.guarded(&values)
}
fn working_patch_args(guard:&WorktreeGuard,commit:&str,paths:&[OsString])->Vec<OsString> {
    let mut values:Vec<OsString>=vec![OsString::from("diff-index"),OsString::from("-p"),OsString::from("--unified=3"),OsString::from("--diff-algorithm=myers"),OsString::from("--src-prefix=a/"),OsString::from("--dst-prefix=b/"),OsString::from("--find-renames=50%"),OsString::from("-l200"),OsString::from("--no-ext-diff"),OsString::from("--no-textconv"),OsString::from("--ignore-submodules=dirty"),OsString::from(commit),OsString::from("--")];
    values.extend(paths.iter().cloned());guard.guarded(&values)
}

/// Locate the worktree path for a file at commit C. The raw list is read
/// without a pathspec so rename detection can see both sides; a rename is
/// published with its new path (#480), and a deletion has no worktree path.
pub(crate) fn find_working_path(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,commit:&str,path:&[u8],b:&Budget)->Result<WorkingPath,AppError> {
    working_oid(commit,repo)?;super::validate_tree_path(path)?;
    let output=super::history::run(r,g,repo,&working_list_args(guard,commit,true,&[]),&[],WORKTREE_LIST_CAP,10,b)?;
    let mut warnings=Vec::new();super::details::accept_diff_output(&output,&mut warnings)?;
    for change in super::worktree::parse_raw_worktree(&output.stdout,repo.format)? {
        if change.from.as_ref().is_some_and(|side|side.path==path) {
            return match change.status {
                crate::types::ChangeStatus::R=>match change.to.as_ref() {
                    Some(side)=>Ok(WorkingPath::Renamed(side.path.clone())),
                    None=>Err(super::process::error(ErrorCode::ParseError,"Rename has no right side")),
                },
                crate::types::ChangeStatus::D=>Ok(WorkingPath::Deleted),
                _=>Ok(WorkingPath::Same(path.to_vec())),
            };
        }
    }
    Ok(WorkingPath::Same(path.to_vec()))
}

/// Patch for a selected worktree path set. A single-path rename needs both the
/// old and new paths so rename detection can pair them; the raw/numstat pass
/// keeps the SP2 binary and gitlink rules without trusting the binding text.
pub(crate) fn read_working_diff(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,commit:&str,paths:&[Vec<u8>],decoder:&crate::encoding::TextDecoder,b:&Budget)->Result<(DiffStatus,Option<String>,Vec<Warning>),AppError> {
    working_oid(commit,repo)?;
    let selected=selected_working_paths(paths)?;
    let mut warnings=guard.warnings().to_vec();
    let raw=super::history::run(r,g,repo,&working_list_args(guard,commit,true,&selected),&[],WORKTREE_LIST_CAP,10,b)?;
    super::details::accept_diff_output(&raw,&mut warnings)?;
    let mut actual=super::worktree::parse_raw_worktree(&raw.stdout,repo.format)?;
    let stats=super::history::run(r,g,repo,&working_list_args(guard,commit,false,&selected),&[],WORKTREE_LIST_CAP,10,b)?;
    super::details::accept_diff_output(&stats,&mut warnings)?;
    super::details::pair_numstat(&stats.stdout,&mut actual)?;
    verify_working_selection(&actual,paths)?;
    if actual.is_empty() {return Ok((DiffStatus::Text,Some(String::new()),warnings));}
    if actual.iter().any(|change|[&change.from,&change.to].into_iter().flatten().any(|side|side.kind==crate::types::ObjectKind::Gitlink)) {
        return Ok((DiffStatus::Submodule,None,warnings));
    }
    if actual.iter().any(|change|change.additions.is_none()&&change.deletions.is_none()) {
        return Ok((DiffStatus::Binary,None,warnings));
    }
    match super::history::run(r,g,repo,&working_patch_args(guard,commit,&selected),&[],WORKTREE_PATCH_CAP,15,b) {
        Err(e) if super::diff::patch_stdout_limit(&e)=>Ok((DiffStatus::TooLarge,None,warnings)),
        Err(e)=>Err(e),
        Ok(output)=>{
            super::details::accept_diff_output(&output,&mut warnings)?;
            match decoder.decode(output.stdout) {
                Some(patch)=>Ok((DiffStatus::Text,Some(patch),warnings)),
                None=>Ok((DiffStatus::UnsupportedEncoding,None,warnings)),
            }
        },
    }
}

fn blob_size(bytes:&[u8])->Result<u64,AppError> {
    let body=bytes.strip_suffix(b"\n").ok_or_else(||super::process::error(ErrorCode::ParseError,"Invalid blob size framing"))?;
    if body.is_empty()||!body.iter().all(u8::is_ascii_digit) {return Err(super::process::error(ErrorCode::ParseError,"Invalid blob size"));}
    std::str::from_utf8(body).unwrap().parse().map_err(|_|super::process::error(ErrorCode::ParseError,"Blob size overflow"))
}

/// Read one blob for a versioned file view. The size probe runs first so a
/// blob over 2 MiB is never loaded; the content read remains strict.
pub(crate) fn read_blob_text(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,decoder:&crate::encoding::TextDecoder,b:&Budget)->Result<(DiffStatus,Option<String>),AppError> {
    let Some(bytes)=read_blob_bytes(r,g,repo,oid,b)? else {return Ok((DiffStatus::TooLarge,None));};
    if bytes.iter().take(NUL_SCAN).any(|byte|*byte==0) {return Ok((DiffStatus::Binary,None));}
    match decoder.decode(bytes) {
        Some(text)=>Ok((DiffStatus::Text,Some(text))),
        None=>Ok((DiffStatus::UnsupportedEncoding,None)),
    }
}
pub(super) fn read_blob_bytes(r:&Runner,g:&GitExec,repo:&Repo,oid:&str,b:&Budget)->Result<Option<Vec<u8>>,AppError> {
    validate_oid(oid,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid blob ID"))?;
    let size=super::strict_run(r,g,repo,&[OsString::from("cat-file"),OsString::from("-s"),OsString::from(oid)],&[],64,5,b)?;
    if size.status!=0||!size.stderr.is_empty() {return Err(super::strict_failed(&size));}
    if blob_size(&size.stdout)?>BLOB_CAP as u64 {return Ok(None);}
    let output=super::strict_run(r,g,repo,&[OsString::from("cat-file"),OsString::from("blob"),OsString::from(oid)],&[],BLOB_CAP,10,b)?;
    if output.status!=0||!output.stderr.is_empty() {return Err(super::strict_failed(&output));}
    Ok(Some(output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compare_args_match_spec_and_support_the_empty_tree() {
        let from="a".repeat(40);let to="b".repeat(40);let path=OsString::from("old.txt");
        let c=comparison(&ComparisonFrom::Commit{oid:from.clone()},&to);
        let args=crate::git::details::diff_args(&c,true);
        // Attribute source is the right-hand endpoint, never the left one.
        assert_eq!(args[0],OsString::from(format!("--attr-source={to}")));assert!(!args.iter().any(|a|a.to_string_lossy()==format!("--attr-source={from}")));assert_eq!(args[1],"diff-tree");
        for flag in ["-r","--raw","-z","--no-abbrev","--no-commit-id","--find-renames=50%","-l200","--no-ext-diff","--no-textconv","--no-color","--no-relative","--ignore-submodules=none","--submodule=short"] {assert!(args.iter().any(|a|a==flag),"{flag}");}
        for flag in ["-m","--cc","--remerge-diff","--textconv","--ext-diff","--binary"] {assert!(!args.iter().any(|a|a==flag),"{flag}");}
        let mut listed=args;listed.extend([path.clone()]);
        let boundary=listed.iter().position(|a|a=="--").unwrap();assert_eq!(&listed[boundary+1..],&[path.clone()]);
        let root=comparison(&ComparisonFrom::EmptyTree,&to);
        let root_args=crate::git::details::diff_args(&root,true);
        assert!(root_args.iter().any(|a|a=="--root"));
        let patch=patch_args(&root,&[path.clone()]);
        for flag in ["-p","--unified=3","--diff-algorithm=myers","--src-prefix=a/","--dst-prefix=b/"] {assert!(patch.iter().any(|a|a==flag),"{flag}");}
        for flag in ["--raw","--numstat","-z","--no-abbrev"] {assert!(!patch.iter().any(|a|a==flag),"{flag}");}
        let bad=crate::git::RawSide{path:b"../outside".to_vec(),mode:"100644".into(),oid:"b".repeat(40),kind:crate::types::ObjectKind::Blob};
        let change=crate::git::NativeChange{status:crate::types::ChangeStatus::A,from:None,to:Some(bad),additions:Some(1),deletions:Some(0),similarity:None};
        assert_eq!(selected_paths(&change).unwrap_err().code,ErrorCode::ParseError);
        let empty=crate::git::NativeChange{status:crate::types::ChangeStatus::A,from:None,to:None,additions:Some(1),deletions:Some(0),similarity:None};
        assert_eq!(selected_paths(&empty).unwrap_err().code,ErrorCode::DiffMismatch);
    }
}
