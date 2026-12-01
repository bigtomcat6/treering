use std::{ffi::OsString,path::{Path,PathBuf},time::Duration};
use std::os::unix::{ffi::OsStringExt,fs::MetadataExt};
use crate::types::{AppError,ObjectFormat,ErrorCode};
use super::{Runner,Budget,ReadCancellation};
use super::process::{error,ProcessPolicy,GIT_ARGS};
#[derive(Clone,Debug)] pub struct GitExec {pub path:PathBuf,pub version:String}
#[derive(Clone,Debug)] pub struct Repo {pub root:PathBuf,pub git_dir:PathBuf,pub common_dir:PathBuf,pub format:ObjectFormat,pub shallow:bool,identity:[(u64,u64);3]}
pub struct DiscoveryEnv {pub path:Option<OsString>,pub excluded:Vec<PathBuf>}
const FIXED:[&str;3]=["/opt/homebrew/bin/git","/usr/local/bin/git","/usr/bin/git"];
const STDERR_CAP:usize=64*1024;
fn candidates(env:&DiscoveryEnv)->Vec<PathBuf> {
    let project=Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let excluded=std::iter::once(project.to_path_buf()).chain(env.excluded.iter().cloned()).filter_map(|p|std::fs::canonicalize(p).ok()).collect::<Vec<_>>();
    let paths=FIXED.into_iter().map(PathBuf::from).chain(env.path.as_ref().into_iter().flat_map(|p|std::env::split_paths(p)).filter(|p|p.is_absolute()).map(|p|p.join("git")));
    let mut result=Vec::new();
    for p in paths {
        if p.parent().and_then(|p|std::fs::canonicalize(p).ok()).is_some_and(|parent|excluded.iter().any(|p|parent.starts_with(p))) {continue;}
        // Missing candidates don't spawn; keep existing but uncanonicalizable entries for diagnostics.
        let canonical=match std::fs::canonicalize(&p) {Ok(p)=>p,Err(e) if e.kind()==std::io::ErrorKind::NotFound=>continue,Err(_)=>p};
        if excluded.iter().any(|p|canonical.starts_with(p)) || result.contains(&canonical) {continue;}
        result.push(canonical);
        if result.len()==5 {break;}
    }
    result
}
fn version(bytes:&[u8])->Option<(String,bool)> {
    let s=std::str::from_utf8(bytes).ok()?.strip_suffix('\n')?.strip_prefix("git version ")?;
    let (numbers,suffix)=s.split_once(' ').unwrap_or((s,""));
    if !suffix.bytes().all(|b|b.is_ascii_graphic()||b==b' ') || (s.contains(' ')&&suffix.is_empty()) {return None;}
    let fields=numbers.split('.').collect::<Vec<_>>();
    if fields.len()!=3 || fields.iter().any(|p|p.is_empty()||!p.bytes().all(|b|b.is_ascii_digit())) {return None;}
    let major=fields[0].parse::<u32>().ok()?;let minor=fields[1].parse::<u32>().ok()?;let _patch=fields[2].parse::<u32>().ok()?;
    Some((s.to_owned(),(major,minor)>=(2,47)))
}
pub fn discover_git(r:&Runner,env:&DiscoveryEnv,b:&Budget)->Result<GitExec,AppError> {
    discover_git_inner(r,env,b,None)
}
pub(crate) fn discover_git_cancellable(r:&Runner,env:&DiscoveryEnv,b:&Budget,cancel:&ReadCancellation)->Result<GitExec,AppError> {
    discover_git_inner(r,env,b,Some(cancel))
}
fn discovery_cancelled(cancel:Option<&ReadCancellation>)->bool {cancel.is_some_and(ReadCancellation::is_cancelled)}
fn discover_git_inner(r:&Runner,env:&DiscoveryEnv,b:&Budget,cancel:Option<&ReadCancellation>)->Result<GitExec,AppError> {
    let mut diagnostics=Vec::new();let mut unsupported=false;let mut unavailable=false;
    if discovery_cancelled(cancel) {return Err(error(ErrorCode::Cancelled,"读取已取消"));}
    for path in candidates(env) {
        if discovery_cancelled(cancel) {return Err(error(ErrorCode::Cancelled,"读取已取消"));}
        b.remaining()?;
        let policy=ProcessPolicy {timeout:Duration::from_secs(3),stdout_cap:1024,stderr_cap:STDERR_CAP};
        let result=match cancel {Some(cancel)=>r.run_cancellable(&path,Path::new("/"),&["--version".into()],&[],policy,b,cancel),None=>r.run(&path,Path::new("/"),&["--version".into()],&[],policy,b)};
        match result {
            Ok(o) if o.status==0=>match version(&o.stdout) {
                Some((version,true))=>return Ok(GitExec {path,version}),
                Some((v,false))=>{unsupported=true;diagnostics.push(format!("{}: unsupported Git {v}",path.display()));},
                None=>{unavailable=true;diagnostics.push(format!("{}: invalid version output",path.display()));},
            },
            Ok(o)=>{unavailable=true;diagnostics.push(format!("{}: version check failed: {}",path.display(),String::from_utf8_lossy(&o.stderr)));},
            Err(e) if e.code==ErrorCode::Cancelled=>return Err(e),
            Err(e) if matches!(e.code,ErrorCode::Busy|ErrorCode::StaleRequest)=>return Err(e),
            Err(e)=>{unavailable=true;diagnostics.push(format!("{}: {}",path.display(),e.message));},
        }
    }
    if discovery_cancelled(cancel) {return Err(error(ErrorCode::Cancelled,"读取已取消"));}
    let code=if unavailable {ErrorCode::GitUnavailable} else if unsupported {ErrorCode::GitUnsupported} else {ErrorCode::GitMissing};
    Err(error(code,&format!("No usable system Git >=2.47. {}",diagnostics.join("; "))))
}
fn canonical_dir(p:&Path)->Result<PathBuf,AppError> {
    let p=std::fs::canonicalize(p).map_err(|e|error(if e.kind()==std::io::ErrorKind::PermissionDenied {ErrorCode::PermissionDenied} else {ErrorCode::RepoUnavailable},&format!("Repository path unavailable: {e}")))?;
    let m=std::fs::metadata(&p).map_err(|e|error(ErrorCode::RepoUnavailable,&format!("Repository metadata unavailable: {e}")))?;
    if !m.is_dir() {return Err(error(ErrorCode::RepoUnavailable,"Repository path is not a directory"));}
    Ok(p)
}
pub(crate) fn selection_environment(env:&DiscoveryEnv,path:&Path)->Result<(PathBuf,DiscoveryEnv),AppError> {
    let path=canonical_dir(path)?;
    let mut excluded=env.excluded.iter().filter_map(|p|std::fs::canonicalize(p).ok()).collect::<Vec<_>>();
    excluded.push(path.clone());
    // Only stat the selected directory's parent-chain markers. These are
    // exclusion hints, never repository validity proof or workspace discovery.
    for dir in path.ancestors() {
        let present=|name:&str|match std::fs::symlink_metadata(dir.join(name)) {
            Ok(_)=>Ok(true),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),
            Err(e)=>Err(error(if e.kind()==std::io::ErrorKind::PermissionDenied {ErrorCode::PermissionDenied}else {ErrorCode::RepoUnavailable},&format!("Repository marker unavailable: {e}"))),
        };
        if present(".git")?||(present("HEAD")?&&(present("objects")?||present("refs")?)) {
            excluded.push(dir.to_path_buf());break;
        }
    }
    Ok((path,DiscoveryEnv{path:env.path.clone(),excluded}))
}
fn identity(paths:[&Path;3])->Result<[(u64,u64);3],AppError> {
    let mut result=[(0,0);3];
    for (i,p) in paths.into_iter().enumerate() {let m=std::fs::metadata(p).map_err(|e|error(ErrorCode::RepoUnavailable,&format!("Repository metadata unavailable: {e}")))?;result[i]=(m.dev(),m.ino());}
    Ok(result)
}
// Git's negative discovery diagnostic also covers unusable repository markers.
// This is failure classification only: a marker never establishes a valid Repo.
fn negative_discovery(cwd:&Path)->ErrorCode {
    fn present(p:&Path)->Result<bool,ErrorCode> {
        match std::fs::symlink_metadata(p) {
            Ok(_)=>Ok(true),Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(false),
            Err(e)=>Err(if e.kind()==std::io::ErrorKind::PermissionDenied {ErrorCode::PermissionDenied} else {ErrorCode::GitFailed}),
        }
    }
    for dir in cwd.ancestors() {
        let marker=dir.join(".git");
        let metadata=match present(&marker) {
            Ok(true)=>marker,Err(code)=>return code,
            Ok(false)=>match (present(&dir.join("HEAD")),present(&dir.join("objects")),present(&dir.join("refs"))) {
                (Err(code),_,_)|(_,Err(code),_)|(_,_,Err(code))=>return code,
                (Ok(true),Ok(true),_)|(Ok(true),_,Ok(true))=>dir.to_path_buf(),
                _=>continue,
            },
        };
        // Check access without reading unbounded metadata or treating existence as validity.
        if metadata.is_dir() {
            if std::fs::File::open(metadata.join("HEAD")).is_err_and(|e|e.kind()==std::io::ErrorKind::PermissionDenied) {return ErrorCode::PermissionDenied;}
            for name in ["objects","refs"] {
                if std::fs::read_dir(metadata.join(name)).is_err_and(|e|e.kind()==std::io::ErrorKind::PermissionDenied) {return ErrorCode::PermissionDenied;}
            }
        } else if std::fs::File::open(&metadata).is_err_and(|e|e.kind()==std::io::ErrorKind::PermissionDenied) {return ErrorCode::PermissionDenied;}
        return ErrorCode::GitFailed;
    }
    ErrorCode::NotRepository
}
fn query_cancellable(r:&Runner,g:&GitExec,cwd:&Path,args:&[&str],b:&Budget,cancel:Option<&ReadCancellation>)->Result<Vec<u8>,AppError> {
    let args=GIT_ARGS.iter().chain(args.iter()).map(OsString::from).collect::<Vec<_>>();
    let policy=ProcessPolicy {timeout:Duration::from_secs(5),stdout_cap:1024*1024,stderr_cap:STDERR_CAP};
    let o=if let Some(cancel)=cancel {r.run_cancellable(&g.path,cwd,&args,&[],policy,b,cancel)?} else {r.run(&g.path,cwd,&args,&[],policy,b)?};
    if o.status!=0 {
        let stderr=String::from_utf8_lossy(&o.stderr);
        let negative=stderr.starts_with("fatal: not a git repository (or any of the parent directories): .git") || stderr.starts_with("fatal: not a git repository (or any parent up to mount point ");
        let code=if stderr.contains("dubious ownership")||stderr.contains("Permission denied") {ErrorCode::PermissionDenied}
            else if negative {negative_discovery(cwd)} else {ErrorCode::GitFailed};
        if negative && code!=ErrorCode::NotRepository {return Err(error(code,&format!("Repository marker is inaccessible or invalid: {stderr}")));}
        return Err(error(code,&stderr));
    }
    terminated(&o.stdout)
}
fn terminated(bytes:&[u8])->Result<Vec<u8>,AppError> {bytes.strip_suffix(b"\n").map(|v|v.to_vec()).ok_or_else(||error(ErrorCode::ParseError,"Missing Git result terminator"))}
fn boolean(bytes:&[u8])->Result<bool,AppError> {match bytes {b"true"=>Ok(true),b"false"=>Ok(false),_=>Err(error(ErrorCode::ParseError,"Invalid Git boolean"))}}
fn raw_path(bytes:Vec<u8>)->Result<PathBuf,AppError> {
    if bytes.is_empty()||bytes.contains(&0) {return Err(error(ErrorCode::ParseError,"Invalid Git path"));}
    let p=PathBuf::from(OsString::from_vec(bytes));
    if !p.is_absolute() {return Err(error(ErrorCode::ParseError,"Git returned a relative metadata path"));}
    Ok(p)
}
fn byte_path(bytes:Vec<u8>)->Result<PathBuf,AppError> {canonical_dir(&raw_path(bytes)?)}
pub fn discover_repo(r:&Runner,g:&GitExec,path:&Path,b:&Budget)->Result<Repo,AppError> {
    discover_repo_inner(r,g,path,b,None)
}
pub(crate) fn discover_repo_cancellable(r:&Runner,g:&GitExec,path:&Path,b:&Budget,c:&ReadCancellation)->Result<Repo,AppError> {
    discover_repo_inner(r,g,path,b,Some(c))
}
pub(crate) fn bare_git_dir(r:&Runner,g:&GitExec,cwd:&Path,b:&Budget,c:&ReadCancellation)->Result<Option<PathBuf>,AppError> {
    if !boolean(&query_cancellable(r,g,cwd,&["rev-parse","--is-bare-repository"],b,Some(c))?)? {return Ok(None);}
    let dir=byte_path(query_cancellable(r,g,cwd,&["rev-parse","--absolute-git-dir"],b,Some(c))?)?;
    Ok(Some(dir))
}
fn discover_repo_inner(r:&Runner,g:&GitExec,path:&Path,b:&Budget,cancel:Option<&ReadCancellation>)->Result<Repo,AppError> {
    let cwd=canonical_dir(path)?;
    if boolean(&query_cancellable(r,g,&cwd,&["rev-parse","--is-bare-repository"],b,cancel)?)? {return Err(error(ErrorCode::UnsupportedRepo,"Bare repositories are not supported"));}
    let root=byte_path(query_cancellable(r,g,&cwd,&["rev-parse","--show-toplevel"],b,cancel)?)?;
    let git_dir=byte_path(query_cancellable(r,g,&cwd,&["rev-parse","--absolute-git-dir"],b,cancel)?)?;
    let common_dir=byte_path(query_cancellable(r,g,&cwd,&["rev-parse","--path-format=absolute","--git-common-dir"],b,cancel)?)?;
    let format=match query_cancellable(r,g,&cwd,&["rev-parse","--show-object-format"],b,cancel)?.as_slice() {b"sha1"=>ObjectFormat::Sha1,b"sha256"=>ObjectFormat::Sha256,_=>return Err(error(ErrorCode::UnsupportedRepo,"Unknown Git object format"))};
    let shallow=boolean(&query_cancellable(r,g,&cwd,&["rev-parse","--is-shallow-repository"],b,cancel)?)?;
    let identity=identity([&root,&git_dir,&common_dir])?;
    Ok(Repo {root,git_dir,common_dir,format,shallow,identity})
}
#[cfg(debug_assertions)]
pub(crate) fn test_metadata(root:PathBuf,git_dir:PathBuf,common_dir:PathBuf,format:ObjectFormat)->Repo {
    Repo {root,git_dir,common_dir,format,shallow:false,identity:[(0,0);3]}
}
impl Repo {
    pub(crate) fn identity(&self)->[(u64,u64);3] { self.identity }
}
pub fn revalidate_repo(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget)->Result<(),AppError> {
    for p in [&repo.root,&repo.git_dir,&repo.common_dir] {
        if canonical_dir(p)?!=*p {return Err(error(ErrorCode::RepositoryChanged,"Repository canonical path changed; select it again"));}
    }
    if identity([&repo.root,&repo.git_dir,&repo.common_dir])?!=repo.identity {return Err(error(ErrorCode::RepositoryChanged,"Repository metadata identity changed; select it again"));}
    let now=discover_repo(r,g,&repo.root,b).map_err(|e|if e.code==ErrorCode::NotRepository {error(ErrorCode::RepoUnavailable,"Registered repository metadata is no longer available; select it again")} else {e})?;
    if now.root!=repo.root || now.git_dir!=repo.git_dir || now.common_dir!=repo.common_dir || now.format!=repo.format || now.identity!=repo.identity {return Err(error(ErrorCode::RepositoryChanged,"Repository paths or metadata identity changed; select it again"));}
    Ok(())
}
pub(crate) fn metadata_validation_failure(e:&AppError)->bool {
    matches!(e.code,ErrorCode::RepositoryChanged|ErrorCode::RepoUnavailable|ErrorCode::NotRepository|ErrorCode::UnsupportedRepo|ErrorCode::GitFailed|ErrorCode::PermissionDenied|ErrorCode::ParseError)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn finder_candidates_are_bounded() {
        let e=DiscoveryEnv {path:Some("/usr/bin:/opt/homebrew/bin::relative:/usr/bin".into()),excluded:vec![]};
        let c=candidates(&e);assert!(c.len()<=5);
        let fixed=FIXED.into_iter().filter_map(|p|std::fs::canonicalize(p).ok()).fold(Vec::new(),|mut v,p| {if !v.contains(&p) {v.push(p);}v});
        assert!(!fixed.is_empty(),"no fixed Git candidate exists on this host");
        assert_eq!(&c[..fixed.len()],&fixed);
        assert_eq!(version(b"git version 2.46.9\n"),Some(("2.46.9".into(),false)));
        assert_eq!(version(b"git version 2.47.1\n"),Some(("2.47.1".into(),true)));
        assert!(version(b"git version 2.50.1 (Apple Git-155)\n").unwrap().1);
        for v in [b"2.47.1\n".as_slice(),b"git version 2.47\n",b"git version 2.47.1.x\n",b"git version 2.47.1\nextra\n"] {assert!(version(v).is_none());}
    }
    #[test] fn relative_path_and_repo_executable_are_ignored() {
        let p=Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let e=DiscoveryEnv {path:Some(std::env::join_paths([Path::new(""),Path::new("relative"),p]).unwrap()),excluded:vec!["/opt/homebrew".into(),"/usr".into()]};
        assert!(candidates(&e).is_empty());
        assert_eq!(discover_git(&Runner::new(),&e,&Budget::rpc()).unwrap_err().code,ErrorCode::GitMissing);
    }
    #[test] fn non_utf8_paths_strip_only_one_terminal_lf() {
        use std::os::unix::ffi::OsStrExt;
        let bytes=b"/raw-\xff\n\n\n";
        let p=raw_path(terminated(bytes).unwrap()).unwrap();
        assert_eq!(p.as_os_str().as_bytes(),b"/raw-\xff\n\n");
        assert!(raw_path(b"relative".to_vec()).is_err());
        assert!(raw_path(b"/has\0nul".to_vec()).is_err());
        assert!(terminated(b"/unterminated").is_err());
    }
}
