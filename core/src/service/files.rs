//! `get_file_content` and `get_file_path`: versioned file reads and raw path copies.
use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt,OsStringExt};

use crate::git::{Budget,GitExec,Repo,RawSide,Runner,WorktreeBytes,WorktreeGuard,WorkingPath,display_bytes,find_working_path,read_blob_text,read_worktree_bytes,read_working_diff,strict_failed,strict_run,untracked_mode,validate_tree_path,validate_worktree_path};
use crate::session::BoundChange;
use crate::types::*;

use super::graph::metadata_gated;
use super::{attach,error,Service};

const CONTENT_CAP:usize=2*1024*1024;
const PATH_CAP:usize=4096;
const DIRECTLY_RUNNABLE_EXTENSIONS:&[&str]=&["command","tool","terminal","fileloc","inetloc","webloc","app","workflow","action","jar","pkg","mpkg","prefpane","mobileconfig","shortcut"];

fn side_missing()->AppError {error(ErrorCode::InvalidRequest,"所选一侧没有文件内容")}
fn directly_runnable()->AppError {error(ErrorCode::InvalidFile,"这个文件可能会被系统直接运行，已拒绝打开。可在设置里指定打开文件的应用。")}
fn dangerous_extension(path:&std::path::Path)->bool {
    let Some(extension)=path.extension() else {return false;};
    let extension=extension.to_string_lossy().to_ascii_lowercase();
    DIRECTLY_RUNNABLE_EXTENSIONS.iter().any(|name|*name==extension)
}
fn reject_default_app_execution(path:&std::path::Path)->Result<(),AppError> {
    let metadata=std::fs::metadata(path).map_err(|_|directly_runnable())?;
    if !metadata.is_file() {return Err(directly_runnable());}
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode()&0o111!=0 {return Err(directly_runnable());}
    if dangerous_extension(path) {return Err(directly_runnable());}
    let real=std::fs::canonicalize(path).map_err(|_|directly_runnable())?;
    if dangerous_extension(&real) {return Err(directly_runnable());}
    Ok(())
}
fn path_missing()->AppError {error(ErrorCode::InvalidRequest,"变更没有文件路径")}
fn path_limit()->AppError {error(ErrorCode::InvalidRequest,"文件路径超过长度限制")}
fn display_path(path:&[u8])->String {display_bytes(path).0}
fn side_of<'a>(change:&'a crate::git::NativeChange,side:FileSideKind)->Option<&'a RawSide> {
    match side {FileSideKind::From=>change.from.as_ref(),FileSideKind::To=>change.to.as_ref()}
}
fn change_path(change:&BoundChange)->Result<Vec<u8>,AppError> {
    match change {
        BoundChange::Tree {change,..}|BoundChange::Range {change,..}|BoundChange::Worktree {change,..}=>
            change.to.as_ref().or(change.from.as_ref()).map(|side|side.path.clone()).ok_or_else(path_missing),
        BoundChange::Untracked {path,..}=>Ok(path.clone()),
    }
}
fn path_result(bytes:Vec<u8>)->Result<FilePathResult,AppError> {
    match String::from_utf8(bytes) {
        Ok(path)=>if path.is_empty()||path.len()>PATH_CAP {Err(path_limit())}else {Ok(FilePathResult {path,path_encoding:PathEncoding::Utf8})},
        Err(e)=>{let (path,path_encoding)=display_bytes(&e.into_bytes());if path.is_empty()||path.len()>PATH_CAP {Err(path_limit())}else {Ok(FilePathResult {path,path_encoding})}},
    }
}
fn bytes_status(bytes:Vec<u8>,decoder:&crate::encoding::TextDecoder)->(DiffStatus,Option<String>) {
    if bytes.iter().take(8000).any(|byte|*byte==0) {(DiffStatus::Binary,None)}
    else {match decoder.decode(bytes) {Some(text)=>(DiffStatus::Text,Some(text)),None=>(DiffStatus::UnsupportedEncoding,None)}}
}
fn working_base(change:&BoundChange)->Result<(String,Vec<u8>),AppError> {
    match change {
        BoundChange::Tree {comparison,change}=>{
            let ComparisonTo::Commit {oid}=&comparison.to;
            let side=change.to.as_ref().ok_or_else(||error(ErrorCode::InvalidRequest,"该版本的文件已删除，不能与工作区比较"))?;
            Ok((oid.clone(),side.path.clone()))
        },
        BoundChange::Range {to,change,..}=>{
            let side=change.to.as_ref().ok_or_else(||error(ErrorCode::InvalidRequest,"该版本的文件已删除，不能与工作区比较"))?;
            Ok((to.clone(),side.path.clone()))
        },
        BoundChange::Worktree {..}|BoundChange::Untracked {..}=>Err(error(ErrorCode::InvalidRequest,"未提交的改动不能与工作区比较")),
    }
}
fn open_relative(change:&BoundChange)->Result<(Option<String>,Vec<u8>),AppError> {
    match change {
        BoundChange::Tree {comparison,change}=>{
            let side=change.to.as_ref().or(change.from.as_ref()).ok_or_else(||error(ErrorCode::InvalidFile,"文件在工作区中已不存在"))?;
            let ComparisonTo::Commit {oid}=&comparison.to;
            Ok((Some(oid.clone()),side.path.clone()))
        },
        BoundChange::Range {to,change,..}=>{
            let side=change.to.as_ref().or(change.from.as_ref()).ok_or_else(||error(ErrorCode::InvalidFile,"文件在工作区中已不存在"))?;
            Ok((Some(to.clone()),side.path.clone()))
        },
        BoundChange::Worktree {change,..}=>{
            let side=change.to.as_ref().or(change.from.as_ref()).ok_or_else(||error(ErrorCode::InvalidFile,"文件在工作区中已不存在"))?;
            Ok((None,side.path.clone()))
        },
        BoundChange::Untracked {path,..}=>Ok((None,path.clone())),
    }
}
fn checked_worktree_path(root:&std::path::Path,path:&[u8])->Result<std::path::PathBuf,AppError> {
    validate_tree_path(path)?;
    let full=root.join(OsString::from_vec(path.to_vec()));
    if !full.is_absolute() {return Err(error(ErrorCode::InvalidFile,"文件在工作区中已不存在"));}
    Ok(full)
}
fn verify_untracked(r:&Runner,g:&GitExec,repo:&Repo,guard:&WorktreeGuard,path:&[u8],mode:&str,b:&Budget)->Result<(),AppError> {
    validate_worktree_path(&repo.root,path)?;
    let path_arg=OsString::from_vec(path.to_vec());
    let args=guard.guarded(&[OsString::from("ls-files"),OsString::from("--others"),OsString::from("--exclude-standard"),OsString::from("-z"),OsString::from("--"),path_arg]);
    let output=strict_run(r,g,repo,&args,&[],1024*1024,10,b)?;
    if output.status!=0||!output.stderr.is_empty() {return Err(strict_failed(&output));}
    let body=if output.stdout.is_empty(){&[][..]}else{output.stdout.strip_suffix(&[0]).ok_or_else(||error(ErrorCode::ParseError,"Missing untracked path NUL"))?};
    let listed=!body.is_empty()&&body.split(|byte|*byte==0).count()==1&&body==path;
    if !listed {return Err(error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison"));}
    let actual_mode=untracked_mode(&repo.root,path)?.ok_or_else(||error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison"))?;
    if actual_mode!=*mode {return Err(error(ErrorCode::DiffMismatch,"Selected change does not match the constrained comparison"));}
    Ok(())
}

impl Service {
    pub fn get_file_content(&self,request:FileContentRequest)->Result<FileContentResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            validate_id(&request.request_id,64).map_err(|code|error(code,"Invalid identifier"))?;
            let (git,repo,bound,epoch)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,_target,bound,_options)=s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;(git,repo,bound,s.epoch)};
            let budget=Budget::rpc();
            let decoder=crate::encoding::TextDecoder::from_setting(self.settings_snapshot().str("fileEncoding"));
            let mut invalid_metadata=false;
            let response:Result<FileContentResult,AppError>=(|| {
                let (status,content,object_oid,display_path)=match &bound.change {
                    BoundChange::Tree {change,..}|BoundChange::Range {change,..}=>{
                        let side=side_of(change,request.side).ok_or_else(side_missing)?;
                        let display_path=display_path(&side.path);
                        if side.kind==ObjectKind::Gitlink {(DiffStatus::Submodule,None,Some(side.oid.clone()),display_path)}
                        else {
                            let (status,content)=metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,||read_blob_text(&self.runner,&git,&repo,&side.oid,&decoder,&budget))?;
                            (status,content,Some(side.oid.clone()),display_path)
                        }
                    },
                    BoundChange::Worktree {change,..}=>{
                        let side=side_of(change,request.side).ok_or_else(side_missing)?;
                        let display_path=display_path(&side.path);
                        if side.kind==ObjectKind::Gitlink {
                            let object_oid=match request.side {FileSideKind::From=>Some(side.oid.clone()),FileSideKind::To=>None};
                            (DiffStatus::Submodule,None,object_oid,display_path)
                        }
                        else {
                            let (status,content)=match request.side {
                                FileSideKind::From=>metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,||read_blob_text(&self.runner,&git,&repo,&side.oid,&decoder,&budget))?,
                                FileSideKind::To=>{
                                    let path=side.path.clone();
                                    metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,||Ok(match read_worktree_bytes(&repo.root,&path,CONTENT_CAP)? {
                                        WorktreeBytes::TooLarge=>(DiffStatus::TooLarge,None),
                                        WorktreeBytes::Bytes(bytes)=>bytes_status(bytes,&decoder),
                                    }))?
                                },
                            };
                            let object_oid=match request.side {FileSideKind::From=>Some(side.oid.clone()),FileSideKind::To=>None};
                            (status,content,object_oid,display_path)
                        }
                    },
                    BoundChange::Untracked {path,mode}=>{
                        if request.side==FileSideKind::From {return Err(side_missing());}
                        let display_path=display_path(path);
                        let path=path.clone();let mode=mode.clone();
                        let (status,content)=metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,||{
                            let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                            let guard=WorktreeGuard::load(&self.runner,&git,&repo,&global,&budget)?;
                            verify_untracked(&self.runner,&git,&repo,&guard,&path,&mode,&budget)?;
                            Ok(match read_worktree_bytes(&repo.root,&path,CONTENT_CAP)? {
                                WorktreeBytes::TooLarge=>(DiffStatus::TooLarge,None),
                                WorktreeBytes::Bytes(bytes)=>bytes_status(bytes,&decoder),
                            })
                        })?;
                        (status,content,None,display_path)
                    },
                };
                Ok(FileContentResult {status,content,display_path,object_oid})
            })();
            let mut s=self.lock()?;
            if s.epoch!=epoch {s.live()?;return Err(error(ErrorCode::StaleRequest,"File content operation is stale"));}
            if invalid_metadata&&response.is_err() {
                self.revoke_locked(&mut s);
                let live=s.live();
                drop(s);
                self.stop_watcher_if_unbound();
                live?;
                return response;
            }
            let response=response?;
            s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;
            Ok(response)
        })();
        attach(result,&request_id)
    }
    pub fn get_file_path(&self,request:FilePathRequest)->Result<FilePathResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            validate_id(&request.request_id,64).map_err(|code|error(code,"Invalid identifier"))?;
            let (repo,bound)={let s=self.lock()?;let (repo,_target,bound,_options)=s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;(repo,bound)};
            let relative=change_path(&bound.change)?;
            let bytes=if request.absolute {
                let root=repo.root.as_os_str().as_bytes();
                let mut joined=Vec::with_capacity(root.len()+1+relative.len());
                joined.extend_from_slice(root);joined.push(b'/');joined.extend_from_slice(&relative);joined
            } else {relative};
            path_result(bytes)
        })();
        attach(result,&request_id)
    }
    pub fn get_working_file_diff(&self,request:WorkingFileDiffRequest)->Result<WorkingFileDiffResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            validate_id(&request.request_id,64).map_err(|code|error(code,"Invalid identifier"))?;
            let (git,repo,bound,epoch)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,_target,bound,_options)=s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;(git,repo,bound,s.epoch)};
            let budget=Budget::rpc();
            let decoder=crate::encoding::TextDecoder::from_setting(self.settings_snapshot().str("fileEncoding"));
            let mut invalid_metadata=false;
            let response:Result<WorkingFileDiffResult,AppError>=(|| {
                let (commit,path)=working_base(&bound.change)?;
                let (state,working_path,status,patch,warnings)=metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,||{
                    let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                    let guard=WorktreeGuard::load(&self.runner,&git,&repo,&global,&budget)?;
                    let found=find_working_path(&self.runner,&git,&repo,&guard,&commit,&path,&budget)?;
                    // A rename needs both sides in the selected path set, with
                    // the original side first for the old path in the patch.
                    let (mut state,working_path,paths)=match found {
                        WorkingPath::Same(same)=>(WorkingFileState::Modified,Some(display_path(&same)),vec![same]),
                        WorkingPath::Renamed(renamed)=>(WorkingFileState::Renamed,Some(display_path(&renamed)),vec![path.clone(),renamed]),
                        WorkingPath::Deleted=>(WorkingFileState::Deleted,None,vec![path.clone()]),
                    };
                    let (status,patch,warnings)=read_working_diff(&self.runner,&git,&repo,&guard,&commit,&paths,&decoder,&budget)?;
                    if state==WorkingFileState::Modified&&status==DiffStatus::Text&&patch.as_deref()==Some("") {state=WorkingFileState::Unchanged;}
                    Ok((state,working_path,status,patch,warnings))
                })?;
                let mut warnings=warnings;warnings.truncate(32);
                Ok(WorkingFileDiffResult {state,working_path,status,patch,warnings})
            })();
            let mut s=self.lock()?;
            if s.epoch!=epoch {s.live()?;return Err(error(ErrorCode::StaleRequest,"Working file diff operation is stale"));}
            if invalid_metadata&&response.is_err() {
                self.revoke_locked(&mut s);
                let live=s.live();
                drop(s);
                self.stop_watcher_if_unbound();
                live?;
                return response;
            }
            let response=response?;
            s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;
            Ok(response)
        })();
        attach(result,&request_id)
    }
    pub fn open_file(&self,request:OpenFileRequest)->Result<OpenedResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            validate_id(&request.request_id,64).map_err(|code|error(code,"Invalid identifier"))?;
            let opener=self.opener.lock().unwrap_or_else(|p|p.into_inner()).clone().ok_or_else(||error(ErrorCode::NotConfigured,"文件打开器未初始化"))?;
            let (git,repo,bound,epoch)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,_target,bound,_options)=s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;(git,repo,bound,s.epoch)};
            let budget=Budget::rpc();
            let mut invalid_metadata=false;
            let response:Result<std::path::PathBuf,AppError>=(|| {
                metadata_gated(&self.runner,&git,&repo,&budget,&mut invalid_metadata,|| {
                    let (commit,relative)=open_relative(&bound.change)?;
                    let mut path=checked_worktree_path(&repo.root,&relative)?;
                    if std::fs::symlink_metadata(&path).is_err() {
                        if let Some(commit)=commit {
                            let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                            let guard=WorktreeGuard::load(&self.runner,&git,&repo,&global,&budget)?;
                            if let WorkingPath::Renamed(renamed)=find_working_path(&self.runner,&git,&repo,&guard,&commit,&relative,&budget)? {
                                path=checked_worktree_path(&repo.root,&renamed)?;
                            }
                        }
                    }
                    if std::fs::symlink_metadata(&path).is_err() {return Err(error(ErrorCode::InvalidFile,"文件在工作区中已不存在"));}
                    Ok(path)
                })
            })();
            let mut s=self.lock()?;
            if s.epoch!=epoch {s.live()?;return Err(error(ErrorCode::StaleRequest,"File open operation is stale"));}
            if invalid_metadata&&response.is_err() {
                self.revoke_locked(&mut s);
                let live=s.live();
                drop(s);
                self.stop_watcher_if_unbound();
                live?;
                return Err(response.err().unwrap());
            }
            let path=response?;
            s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;
            drop(s);
            let app=self.settings_snapshot().str("integrations.openFileApp").to_owned();
            if app.is_empty() {reject_default_app_execution(&path)?;}
            opener.open_path(&path,if app.is_empty(){None}else{Some(app.as_str())})?;
            Ok(OpenedResult {opened:true})
        })();
        attach(result,&request_id)
    }
}
