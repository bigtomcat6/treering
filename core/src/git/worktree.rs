use std::collections::{HashMap,HashSet};
use std::ffi::{CStr,CString,OsString};
use std::os::unix::ffi::{OsStrExt,OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path,PathBuf};
use std::time::Duration;

use crate::types::{AppError,ChangeStatus,DiffStatus,ErrorCode,ObjectFormat,ObjectKind,Warning};
use super::{Runner,GitExec,Repo,Budget,NativeChange,RawSide,WorktreeBytes,WorktreeGuard};
use super::process::{error,ProcessOutput,ProcessPolicy,GIT_ARGS};

const CHANGES_LIMIT:usize=10_000;
const LIST_CAP:usize=16*1024*1024;
const NUMSTAT_CAP:usize=8*1024*1024;
const UNTRACKED_CAP:usize=16*1024*1024;
const PATCH_CAP:usize=2*1024*1024;

#[derive(Debug)]
pub(crate) struct UncommittedData {pub(crate) tracked:Vec<NativeChange>,pub(crate) recreated:Vec<NativeChange>,pub(crate) untracked:Vec<(Vec<u8>,String)>,pub(crate) warnings:Vec<Warning>}

fn malformed(message:&str)->AppError {super::process::error(ErrorCode::ParseError,message)}
fn nul<'a>(rest:&mut &'a [u8])->Result<&'a [u8],AppError> {
    let n=rest.iter().position(|b|*b==0).ok_or_else(||malformed("Missing NUL framing"))?;
    let field=&rest[..n];*rest=&rest[n+1..];Ok(field)
}
fn full_oid(bytes:&[u8],format:ObjectFormat)->Result<String,AppError> {
    let value=std::str::from_utf8(bytes).map_err(|_|malformed("Non-ASCII object ID"))?;
    crate::types::validate_oid(value,format).map_err(|_|malformed("Invalid complete object ID"))?;
    Ok(value.to_ascii_lowercase())
}
fn mode(bytes:&[u8])->Result<&[u8],AppError> {
    if bytes.len()!=6||!bytes.iter().all(|b|(b'0'..=b'7').contains(b)) {return Err(malformed("Invalid six-octal mode"));}
    Ok(bytes)
}
fn object_kind(mode:&[u8])->Result<crate::types::ObjectKind,AppError> {
    if mode==b"160000" {Ok(crate::types::ObjectKind::Gitlink)}
    else if mode==b"120000"||mode.starts_with(b"100") {Ok(crate::types::ObjectKind::Blob)}
    else {Err(malformed("Unsupported tree entry mode"))}
}
fn old_side(path:&[u8],mode_bytes:&[u8],id:&[u8],format:ObjectFormat)->Result<Option<super::details::RawSide>,AppError> {
    super::validate_tree_path(path)?;let mode_bytes=mode(mode_bytes)?;
    let oid=full_oid(id,format)?;let zero=oid.bytes().all(|b|b==b'0');
    if mode_bytes==b"000000" {return if zero {Ok(None)}else{Err(malformed("Absent mode has nonzero object"))};}
    if zero {return Err(malformed("Present mode has zero object"));}
    Ok(Some(super::details::RawSide{path:path.to_vec(),mode:std::str::from_utf8(mode_bytes).unwrap().into(),oid,kind:object_kind(mode_bytes)?}))
}
fn worktree_side(path:&[u8],mode_bytes:&[u8],id:&[u8],format:ObjectFormat)->Result<Option<super::details::RawSide>,AppError> {
    super::validate_tree_path(path)?;let mode_bytes=mode(mode_bytes)?;
    let zero=id.iter().all(|b|*b==b'0');
    if mode_bytes==b"000000" {
        if zero {return Ok(None);}
        return Err(malformed("Absent mode has nonzero object"));
    }
    if !zero {full_oid(id,format)?;}
    // The worktree side never exposes an object ID, even when Git reports the
    // staged index blob for a partially staged path. Normalizing also keeps a
    // re-read comparable with the exact binding taken for details.
    Ok(Some(super::details::RawSide{path:path.to_vec(),mode:std::str::from_utf8(mode_bytes).unwrap().into(),oid:"0".repeat(match format {ObjectFormat::Sha1=>40,ObjectFormat::Sha256=>64}),kind:object_kind(mode_bytes)?}))
}
pub(crate) fn parse_raw_worktree(bytes:&[u8],format:ObjectFormat)->Result<Vec<super::details::NativeChange>,AppError> {
    parse_ordered_raw_worktree(bytes,format,false)
}
fn parse_ordered_raw_worktree(bytes:&[u8],format:ObjectFormat,reverse:bool)->Result<Vec<super::details::NativeChange>,AppError> {
    if bytes.len()>LIST_CAP {return Err(super::process::error(ErrorCode::OutputLimit,"Worktree raw list exceeded byte limit"));}
    let mut rest=bytes;let mut changes=Vec::new();let mut seen=HashSet::new();
    while !rest.is_empty() {
        if changes.len()>=CHANGES_LIMIT {return Err(super::process::error(ErrorCode::OutputLimit,"Worktree change list exceeded item limit"));}
        let header=nul(&mut rest)?.strip_prefix(b":").ok_or_else(||malformed("Invalid raw prefix"))?;
        let h=header.split(|b|*b==b' ').collect::<Vec<_>>();
        if h.len()!=5||h.iter().any(|v|v.is_empty()||!v.is_ascii()) {return Err(malformed("Invalid raw header"));}
        let (status,similarity)=match h[4] {
            b"A"=>(ChangeStatus::A,None),b"M"=>(ChangeStatus::M,None),b"D"=>(ChangeStatus::D,None),b"T"=>(ChangeStatus::T,None),
            // `diff-index` usually reports a conflicted path as M, but an
            // unmerged record is still accepted and published as a single M.
            b"U"=>(ChangeStatus::M,None),
            s if s.starts_with(b"R")=>{
                let score=&s[1..];if score.is_empty()||!score.iter().all(u8::is_ascii_digit) {return Err(malformed("Invalid rename score"));}
                let score=std::str::from_utf8(score).unwrap().parse::<u8>().ok().filter(|s|*s<=100).ok_or_else(||malformed("Rename score out of range"))?;
                (ChangeStatus::R,Some(score))
            },_=>return Err(malformed("Unknown raw status or score")),
        };
        let old=nul(&mut rest)?;let new=if status==ChangeStatus::R {nul(&mut rest)?}else{old};
        let (from,to)=if reverse {
            (worktree_side(old,h[0],h[2],format)?,old_side(new,h[1],h[3],format)?)
        }else{
            (old_side(old,h[0],h[2],format)?,worktree_side(new,h[1],h[3],format)?)
        };
        let valid=match status {ChangeStatus::A=>from.is_none()&&to.is_some(),ChangeStatus::D=>from.is_some()&&to.is_none(),ChangeStatus::M|ChangeStatus::T|ChangeStatus::R=>from.is_some()&&to.is_some()};
        if !valid {return Err(malformed("Raw status/null sides disagree"));}
        if let (Some(a),Some(b))=(&from,&to) {
            if status==ChangeStatus::R&&a.path==b.path {return Err(malformed("Rename repeats the same path"));}
            if (status==ChangeStatus::T)==(a.mode[..3]==b.mode[..3])&&status!=ChangeStatus::R {return Err(malformed("Raw type-change status disagrees with modes"));}
        }
        let key=(from.as_ref().map(|s|s.path.clone()),to.as_ref().map(|s|s.path.clone()));
        if !seen.insert(key) {continue;}
        changes.push(super::details::NativeChange{status,from,to,similarity,additions:None,deletions:None});
    }
    Ok(changes)
}
fn worktree_args(guard:&WorktreeGuard,base:&str,raw:bool,paths:&[OsString],reverse:bool)->Vec<OsString> {
    let mut values:Vec<OsString>=vec![format!("--attr-source={base}").into(),"diff-index".into(),"--no-ext-diff".into(),"--no-textconv".into(),"--find-renames=50%".into(),"-l200".into(),"--no-color".into(),"--no-relative".into(),"--ignore-submodules=dirty".into()];
    values.push(if raw {"--raw".into()}else{"--numstat".into()});values.push("-z".into());
    if raw {values.push("--no-abbrev".into());}
    if reverse {values.push("-R".into());}
    values.push(base.into());values.push("--".into());values.extend(paths.iter().cloned());
    guard.guarded(&values)
}
pub(crate) fn read_uncommitted(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,base:&str,untracked:bool,reverse:bool,b:&Budget)->Result<UncommittedData,AppError> {
    crate::types::validate_oid(base,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid uncommitted base commit ID"))?;
    let mut warnings=Vec::new();
    let raw=super::history::run(r,g,repo,&worktree_args(guard,base,true,&[],reverse),&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&raw,&mut warnings)?;
    let mut tracked=parse_ordered_raw_worktree(&raw.stdout,repo.format,reverse)?;
    let stats=super::history::run(r,g,repo,&worktree_args(guard,base,false,&[],reverse),&[],NUMSTAT_CAP,10,b)?;
    super::details::accept_diff_output(&stats,&mut warnings)?;
    super::details::pair_numstat(&stats.stdout,&mut tracked)?;
    let mut untracked_files=Vec::new();
    let mut recreated=Vec::new();
    if untracked {
        let args=guard.guarded(&[OsString::from("ls-files"),OsString::from("--others"),OsString::from("--exclude-standard"),OsString::from("-z")]);
        let output=super::history::run(r,g,repo,&args,&[],UNTRACKED_CAP,30,b)?;
        if output.status!=0||!output.stderr.is_empty() {return Err(super::history::failed(&output));}
        let body=if output.stdout.is_empty(){&[][..]}else{output.stdout.strip_suffix(&[0]).ok_or_else(||malformed("Missing untracked path NUL"))?};
        let mut total=0usize;
        let indexed_paths:HashMap<_,_>=tracked.iter().enumerate().flat_map(|(i,change)| {
            [&change.from,&change.to].into_iter().flatten().map(move |side|(side.path.as_slice(),i))
        }).collect();
        let mut replaced=HashSet::new();
        if !body.is_empty() {
            for path in body.split(|b|*b==0) {
                if path.is_empty() {return Err(malformed("Empty untracked path"));}
                super::validate_tree_path(path)?;
                total=total.checked_add(1).ok_or_else(||super::process::error(ErrorCode::OutputLimit,"Untracked path count overflow"))?;
                if let Some(&i)=indexed_paths.get(path) {
                    let change=&tracked[i];
                    if !replaced.insert(i)||change.status!=if reverse {ChangeStatus::A}else{ChangeStatus::D} {
                        return Err(error(ErrorCode::DiffMismatch,"Cannot reconcile an untracked path that overlaps a rename or another indexed change"));
                    }
                    let commit=commit_side(change,reverse).expect("indexed commit side");
                    let mode=untracked_mode(&repo.root,path)?.ok_or_else(recreated_mismatch)?;
                    if let Some(change)=recreated_change(r,g,repo,guard,commit,&mode,reverse,b)? {
                        recreated.push(change);
                    }
                } else if untracked_files.len()<CHANGES_LIMIT {
                    if let Some(mode)=untracked_mode(&repo.root,path)? {untracked_files.push((path.to_vec(),mode));}
                }
            }
        }
        let mut i=0;
        tracked.retain(|_| {let keep=!replaced.contains(&i);i+=1;keep});
        if total>CHANGES_LIMIT {warnings.push(Warning{code:"filesTruncated".into(),message:"未跟踪文件过多，已截断到 10000 项".into()});}
    }
    Ok(UncommittedData{tracked,recreated,untracked:untracked_files,warnings})
}
pub(crate) fn untracked_mode(root:&Path,path:&[u8])->Result<Option<String>,AppError> {
    let full=root.join(OsString::from_vec(path.to_vec()));
    inspect_file_mode(&full)
}
fn inspect_file_mode(full:&Path)->Result<Option<String>,AppError> {
    let metadata=match std::fs::symlink_metadata(full) {
        Ok(metadata)=>metadata,
        Err(e) if e.kind()==std::io::ErrorKind::NotFound=>return Ok(None),
        Err(e)=>return Err(super::process::error(ErrorCode::GitFailed,&format!("Cannot inspect untracked path: {e}"))),
    };
    let kind=metadata.file_type();
    if kind.is_symlink() {Ok(Some("120000".into()))}
    else if kind.is_file() {Ok(Some(if metadata.permissions().mode()&0o111!=0 {"100755".into()}else{"100644".into()}))}
    else {Ok(None)}
}

pub(crate) fn verify_untracked(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,path:&[u8],mode:&str,b:&Budget)->Result<(),AppError> {
    let full=super::validate_worktree_path(&repo.root,path)?;
    let args=guard.guarded(&["ls-files".into(),"--others".into(),"--exclude-standard".into(),"-z".into(),"--".into(),OsString::from_vec(path.to_vec())]);
    let output=super::strict_run(r,g,repo,&args,&[],1024*1024,10,b)?;
    if output.status!=0||!output.stderr.is_empty() {return Err(super::strict_failed(&output));}
    if output.stdout.strip_suffix(&[0])!=Some(path)||inspect_file_mode(&full)?.as_deref()!=Some(mode) {
        return Err(recreated_mismatch());
    }
    Ok(())
}

fn recreated_mismatch()->AppError {error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison")}
fn recreated_limit()->AppError {error(ErrorCode::OutputLimit,"Cannot verify an untracked replacement: one side exceeds the 2 MiB read limit")}
fn commit_side(change:&NativeChange,reverse:bool)->Option<&RawSide> {if reverse {change.to.as_ref()}else{change.from.as_ref()}}

fn recreated_bytes(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,path:&[u8],mode:&str,b:&Budget)->Result<(Vec<u8>,String),AppError> {
    verify_untracked(r,g,repo,guard,path,mode,b)?;
    let WorktreeBytes::Bytes(bytes)=super::read_worktree_bytes(&repo.root,path,PATCH_CAP)? else {return Err(recreated_limit());};
    let args=["hash-object".into(),"--no-filters".into(),"--stdin".into()];
    let out=super::strict_run(r,g,repo,&args,&bytes,128,10,b)?;
    if out.status!=0||!out.stderr.is_empty() {return Err(super::strict_failed(&out));}
    let oid=full_oid(out.stdout.strip_suffix(b"\n").ok_or_else(||malformed("Missing blob hash terminator"))?,repo.format)?;
    Ok((bytes,oid))
}

pub(crate) fn read_recreated_bytes(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,side:&RawSide,b:&Budget)->Result<Vec<u8>,AppError> {
    let (bytes,oid)=recreated_bytes(r,g,repo,guard,&side.path,&side.mode,b)?;
    if oid!=side.oid {return Err(recreated_mismatch());}
    Ok(bytes)
}

fn recreated_change(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,commit:&RawSide,mode:&str,reverse:bool,b:&Budget)->Result<Option<NativeChange>,AppError> {
    if !matches!((commit.mode.as_str(),mode),("100644"|"100755","100644"|"100755")|("120000","120000")) {
        return Err(error(ErrorCode::DiffMismatch,"Cannot compare an untracked replacement across these entry types"));
    }
    let (bytes,oid)=recreated_bytes(r,g,repo,guard,&commit.path,mode,b)?;
    if oid==commit.oid&&mode==commit.mode {return Ok(None);}
    let worktree=RawSide{path:commit.path.clone(),mode:mode.into(),oid,kind:ObjectKind::Blob};
    let (scratch,paths)=recreated_pair(r,g,repo,commit,&worktree,&bytes,reverse,b)?;
    let out=snapshot_diff(r,g,repo,&scratch,&paths,true,b)?;
    let suffix=[b"\t\0".as_slice(),paths[0].as_bytes(),b"\0",paths[1].as_bytes(),b"\0"].concat();
    let counts=out.stdout.strip_suffix(suffix.as_slice()).ok_or_else(||malformed("Unexpected untracked replacement numstat paths"))?;
    let i=counts.iter().position(|byte|*byte==b'\t').ok_or_else(||malformed("Missing replacement numstat counts"))?;
    let (a,d)=(&counts[..i],&counts[i+1..]);
    let (additions,deletions)=if (a,d)==(b"-",b"-") {(None,None)}else{(Some(super::details::count(a)?),Some(super::details::count(d)?))};
    let (from,to)=if reverse {(worktree,commit.clone())}else{(commit.clone(),worktree)};
    Ok(Some(NativeChange{status:ChangeStatus::M,from:Some(from),to:Some(to),similarity:None,additions,deletions}))
}

// Sandboxed plain files let Git compare the verified bytes without adding
// either side to the repository's index or object store. Git emits a/ and b/
// directly from these exact raw paths, not from a rewritten patch.
struct DiffScratch(PathBuf);
impl Drop for DiffScratch {fn drop(&mut self) {let _=std::fs::remove_dir_all(&self.0);}}
fn scratch_error(e:std::io::Error)->AppError {error(ErrorCode::GitFailed,&format!("Cannot prepare private untracked comparison files: {e}"))}

fn recreated_pair(r:&Runner,g:&GitExec,repo:&Repo,commit:&RawSide,worktree:&RawSide,bytes:&[u8],reverse:bool,b:&Budget)->Result<(DiffScratch,[OsString;2]),AppError> {
    let old=super::compare::read_blob_bytes(r,g,repo,&commit.oid,b)?.ok_or_else(recreated_limit)?;
    let temp=std::env::temp_dir().canonicalize().map_err(scratch_error)?;
    if [&repo.root,&repo.git_dir,&repo.common_dir].iter().any(|root|temp.starts_with(root)) {
        return Err(error(ErrorCode::InvalidFile,"The temporary directory for this comparison must be outside the repository"));
    }
    let mut name=CString::new(temp.join("treering-diff-XXXXXX").as_os_str().as_bytes()).map_err(|_|malformed("Invalid temporary directory path"))?.into_bytes_with_nul();
    // mkdtemp creates an exclusive 0700 directory and changes only the Xs.
    let dir=unsafe {libc::mkdtemp(name.as_mut_ptr().cast())};
    if dir.is_null() {return Err(scratch_error(std::io::Error::last_os_error()));}
    let scratch=DiffScratch(PathBuf::from(OsString::from_vec(unsafe {CStr::from_ptr(dir)}.to_bytes().to_vec())));
    let sides=if reverse {[(worktree,bytes),(commit,old.as_slice())]}else{[(commit,old.as_slice()),(worktree,bytes)]};
    let paths=[b"a/",b"b/"].map(|prefix|OsString::from_vec([prefix.as_slice(),commit.path.as_slice()].concat()));
    for ((side,bytes),path) in sides.into_iter().zip(&paths) {
        let file=scratch.0.join(path);
        std::fs::create_dir_all(file.parent().unwrap()).map_err(scratch_error)?;
        if side.mode=="120000" {
            std::os::unix::fs::symlink(OsString::from_vec(bytes.to_vec()),&file).map_err(scratch_error)?;
        } else {
            std::fs::write(&file,bytes).map_err(scratch_error)?;
            std::fs::set_permissions(&file,std::fs::Permissions::from_mode(if side.mode=="100755" {0o700}else{0o600})).map_err(scratch_error)?;
        }
    }
    Ok((scratch,paths))
}

fn snapshot_diff(r:&Runner,g:&GitExec,repo:&Repo,scratch:&DiffScratch,paths:&[OsString;2],stats:bool,b:&Budget)->Result<ProcessOutput,AppError> {
    let mut args:Vec<OsString>=GIT_ARGS.iter().map(OsString::from).collect();
    // The verified Git dir supplies the object format (including SHA-256);
    // --no-index reads only the two sandboxed paths, with helpers disabled.
    args.extend(["--git-dir".into(),repo.git_dir.as_os_str().to_owned(),"--work-tree".into(),scratch.0.as_os_str().to_owned()]);
    args.extend(["-c","diff.mnemonicPrefix=false","diff","--no-index","--no-prefix","--no-relative","--no-color","--no-ext-diff","--no-textconv","--no-renames","--diff-algorithm=myers"].map(OsString::from));
    args.extend(if stats {["--numstat","-z"]}else{["-p","--unified=3"]}.map(OsString::from));
    args.push("--".into());args.extend_from_slice(paths);
    let out=r.run(&g.path,&scratch.0,&args,&[],ProcessPolicy{timeout:Duration::from_secs(15),stdout_cap:PATCH_CAP,stderr_cap:64*1024},b)?;
    if out.status!=1||!out.stderr.is_empty()||out.stdout.is_empty() {return Err(super::strict_failed(&out));}
    Ok(out)
}

pub(crate) fn read_recreated_diff(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,change:&NativeChange,reverse:bool,decoder:&crate::encoding::TextDecoder,b:&Budget)->Result<(DiffStatus,Option<String>,Vec<Warning>),AppError> {
    let commit=commit_side(change,reverse).ok_or_else(recreated_mismatch)?;
    let worktree=commit_side(change,!reverse).ok_or_else(recreated_mismatch)?;
    let bytes=read_recreated_bytes(r,g,repo,guard,worktree,b)?;
    let warnings=guard.warnings().to_vec();
    if change.additions.is_none() {return Ok((DiffStatus::Binary,None,warnings));}
    let (scratch,paths)=recreated_pair(r,g,repo,commit,worktree,&bytes,reverse,b)?;
    match snapshot_diff(r,g,repo,&scratch,&paths,false,b) {
        Err(e) if super::diff::patch_stdout_limit(&e)=>Ok((DiffStatus::TooLarge,None,warnings)),
        Err(e)=>Err(e),
        Ok(out)=>match decoder.decode(out.stdout) {
            Some(patch)=>Ok((DiffStatus::Text,Some(patch),warnings)),
            None=>Ok((DiffStatus::UnsupportedEncoding,None,warnings)),
        },
    }
}
pub(crate) fn read_worktree_diff(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,base:&str,change:&super::details::NativeChange,reverse:bool,decoder:&crate::encoding::TextDecoder,b:&Budget)->Result<(crate::types::DiffStatus,Option<String>,Vec<Warning>),AppError> {
    crate::types::validate_oid(base,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid uncommitted base commit ID"))?;
    let paths=change_paths(change)?;
    let mut warnings=guard.warnings().to_vec();
    let raw=super::history::run(r,g,repo,&worktree_args(guard,base,true,&paths,reverse),&[],LIST_CAP,10,b)?;
    super::details::accept_diff_output(&raw,&mut warnings)?;
    let mut actual=parse_ordered_raw_worktree(&raw.stdout,repo.format,reverse)?;
    let stats=super::history::run(r,g,repo,&worktree_args(guard,base,false,&paths,reverse),&[],NUMSTAT_CAP,10,b)?;
    super::details::accept_diff_output(&stats,&mut warnings)?;
    super::details::pair_numstat(&stats.stdout,&mut actual)?;
    super::verify_selected_change(&actual,change)?;
    if [&change.from,&change.to].into_iter().flatten().any(|side|side.kind==crate::types::ObjectKind::Gitlink) {
        return Ok((crate::types::DiffStatus::Submodule,None,warnings));
    }
    if change.additions.is_none()&&change.deletions.is_none() {return Ok((crate::types::DiffStatus::Binary,None,warnings));}
    let mut args=worktree_args(guard,base,true,&paths,reverse);
    args.retain(|arg|arg!="--raw"&&arg!="-z"&&arg!="--no-abbrev");
    let boundary=args.iter().position(|arg|arg=="--").ok_or_else(||malformed("Missing worktree diff boundary"))?;
    // Git swaps the configured prefixes with -R; keep a/ on the left.
    let (src,dst)=if reverse {("--src-prefix=b/","--dst-prefix=a/")}else{("--src-prefix=a/","--dst-prefix=b/")};
    args.splice(boundary..boundary,["-p","--unified=3","--diff-algorithm=myers",src,dst].iter().map(OsString::from));
    match super::history::run(r,g,repo,&args,&[],PATCH_CAP,15,b) {
        Err(e) if super::diff::patch_stdout_limit(&e)=>Ok((crate::types::DiffStatus::TooLarge,None,warnings)),
        Err(e)=>Err(e),
        Ok(output)=>{
            super::details::accept_diff_output(&output,&mut warnings)?;
            match decoder.decode(output.stdout) {
                Some(patch)=>Ok((crate::types::DiffStatus::Text,Some(patch),warnings)),
                None=>Ok((crate::types::DiffStatus::UnsupportedEncoding,None,warnings)),
            }
        },
    }
}
fn change_paths(change:&super::details::NativeChange)->Result<Vec<OsString>,AppError> {
    let mut paths=Vec::new();
    for side in [&change.from,&change.to].into_iter().flatten() {
        super::validate_tree_path(&side.path)?;
        let path=OsString::from_vec(side.path.clone());if !paths.contains(&path) {paths.push(path);}
    }
    if paths.is_empty() {return Err(super::process::error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison"));}
    Ok(paths)
}
pub(crate) fn read_head_commit(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<String,AppError> {
    let args=[OsString::from("rev-parse"),OsString::from("--verify"),OsString::from("--quiet"),OsString::from("HEAD^{commit}")];
    let output=super::history::run(r,g,repo,&args,&[],1024,5,b)?;
    match output.status {
        0=>{
            if !output.stderr.is_empty() {return Err(super::history::failed(&output));}
            let raw=output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
            full_oid(raw,repo.format)
        },
        // `--quiet` turns an unborn HEAD into an empty status-1 result.
        1 if output.stdout.is_empty()&&output.stderr.is_empty()=>Err(super::process::error(ErrorCode::InvalidRequest,"HEAD 尚无提交")),
        _=>Err(super::history::failed(&output)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ChangeStatus, ErrorCode, ObjectFormat};

    fn raw(status:&str,old_mode:&str,new_mode:&str,old_oid:&str,new_oid:&str,paths:&[u8])->Vec<u8> {
        let mut bytes=format!(":{old_mode} {new_mode} {old_oid} {new_oid} {status}\0").into_bytes();
        bytes.extend_from_slice(paths);bytes
    }
    fn oid(byte:&str)->String {byte.repeat(40)}

    #[test]
    fn parse_raw_worktree_rules() {
        let old=oid("a");let zero=oid("0");
        let right=raw("M","100644","100644",&old,&zero,b"p\0");
        let changes=parse_raw_worktree(&right,ObjectFormat::Sha1).unwrap();
        assert_eq!(changes.len(),1);assert_eq!(changes[0].status,ChangeStatus::M);
        assert_eq!(changes[0].from.as_ref().unwrap().oid,old);
        assert_eq!(changes[0].to.as_ref().unwrap().oid,zero);
        assert_eq!(changes[0].to.as_ref().unwrap().mode,"100644");

        let left_zero=raw("M","000000","100644",&zero,&zero,b"p\0");
        assert_eq!(parse_raw_worktree(&left_zero,ObjectFormat::Sha1).unwrap_err().code,ErrorCode::ParseError);

        let unmerged=raw("U","100644","100644",&old,&zero,b"conflict\0");
        let changes=parse_raw_worktree(&unmerged,ObjectFormat::Sha1).unwrap();
        assert_eq!(changes.len(),1);assert_eq!(changes[0].status,ChangeStatus::M);

        let mut duplicate=raw("M","100644","100644",&old,&zero,b"same\0");
        duplicate.extend(raw("M","100644","100644",&old,&zero,b"same\0"));
        assert_eq!(parse_raw_worktree(&duplicate,ObjectFormat::Sha1).unwrap().len(),1);
    }

    #[test]
    fn parse_raw_worktree_accepts_staged_right_oid_but_normalizes_it() {
        let old=oid("a");let staged=oid("b");
        let raw=raw("M","100644","100644",&old,&staged,b"staged\0");
        let changes=parse_raw_worktree(&raw,ObjectFormat::Sha1).unwrap();
        assert_eq!(changes[0].to.as_ref().unwrap().oid,"0".repeat(40));
    }
}
