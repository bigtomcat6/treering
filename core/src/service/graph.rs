//! `load_graph`: graph reads over the frozen query snapshot.
use std::sync::Arc;
use std::time::{Duration,Instant};

use crate::avatars::{repo_source,AvatarJob};
use crate::watcher::{RepoWatcher,WatchPaths};

use crate::exec::CancelToken;
use crate::git::{Budget,CommitExtra,DetailData,GitExec,GraphRefs,RawSide,Repo,RootSelection,Runner,UncommittedData,WorktreeBytes,WorktreeGuard,commit_signature,display_side,graph_roots,metadata_validation_failure,read_compare,read_compare_diff,read_details_with_extra,read_file_diff_origin,read_graph_log,read_graph_refs,read_head_commit,read_mailmap_identity,read_recreated_diff,read_uncommitted,read_uncommitted_count,read_worktree_bytes,read_worktree_diff,resolve_branch_names,revalidate_repo,untracked_patch,verify_env,verify_untracked};
use crate::session::{BoundChange,CandidateFile,ChangeCandidate,ChangeWork,GraphCandidate,GraphFlags,GraphWork,PendingSelection,SelectionKind};
use crate::types::*;

use super::{Service,attach,error,own_metadata_revocation};

fn change_side(side:FileSide,worktree:bool)->ChangeSide {
    ChangeSide {display_path:side.display_path,display_components:side.display_components,path_encoding:side.path_encoding,mode:side.mode,object_kind:side.object_kind,object_oid:if worktree {None}else {Some(side.object_oid)}}
}
fn raw_change_side(side:&RawSide,worktree:bool)->Result<ChangeSide,AppError> {Ok(change_side(display_side(side)?,worktree))}
fn untracked_surface(path:&[u8],mode:&str)->Result<ChangeSide,AppError> {
    let raw=RawSide{path:path.to_vec(),mode:mode.into(),oid:"0".repeat(40),kind:ObjectKind::Blob};
    raw_change_side(&raw,true)
}

