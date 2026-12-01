use std::{ffi::OsString,os::unix::ffi::OsStringExt};
use crate::types::{AppError,ErrorCode,DiffResult,DiffStatus,Comparison,ComparisonFrom,ComparisonTo,ObjectKind,validate_oid};
use super::{Runner,GitExec,Repo,NativeChange,Budget};
const PATCH_CAP:usize=2*1024*1024;
pub fn read_file_diff(r:&Runner,g:&GitExec,repo:&Repo,comparison:&Comparison,change:&NativeChange,b:&Budget)->Result<DiffResult,AppError> {
    read_file_diff_cap(r,g,repo,comparison,change,b,PATCH_CAP)
}
fn mismatch()->AppError {super::process::error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison")}
pub fn verify_selected_change(actual:&[NativeChange],expected:&NativeChange)->Result<(),AppError> {
    if actual.len()!=1||actual[0]!=*expected {return Err(mismatch());}Ok(())
}
fn paths(change:&NativeChange)->Result<Vec<OsString>,AppError> {
    let mut paths=Vec::new();for side in [&change.from,&change.to].into_iter().flatten() {
        super::validate_tree_path(&side.path)?;
        let path=OsString::from_vec(side.path.clone());if !paths.contains(&path) {paths.push(path);}
    }
    if paths.is_empty() {return Err(mismatch());}Ok(paths)
}
fn patch_args(comparison:&Comparison,change:&NativeChange)->Result<Vec<OsString>,AppError> {
    // Start from the exact same comparison and rename policy as the raw/numstat list.
    let mut args=super::details::diff_args(comparison,true);
    args.retain(|a|a!="--raw"&&a!="-z"&&a!="--no-abbrev");
    let boundary=args.iter().position(|a|a=="--").unwrap();
    args.splice(boundary..boundary,["-p","--unified=3","--diff-algorithm=myers","--src-prefix=a/","--dst-prefix=b/"].iter().map(OsString::from));
    args.extend(paths(change)?);Ok(args)
}
fn read_file_diff_cap(r:&Runner,g:&GitExec,repo:&Repo,comparison:&Comparison,change:&NativeChange,b:&Budget,cap:usize)->Result<DiffResult,AppError> {
    read_file_diff_validated(r,g,repo,comparison,change,b,cap,&mut false)
}
pub(crate) fn read_file_diff_origin(r:&Runner,g:&GitExec,repo:&Repo,comparison:&Comparison,change:&NativeChange,b:&Budget)->(Result<DiffResult,AppError>,bool) {
    let mut invalid_metadata=false;
    let result=read_file_diff_validated(r,g,repo,comparison,change,b,PATCH_CAP,&mut invalid_metadata);
    (result,invalid_metadata)
}
fn read_file_diff_validated(r:&Runner,g:&GitExec,repo:&Repo,comparison:&Comparison,change:&NativeChange,b:&Budget,cap:usize,invalid_metadata:&mut bool)->Result<DiffResult,AppError> {
    b.remaining()?;
    let ComparisonTo::Commit{oid}= &comparison.to;
    let mut objects=vec![(oid.clone(),"commit".into())];
    match &comparison.from {
        ComparisonFrom::Commit{oid}=>{if comparison.parent_index!=Some(0) {return Err(mismatch());}objects.push((oid.clone(),"commit".into()));},
        ComparisonFrom::EmptyTree=>if comparison.parent_index.is_some() {return Err(mismatch());},
    }
    for (oid,_) in &objects {validate_oid(oid,repo.format).map_err(|_|super::process::error(ErrorCode::InvalidOid,"Invalid diff commit ID"))?;}
    let selected_paths=paths(change)?;
    super::revalidate_repo(r,g,repo,b).map_err(|e|{*invalid_metadata=super::metadata_validation_failure(&e);e})?;
    super::history::check_objects(r,g,repo,&objects,b)?;
    let metadata=super::history::run(r,g,repo,&["cat-file".into(),"commit".into(),oid.into()],&[],1024*1024,10,b)?;
    if metadata.status!=0||!metadata.stderr.is_empty() {return Err(super::history::failed(&metadata));}
    let header=super::details::raw_commit(&metadata.stdout,oid,repo.format)?;
    let first_parent=header.commit.parents.first().map(|oid|ComparisonFrom::Commit{oid:oid.clone()}).unwrap_or(ComparisonFrom::EmptyTree);
    if comparison.from!=first_parent {return Err(mismatch());}
    let mut warnings=Vec::new();let mut actual=Vec::new();
    for raw in [true,false] {
        let mut args=super::details::diff_args(comparison,raw);args.extend(selected_paths.iter().cloned());
        let output=super::history::run(r,g,repo,&args,&[],8*1024*1024,10,b)?;
        super::details::accept_diff_output(&output,&mut warnings)?;
        if raw {actual=super::parse_raw(&output.stdout,repo.format)?;}
        else {super::details::pair_numstat(&output.stdout,&mut actual)?;}
    }
    verify_selected_change(&actual,change)?;
    // Metadata-only diffs can avoid reading blobs, including committed -diff.
    // Check both verified sides; batch-check deduplicates and validates IDs/types.
    let blobs=[&change.from,&change.to].into_iter().flatten().filter(|s|s.kind==ObjectKind::Blob).map(|s|(s.oid.clone(),"blob".into())).collect::<Vec<_>>();
    super::history::check_objects(r,g,repo,&blobs,b)?;
    let mut result=DiffResult{comparison:comparison.clone(),from:change.from.as_ref().map(super::display_side).transpose()?,to:change.to.as_ref().map(super::display_side).transpose()?,status:DiffStatus::Text,patch:None,warnings};
    if [&change.from,&change.to].into_iter().flatten().any(|s|s.kind==ObjectKind::Gitlink) {result.status=DiffStatus::Submodule;}
    else if change.additions.is_none()&&change.deletions.is_none() {result.status=DiffStatus::Binary;}
    else {
        match super::history::run(r,g,repo,&patch_args(comparison,change)?,&[],cap,15,b) {
            Err(e) if patch_stdout_limit(&e)=>result.status=DiffStatus::TooLarge,
            Err(e)=>return Err(e),
            Ok(output)=>{
                super::details::accept_diff_output(&output,&mut result.warnings)?;
                match String::from_utf8(output.stdout) {Ok(patch)=>result.patch=Some(patch),Err(_)=>result.status=DiffStatus::UnsupportedEncoding,}
            },
        }
    }
    // No early non-text state may return a result for stale repository metadata.
    super::revalidate_repo(r,g,repo,b).map_err(|e|{*invalid_metadata=super::metadata_validation_failure(&e);e})?;Ok(result)
}
pub(super) fn patch_stdout_limit(e:&AppError)->bool {
    // The direct runner identifies the overflowing pipe; stderr overflow,
    // including simultaneous stdout overflow, remains an AppError. The
    // cancellable/grouped runner reports one cap message for both streams, so
    // its cap during the bounded patch read is the same TooLarge outcome.
    e.code==ErrorCode::OutputLimit&&!e.diagnostic_truncated&&(e.message=="Git stdout exceeded limit"||e.message.starts_with("Git stdout exceeded limit: ")||e.message=="动作进程输出超出上限")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::test_common::TestRepo;
    use crate::types::ObjectFormat;
    #[test]
    fn too_large_has_no_partial_patch() {
        let t=TestRepo::new(ObjectFormat::Sha1);let blob=t.blob(b"bounded real Git patch body\n");let tree=t.tree(&[(b"a","100644",&blob)]);let oid=t.commit_object(&tree,&[]);
        let r=Runner::new();let g=GitExec{path:crate::git::test_common::git_binary(),version:"fixture".into()};let repo=t.repo(&r,&g);let d=super::super::read_details(&r,&g,&repo,&oid,&Budget::rpc()).unwrap();
        let p=read_file_diff_cap(&r,&g,&repo,&d.comparison,&d.changes[0],&Budget::rpc(),16).unwrap();assert_eq!(p.status,DiffStatus::TooLarge);assert_eq!(p.patch,None);
    }
    #[test]
    fn only_patch_stdout_limits_are_too_large_not_stderr_or_timeout() {
        let stdout=super::super::process::error(ErrorCode::OutputLimit,"Git stdout exceeded limit: bounded diagnostic");assert!(patch_stdout_limit(&stdout));
        assert!(patch_stdout_limit(&super::super::process::error(ErrorCode::OutputLimit,"动作进程输出超出上限")));
        for (code,message) in [(ErrorCode::OutputLimit,"Git stderr exceeded limit"),(ErrorCode::Timeout,"Git process deadline exceeded"),(ErrorCode::OutputLimit,"Commit metadata exceeded byte limit"),(ErrorCode::GitFailed,"Git stdout exceeded limit")] {assert!(!patch_stdout_limit(&super::super::process::error(code,message)));}
        let mut both=stdout;both.diagnostic_truncated=true;assert!(!patch_stdout_limit(&both));
        let r=Runner::new();let script=std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/process-child.mjs");
        for (mode,code) in [("stderr",ErrorCode::OutputLimit),("hang",ErrorCode::Timeout)] {
            // Cap classification must allow bounded Node startup latency; the
            // deliberately hanging child independently exercises the short deadline.
            let timeout=if mode=="stderr" {std::time::Duration::from_secs(3)}else {std::time::Duration::from_millis(300)};
            let policy=super::super::process::ProcessPolicy{timeout,stdout_cap:1024,stderr_cap:1024};
            let e=r.run(&crate::git::test_common::node_binary(),std::path::Path::new("/"),&[script.clone().into_os_string(),mode.into()],&[],policy,&Budget::rpc()).unwrap_err();assert_eq!(e.code,code);assert!(!patch_stdout_limit(&e));
        }
    }
    #[test]
    fn fixed_patch_args_use_only_validated_raw_literal_sides() {
        let c=Comparison{from:ComparisonFrom::EmptyTree,to:ComparisonTo::Commit{oid:"a".repeat(40)},parent_index:None};
        let side=super::super::RawSide{path:b"raw\xff*:[x]".to_vec(),mode:"100644".into(),oid:"b".repeat(40),kind:ObjectKind::Blob};
        let mut change=NativeChange{status:crate::types::ChangeStatus::A,from:None,to:Some(side.clone()),additions:Some(1),deletions:Some(0),similarity:None};
        let args=patch_args(&c,&change).unwrap();assert_eq!(args[0],OsString::from(format!("--attr-source={}","a".repeat(40))));assert_eq!(args[1],"diff-tree");
        let boundary=args.iter().position(|a|a=="--").unwrap();assert_eq!(&args[boundary+1..],&[OsString::from_vec(side.path.clone())]);
        for flag in ["--root","-p","--no-commit-id","-r","--unified=3","--diff-algorithm=myers","--no-ext-diff","--no-textconv","--find-renames=50%","-l200","--no-color","--no-relative","--src-prefix=a/","--dst-prefix=b/","--submodule=short","--ignore-submodules=none"] {assert!(args[..boundary].iter().any(|a|a==flag));}
        for flag in ["-m","--cc","--remerge-diff","--binary","--text","--exit-code","--raw","--numstat"] {assert!(!args.iter().any(|a|a==flag));}
        change.from=Some(side);assert_eq!(paths(&change).unwrap().len(),1);change.from.as_mut().unwrap().path=b"../outside".to_vec();assert!(patch_args(&c,&change).is_err());
        change.from=None;change.to=None;assert_eq!(patch_args(&c,&change).unwrap_err().code,ErrorCode::DiffMismatch);
    }
}