fn change_status(status:ChangeStatus)->ChangeFileStatus {
    match status {ChangeStatus::A=>ChangeFileStatus::A,ChangeStatus::M=>ChangeFileStatus::M,ChangeStatus::D=>ChangeFileStatus::D,ChangeStatus::R=>ChangeFileStatus::R,ChangeStatus::T=>ChangeFileStatus::T}
}
fn change_commit(data:&DetailData,extra:&CommitExtra,mailmap:Option<[String;4]>)->ChangeCommitInfo {
    let (mut author,mut author_email,mut committer,mut committer_email)=(data.commit.author.clone(),data.commit.email.clone(),data.commit.committer.clone(),extra.committer_email.clone());
    if let Some([a,ae,c,ce])=mailmap {author=a;author_email=ae;committer=c;committer_email=ce;}
    ChangeCommitInfo {hash:data.commit.hash.clone(),parents:data.commit.parents.clone(),author,author_email,author_date:data.commit.date,committer,committer_email,committer_date:extra.committer_date,body:data.commit.body.clone(),signature:None}
}
fn tree_file(change:&crate::git::NativeChange,comparison:&Comparison)->CandidateFile {
    CandidateFile {status:change_status(change.status),change:BoundChange::Tree {comparison:comparison.clone(),change:change.clone()},additions:change.additions,deletions:change.deletions,similarity:change.similarity}
}
fn stash_target(entry:&crate::session::StashEntry)->ResolvedChangeTarget {
    ResolvedChangeTarget::Stash {stash_id:entry.stash_id.clone(),selector:format!("refs/stash@{{{}}}",entry.index),oid:entry.oid.clone(),base_oid:entry.base.clone(),untracked_oid:entry.untracked.clone()}
}
// Worktree, untracked and file-content reads have no Git-level metadata check
// of their own. Keep the same pre/post validation origin tag as
// read_file_diff_origin so the service final gate can revoke and preserve the
// real diagnostic.
pub(super) fn metadata_gated<T>(r:&Runner,g:&GitExec,repo:&Repo,b:&Budget,invalid_metadata:&mut bool,work:impl FnOnce()->Result<T,AppError>)->Result<T,AppError> {
    revalidate_repo(r,g,repo,b).map_err(|e|{*invalid_metadata=metadata_validation_failure(&e);e})?;
    let result=work();
    super::service_checkpoint(super::ServiceStage::ChangeDiffPostRead);
    revalidate_repo(r,g,repo,b).map_err(|e|{*invalid_metadata=metadata_validation_failure(&e);e})?;
    result
}
fn uncommitted_files(base:&str,data:UncommittedData,guard_warnings:Vec<Warning>,reverse:bool)->(Vec<CandidateFile>,Vec<Warning>) {
    let mut files=Vec::with_capacity(data.tracked.len()+data.recreated.len()+data.untracked.len());
    for (change,recreated) in data.tracked.into_iter().map(|change|(change,false)).chain(data.recreated.into_iter().map(|change|(change,true))) {
        let status=change_status(change.status);let additions=change.additions;let deletions=change.deletions;let similarity=change.similarity;
        files.push(CandidateFile {status,change:BoundChange::Worktree {base:base.into(),change,recreated},additions,deletions,similarity});
    }
    let status=if reverse {ChangeFileStatus::D}else{ChangeFileStatus::U};
    for (path,mode) in data.untracked {files.push(CandidateFile {status,change:BoundChange::Untracked {path,mode},additions:None,deletions:None,similarity:None});}
    let mut warnings=guard_warnings;warnings.extend(data.warnings);
    if files.len()>10_000 {
        files.truncate(10_000);
        if !warnings.iter().any(|w|w.code=="filesTruncated") {warnings.push(Warning{code:"filesTruncated".into(),message:"未跟踪文件过多，已截断到 10000 项".into()});}
    }
    (files,warnings)
}
fn uncommitted_candidate(head:String,data:UncommittedData,guard_warnings:Vec<Warning>)->Result<ChangeCandidate,AppError> {
    let (files,warnings)=uncommitted_files(&head,data,guard_warnings,false);
    Ok(ChangeCandidate {target:ResolvedChangeTarget::Uncommitted {head_oid:head},commit:None,comparison:None,files,warnings})
}
fn range_file(from:&str,to:&str,change:&crate::git::NativeChange)->CandidateFile {
    CandidateFile {status:change_status(change.status),change:BoundChange::Range {from:from.into(),to:to.into(),change:change.clone()},additions:change.additions,deletions:change.deletions,similarity:change.similarity}
}
// Compare details order file entries by raw right-side path bytes (left side
// when the right side is absent), as the SP5 plan requires. SP2 commit, stash
// and uncommitted details keep Git's own order unchanged.
fn compare_path(file:&CandidateFile)->&[u8] {
    match &file.change {
        BoundChange::Range {change,..}|BoundChange::Tree {change,..}|BoundChange::Worktree {change,..}=>change.to.as_ref().or(change.from.as_ref()).map(|side|side.path.as_slice()).unwrap_or(&[]),
        BoundChange::Untracked {path,..}=>path.as_slice(),
    }
}
fn sort_compare_files(files:&mut [CandidateFile]) {
    files.sort_by(|a,b|compare_path(a).cmp(compare_path(b)));
}

fn resolve_selection(refs:&GraphRefs,selection:&PendingSelection,options:&GraphOptions)->Result<(GraphFlags,Vec<String>,Vec<Warning>),AppError> {
    let reflog=options.include_reflogs;
    match selection {
        PendingSelection::All=>Ok((GraphFlags{kind:SelectionKind::All,selected:vec![],globs:vec![],reflog},graph_roots(refs,RootSelection::All,options),vec![])),
        PendingSelection::Head=>Ok((GraphFlags{kind:SelectionKind::Head,selected:vec![],globs:vec![],reflog},graph_roots(refs,RootSelection::Head,options),vec![])),
        PendingSelection::Branches {raw,names,globs}=>{
            let (selected,warnings)=resolve_branch_names(refs,raw,names);
            if raw.iter().any(|reference| !selected.contains(reference)) {
                return Err(error(ErrorCode::InvalidRef,"Selected reference no longer exists"));
            }
            let roots=graph_roots(refs,RootSelection::Branches(&selected),options);
            Ok((GraphFlags{kind:SelectionKind::Branches,selected,globs:globs.clone(),reflog},roots,warnings))
        },
        PendingSelection::SavedBranches {raw,globs}=>{
            // Saved full identities are matched byte-for-byte against the fresh
            // selectable catalog read in this same worker. They are never passed
            // as command arguments or reinterpreted as short names.
            let selectable=|reference:&crate::git::NativeRef| match reference.kind {
                RefType::Head=>true,
                RefType::Remote=>options.show_remote_branches&&reference.symbolic_target.is_none(),
                RefType::Tag=>false,
            };
            let mut selected=Vec::new();let mut warnings=Vec::new();
            for saved in raw {
                match refs.snapshot.refs.iter().find(|reference| &reference.raw_name==saved&&selectable(reference)) {
                    Some(reference)=>selected.push(reference.raw_name.clone()),
                    None=>warnings.push(Warning{code:"viewBranchMissing".into(),message:format!("保存的分支 {} 已不存在，已从筛选结果中忽略。",crate::git::display_bytes(saved).0)}),
                }
            }
            if selected.is_empty()&&globs.is_empty() {
                // Retaining no criteria would leave an empty selection; the
                // verdict is to show all branches with the same warnings.
                warnings.push(Warning{code:"viewFilterEmpty".into(),message:"保存的分支筛选已无有效条件，已显示全部分支。".into()});
                return Ok((GraphFlags{kind:SelectionKind::All,selected:vec![],globs:vec![],reflog},graph_roots(refs,RootSelection::All,options),warnings));
            }
            let roots=graph_roots(refs,RootSelection::Branches(&selected),options);
            Ok((GraphFlags{kind:SelectionKind::Branches,selected,globs:globs.clone(),reflog},roots,warnings))
        },
    }
}

impl Service {
    /// Replace the active watcher after `set_repo` published `repo_id`. The
    /// session lock is only held for the short binding checks and the final
    /// install; stopping the old watcher joins its thread without it.
    pub fn restart_watcher(&self,repo_id:&str) {
        let repo=match self.lock().and_then(|s|s.repo_binding(repo_id)) {Ok(repo)=>repo,Err(_)=>return};
        let paths=WatchPaths {root:repo.root.clone(),git_dir:repo.git_dir.clone(),common_dir:repo.common_dir.clone()};
        let mut watcher=self.watcher.lock().unwrap_or_else(|p|p.into_inner());
        // A late open/restart from an older repository must not touch the
        // watcher installed for the current one.
        if !self.lock().is_ok_and(|s|s.repo_binding(repo_id).is_ok()) {return;}
        self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);
        if let Some(old)=watcher.take() {old.stop();}
        let gate=self.watch.clone();let fire_repo=repo_id.to_owned();
        let started=RepoWatcher::start(paths,Arc::new(move || {
            let fired={let mut gate=gate.lock().unwrap_or_else(|p|p.into_inner());gate.fire(&fire_repo,Instant::now())};
            if let Some((notifier,notice))=fired {notifier(notice);}
        }));
        let mut pending=Some(match started {Ok(started)=>started,Err(e)=>{eprintln!("仓库监听启动失败：{}",e.message);return;}});
        match self.lock() {
            Ok(s)=>if s.repo_binding(repo_id).is_ok() {
                *watcher=pending.take();
                self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(Some(repo_id.into()));
            },
            Err(_)=>{}
        }
        drop(pending);
    }
    pub(super) fn stop_watcher(&self) {
        let mut watcher=self.watcher.lock().unwrap_or_else(|p|p.into_inner());
        self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);
        if let Some(watcher)=watcher.take() {watcher.stop();}
    }
    pub fn set_avatars(&self,svc:crate::avatars::AvatarService) {
        let old={self.avatars.lock().unwrap_or_else(|p|p.into_inner()).replace(Arc::new(svc))};
        if let Some(old)=old {old.shutdown();}
    }
    pub fn get_avatars(&self,request:AvatarsRequest)->Result<AvatarsResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            let Some(avatars)=self.avatars.lock().unwrap_or_else(|p|p.into_inner()).clone() else {
                return Ok(AvatarsResult {enabled:false,avatars:Vec::new(),pending:0});
            };
            let mut seen=std::collections::HashSet::new();
            let mut emails=Vec::new();
            for email in &request.emails {if seen.insert(email.clone()) {emails.push(email.clone());}}
            let (git,repo,commit_lists,epoch)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,lists)=s.commits_by_email(&request.repo_id,&request.query_id,&emails)?;(git,repo,lists,s.epoch)};
            let source=repo_source(&self.runner,&git,&repo,&Budget::rpc())?;
            {let s=self.lock()?;if s.epoch!=epoch {s.live()?;return Err(error(ErrorCode::StaleRequest,"Avatar request is stale"));}s.commits_by_email(&request.repo_id,&request.query_id,&emails)?;}
            let jobs=emails.into_iter().zip(commit_lists).map(|(email,commits)|AvatarJob {email,source:source.clone(),commits}).collect();
            let (avatars,pending)=avatars.get(jobs);
            Ok(AvatarsResult {enabled:true,avatars,pending})
        })();
        attach(result,&request_id)
    }
    pub fn clear_avatar_cache(&self,request:ClearAvatarCacheRequest)->Result<ClearAvatarCacheResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            self.data_dir()?;
            let avatars=self.avatars.lock().unwrap_or_else(|p|p.into_inner()).clone().ok_or_else(||error(ErrorCode::NotConfigured,"头像服务未初始化"))?;
            let removed=avatars.clear()?;
            Ok(ClearAvatarCacheResult {removed})
        })();
        attach(result,&request_id)
    }
    pub fn load_graph(&self, request:LoadGraphRequest)->Result<GraphResult,AppError> {
        self.load_graph_with(request,&self.runner,None,&[],&[])
    }
    /// Cancellable graph read. The job token owns a dedicated read runner, so a
    /// superseded graph read can stop its own Git children without shutting down
    /// the shared runner or another window's read.
    pub fn load_graph_cancellable(&self, request:LoadGraphRequest, cancel:CancelToken)->Result<GraphResult,AppError> {
        self.load_graph_for_retained_refs(request,&[],cancel)
    }
    /// Desktop reloads carry exact ref bytes captured from their prior page.
    /// Rebind against the active catalog at admission, not a guessed short name.
    pub fn load_graph_for_retained_refs(&self, request:LoadGraphRequest, retained_raw:&[Vec<u8>], cancel:CancelToken)->Result<GraphResult,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        // The read joins its children. Keep the caller token usable for
        // projection and layout work in the same job after this call returns.
        self.load_graph_with(request,&reads,Some(&cancel),retained_raw,&[])
    }
    /// The first read after a repository view restore. Saved full ref
    /// identities are bounded at admission and resolved byte-for-byte against
    /// the fresh selectable catalog read by this same worker, so no seed read
    /// and no ambiguous short-name or old query-id fallback is used.
    pub fn load_graph_for_saved_refs(&self, request:LoadGraphRequest, saved_raw:&[Vec<u8>], cancel:CancelToken)->Result<GraphResult,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        self.load_graph_with(request,&reads,Some(&cancel),&[],saved_raw)
    }
    fn load_graph_with(&self, request:LoadGraphRequest, reads:&Runner, cancel:Option<&CancelToken>, retained_raw:&[Vec<u8>], saved_raw:&[Vec<u8>])->Result<GraphResult,AppError> {
        let request_id=request.request_id().to_owned();
        let result=(|| {
            let (lease,git,work)={let mut s=self.lock()?;let git=Self::git(&s)?;let (lease,work)=s.begin_graph_read_saved(&request,cancel,retained_raw,saved_raw)?;(lease,git,work)};
            let budget=Budget::with_duration(Duration::from_secs(60));
            let mut metadata_revoked=false;
            let candidate:Result<GraphCandidate,AppError>=(|| {
                let (repo,refs,roots,flags,options,mut warnings)=match work {
                    GraphWork::Load {repo,selection,options}=>{
                        self.revalidate_with(reads, &git,&repo,lease.epoch,&budget,&mut metadata_revoked,cancel)?;
                        let refs=read_graph_refs(reads,&git,&repo,&budget)?;
                        let (flags,roots,warnings)=resolve_selection(&refs,&selection,&options)?;
                        (repo,refs,roots,flags,options,warnings)
                    },
                    GraphWork::More {repo,refs,roots,flags,options}=>{
                        self.revalidate_with(reads, &git,&repo,lease.epoch,&budget,&mut metadata_revoked,cancel)?;
                        (repo,refs,roots,flags,options,Vec::new())
                    },
                };
                let page=read_graph_log(reads,&git,&repo,&roots,&flags.globs,flags.reflog,&options,lease.requested_count,&budget)?;
                let mut uncommitted=None;
                if options.show_uncommitted&&refs.snapshot.head.oid.as_ref().is_some_and(|head|page.commits.iter().any(|c|&c.hash==head)) {
                    let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                    let guard=WorktreeGuard::load(reads,&git,&repo,&global,&budget)?;
                    warnings.extend_from_slice(guard.warnings());
                    let count=read_uncommitted_count(reads,&git,&repo,&guard,options.show_untracked,&budget)?;
                    if count.is_none() {warnings.push(Warning{code:"uncommittedCountUnavailable".into(),message:"未提交改动的计数不可用".into()});}
                    uncommitted=Some(count);
                }
                Ok(GraphCandidate{refs,roots,flags,page,uncommitted,warnings})
            })();
            let mut s=self.lock()?;
            if cancel.is_some_and(CancelToken::is_cancelled) {
                let _=s.finish_graph(lease,Err(error(ErrorCode::Cancelled,"读取已取消")));
                return Err(error(ErrorCode::Cancelled,"读取已取消"));
            }
            // Metadata invalidation revoked the lease; preserve that RPC's diagnostic.
            if s.epoch!=lease.epoch {s.live()?;if own_metadata_revocation(&s,lease.epoch,metadata_revoked) {if let Err(e)=candidate {return Err(e);}}return Err(error(ErrorCode::StaleRequest,"Graph operation is stale"));}
            s.finish_graph(lease,candidate)
        })();
        result.map_err(|mut e|{e.request_id=request_id;e})
    }
    pub fn get_change_details(&self, request:ChangeDetailsRequest)->Result<ChangeDetailsResult,AppError> {
        self.get_change_details_with(request,&self.runner,None)
    }
    /// Cancellable details read on a job-owned runner. The retained query and
    /// generation guards are unchanged.
    pub fn get_change_details_cancellable(&self, request:ChangeDetailsRequest, cancel:CancelToken)->Result<ChangeDetailsResult,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        let result=self.get_change_details_with(request,&reads,Some(&cancel));
        reads.shutdown();
        result
    }
    fn get_change_details_with(&self, request:ChangeDetailsRequest, reads:&Runner, cancel:Option<&CancelToken>)->Result<ChangeDetailsResult,AppError> {
        let request_id=request.request_id.clone();
        let mut bound_repo:Option<Repo>=None;
        let result=(|| {
            let (lease,git,repo,work,use_mailmap)={let mut s=self.lock()?;let git=Self::git(&s)?;let (lease,repo,work,use_mailmap)=s.begin_change_details_read(&request,cancel)?;(lease,git,repo,work,use_mailmap)};
            bound_repo=Some(repo.clone());
            let budget=Budget::rpc();let mut metadata_revoked=false;
            let candidate:Result<ChangeCandidate,AppError>=(|| {
                self.revalidate_with(reads, &git,&repo,lease.epoch,&budget,&mut metadata_revoked,cancel)?;
                match work {
                    ChangeWork::Commit {oid}=>{
                        let (data,extra)=read_details_with_extra(reads,&git,&repo,&oid,&budget)?;
                        let mailmap=if use_mailmap {Some(read_mailmap_identity(reads,&git,&repo,&oid,&budget)?)}else {None};
                        let files=data.changes.iter().map(|change|tree_file(change,&data.comparison)).collect();
                        let comparison=Some(data.comparison.clone());
                        let mut commit=change_commit(&data,&extra,mailmap);
                        let mut warnings=data.warnings;
                        // Signature display is not a stored preference; the
                        // details surface reports what Git can verify. Without
                        // a verifier environment this optional check is
                        // skipped, so an unsigned commit remains readable.
                        // Signature display is optional. A verifier setup or
                        // execution failure is kept apart from the commit and
                        // file payload so the details surface still renders.
                        match self.current_user_env() {
                            Ok(user) => {
                                let pair=verify_env(reads,&git,&repo,&user,&budget).and_then(|env| {
                                    commit_signature(reads,&git,&repo,&env,&oid,&budget)
                                });
                                match pair {
                                    Ok((signature,signature_warnings)) => {
                                        commit.signature=signature;
                                        warnings.extend(signature_warnings);
                                    }
                                    Err(error)=>warnings.push(Warning {
                                        code:"signatureError".into(),
                                        message:error.message,
                                    }),
                                }
                            }
                            Err(error) if error.code==ErrorCode::NotConfigured => {}
                            Err(error) => warnings.push(Warning {
                                code:"signatureError".into(),
                                message:error.message,
                            }),
                        }
                        Ok(ChangeCandidate {target:ResolvedChangeTarget::Commit {oid},commit:Some(commit),comparison,files,warnings})
                    },
                    ChangeWork::Stash {entry}=>{
                        let (data,extra)=read_details_with_extra(reads,&git,&repo,&entry.oid,&budget)?;
                        if data.commit.parents.first()!=Some(&entry.base) {return Err(error(ErrorCode::RepositoryChanged,"stash 的基准提交与快照不一致"));}
                        let mailmap=if use_mailmap {Some(read_mailmap_identity(reads,&git,&repo,&entry.oid,&budget)?)}else {None};
                        let comparison=Some(data.comparison.clone());
                        let commit=change_commit(&data,&extra,mailmap);
                        let mut files=data.changes.iter().map(|change|tree_file(change,&data.comparison)).collect::<Vec<_>>();
                        let mut warnings=data.warnings;
                        if let Some(untracked)=&entry.untracked {
                            let (part,_)=read_details_with_extra(reads,&git,&repo,untracked,&budget)?;
                            if files.len()+part.changes.len()>10_000 {return Err(error(ErrorCode::OutputLimit,"stash 文件超过 10000 项"));}
                            for change in &part.changes {
                                files.push(CandidateFile {status:ChangeFileStatus::U,change:BoundChange::Tree {comparison:part.comparison.clone(),change:change.clone()},additions:change.additions,deletions:change.deletions,similarity:change.similarity});
                            }
                            warnings.extend(part.warnings);
                        }
                        if files.len()>10_000 {return Err(error(ErrorCode::OutputLimit,"stash 文件超过 10000 项"));}
                        Ok(ChangeCandidate {target:stash_target(&entry),commit:Some(commit),comparison,files,warnings})
                    },
                    ChangeWork::Uncommitted {untracked}=>{
                        let head=read_head_commit(reads,&git,&repo,&budget)?;
                        let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                        let guard=WorktreeGuard::load(reads,&git,&repo,&global,&budget)?;
                        let data=read_uncommitted(reads,&git,&repo,&guard,&head,untracked,false,&budget)?;
                        uncommitted_candidate(head,data,guard.warnings().to_vec())
                    },
                    ChangeWork::Compare {from,to}=>{
                        let (changes,warnings)=read_compare(reads,&git,&repo,&from,&to,&budget)?;
                        let mut files=changes.iter().map(|change|range_file(&from,&to,change)).collect::<Vec<_>>();
                        sort_compare_files(&mut files);
                        Ok(ChangeCandidate {target:ResolvedChangeTarget::Compare {
                            from:CompareEnd::Commit {oid:from},
                            to:CompareEnd::Commit {oid:to},
                        },commit:None,comparison:None,files,warnings})
                    },
                    ChangeWork::CompareWorktree {base,target,untracked}=>{
                        let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                        let guard=WorktreeGuard::load(reads,&git,&repo,&global,&budget)?;
                        let reverse=target.worktree_is_from();
                        let data=read_uncommitted(reads,&git,&repo,&guard,&base,untracked,reverse,&budget)?;
                        let (mut files,warnings)=uncommitted_files(&base,data,guard.warnings().to_vec(),reverse);
                        sort_compare_files(&mut files);
                        Ok(ChangeCandidate {target,commit:None,comparison:None,files,warnings})
                    },
                }
            })();
            let mut s=self.lock()?;
            if cancel.is_some_and(CancelToken::is_cancelled) {
                let _=s.finish_change_details(lease,Err(error(ErrorCode::Cancelled,"读取已取消")));
                return Err(error(ErrorCode::Cancelled,"读取已取消"));
            }
            if s.epoch!=lease.epoch {s.live()?;if own_metadata_revocation(&s,lease.epoch,metadata_revoked) {if let Err(e)=candidate {return Err(e);}}return Err(error(ErrorCode::StaleRequest,"Change details operation is stale"));}
            s.finish_change_details(lease,candidate)
        })();
        // The store work runs after the session lock is released; a failing
        // review store only nulls `codeReview` and adds a warning.
        let mut result=result;
        if let (Ok(details),Some(repo))=(&mut result,&bound_repo) {self.details_code_review(&request,repo,details);}
        attach(result,&request_id)
    }
    pub fn get_change_diff(&self, request:ChangeDiffRequest)->Result<ChangeDiffResult,AppError> {
        self.get_change_diff_with(request,&self.runner,None)
    }
    /// Cancellable diff read on a job-owned runner. The captured details binding
    /// is rechecked before the response is published.
    pub fn get_change_diff_cancellable(&self, request:ChangeDiffRequest, cancel:CancelToken)->Result<ChangeDiffResult,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        let result=self.get_change_diff_with(request,&reads,Some(&cancel));
        reads.shutdown();
        result
    }
    fn get_change_diff_with(&self, request:ChangeDiffRequest, reads:&Runner, cancel:Option<&CancelToken>)->Result<ChangeDiffResult,AppError> {
        let request_id=request.request_id.clone();
        let result=(|| {
            validate_id(&request.request_id,64).map_err(|code|error(code,"Invalid identifier"))?;
            let (git,repo,target,bound,epoch)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,target,bound,_options)=s.bound_file(&request.repo_id,&request.query_id,&request.details_id,&request.file_id)?;(git,repo,target,bound,s.epoch)};
            let reverse=target.worktree_is_from();
            let budget=Budget::rpc();let mut invalid_metadata=false;
            let decoder=crate::encoding::TextDecoder::from_setting("utf8");
            let response:Result<ChangeDiffResult,AppError>=(|| {
                match &bound.change {
                    BoundChange::Tree {comparison,change}=>{
                        let (diff,invalid)=read_file_diff_origin(reads,&git,&repo,comparison,change,&budget);
                        invalid_metadata=invalid;
                        let mut diff=diff?;
                        // Only a configured non-UTF-8 encoding falls back to the
                        // comparison patch read; strict UTF-8 keeps the frozen
                        // single-commit semantics.
                        if diff.status==DiffStatus::UnsupportedEncoding&&decoder.has_label() {
                            let ComparisonTo::Commit{oid}=&comparison.to;
                            let (status,patch,extra)=metadata_gated(reads,&git,&repo,&budget,&mut invalid_metadata,||{
                                read_compare_diff(reads,&git,&repo,&comparison.from,oid,change,&decoder,&budget)
                            })?;
                            diff.status=status;diff.patch=patch;
                            for warning in extra {if !diff.warnings.iter().any(|w|w.code==warning.code) {diff.warnings.push(warning);}}
                        }
                        Ok(ChangeDiffResult {from:diff.from.map(|side|change_side(side,false)),to:diff.to.map(|side|change_side(side,false)),status:diff.status,patch:diff.patch,warnings:diff.warnings})
                    },
                    BoundChange::Range {from,to,change}=>metadata_gated(reads,&git,&repo,&budget,&mut invalid_metadata,||{
                        let (status,patch,warnings)=read_compare_diff(reads,&git,&repo,&ComparisonFrom::Commit{oid:from.clone()},to,change,&decoder,&budget)?;
                        let from=change.from.as_ref().map(|side|raw_change_side(side,false)).transpose()?;
                        let to=change.to.as_ref().map(|side|raw_change_side(side,false)).transpose()?;
                        Ok(ChangeDiffResult {from,to,status,patch,warnings})
                    }),
                    BoundChange::Worktree {base,change,recreated}=>metadata_gated(reads,&git,&repo,&budget,&mut invalid_metadata,||{
                        let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                        let guard=WorktreeGuard::load(reads,&git,&repo,&global,&budget)?;
                        let (status,patch,warnings)=if *recreated {
                            read_recreated_diff(reads,&git,&repo,&guard,change,reverse,&decoder,&budget)?
                        }else {read_worktree_diff(reads,&git,&repo,&guard,base,change,reverse,&decoder,&budget)?};
                        let from=change.from.as_ref().map(|side|raw_change_side(side,reverse)).transpose()?;
                        let to=change.to.as_ref().map(|side|raw_change_side(side,!reverse)).transpose()?;
                        Ok(ChangeDiffResult {from,to,status,patch,warnings})
                    }),
                    BoundChange::Untracked {path,mode}=>metadata_gated(reads,&git,&repo,&budget,&mut invalid_metadata,||{
                        let global=self.current_user_env().map(|env|env.global_config_files()).unwrap_or_default();
                        let guard=WorktreeGuard::load(reads,&git,&repo,&global,&budget)?;
                        verify_untracked(reads,&git,&repo,&guard,path,mode,&budget)?;
                        let mut warnings=guard.warnings().to_vec();
                        let (status,patch)=match read_worktree_bytes(&repo.root,path,2*1024*1024)? {
                            WorktreeBytes::TooLarge=>(DiffStatus::TooLarge,None),
                            WorktreeBytes::Bytes(bytes)=>{
                                if bytes.iter().take(8000).any(|b|*b==0) {(DiffStatus::Binary,None)}
                                else {untracked_patch(path,mode,&bytes,reverse,&decoder)?}
                            },
                        };
                        let side=Some(untracked_surface(path,mode)?);
                        let (from,to)=if reverse {(side,None)}else{(None,side)};
                        warnings.truncate(32);
                        Ok(ChangeDiffResult {from,to,status,patch,warnings})
                    }),
                }
            })();
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(error(ErrorCode::Cancelled,"读取已取消"));
            }
            let mut s=self.lock()?;
            if s.epoch!=epoch {s.live()?;return Err(error(ErrorCode::StaleRequest,"Change diff operation is stale"));}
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
}
