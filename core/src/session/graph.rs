use std::collections::{HashMap,HashSet};
use crate::git::{Repo,HistoryPage,GraphRefs,NativeChange,RawSide,remote_of,display_bytes,display_side};
use crate::types::*;
use super::{error,id,next,Session};

#[derive(Clone,Debug,PartialEq,Eq)]
pub(crate) struct StashEntry {pub(crate) stash_id:String,pub(crate) index:usize,pub(crate) oid:String,pub(crate) base:String,pub(crate) untracked:Option<String>}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum SelectionKind {All,Head,Branches}
#[derive(Clone,Debug)]
pub(crate) struct GraphFlags {pub(crate) kind:SelectionKind,pub(crate) selected:Vec<Vec<u8>>,pub(crate) globs:Vec<String>,pub(crate) reflog:bool}
#[derive(Clone,Debug)]
pub(crate) enum PendingSelection {All,Head,Branches{raw:Vec<Vec<u8>>,names:Vec<String>,globs:Vec<String>},SavedBranches{raw:Vec<Vec<u8>>,globs:Vec<String>}}
#[derive(Debug)]
pub(crate) enum GraphWork {
    Load {repo:Repo,selection:PendingSelection,options:GraphOptions},
    More {repo:Repo,refs:GraphRefs,roots:Vec<String>,flags:GraphFlags,options:GraphOptions},
}
#[derive(Debug)]
pub(crate) struct GraphCandidate {pub(crate) refs:GraphRefs,pub(crate) roots:Vec<String>,pub(crate) flags:GraphFlags,pub(crate) page:HistoryPage,pub(crate) uncommitted:Option<Option<u64>>,pub(crate) warnings:Vec<Warning>}
#[derive(Clone,Debug)]
pub struct GraphLease {pub epoch:u64,pub generation:u64,pub requested_count:usize}
#[derive(Clone,Debug)]
pub(crate) enum BoundChange {
    Tree {#[allow(dead_code)] comparison:Comparison,change:NativeChange},
    Range {from:String,to:String,change:NativeChange},
    Worktree {base:String,change:NativeChange,recreated:bool},
    Untracked {path:Vec<u8>,mode:String},
}
#[derive(Clone,Debug)]
pub(crate) struct BoundFile {#[allow(dead_code)] pub(crate) status:ChangeFileStatus,#[allow(dead_code)] pub(crate) change:BoundChange}
#[allow(dead_code)] // bound_file is consumed by SP2 task 6
#[derive(Clone,Debug)]
pub(crate) struct ChangeBinding {pub(crate) details_id:String,pub(crate) query_id:String,pub(crate) target:ResolvedChangeTarget,pub(crate) comparison:Option<Comparison>,pub(crate) files:HashMap<String,BoundFile>,#[allow(dead_code)] pub(crate) order:Vec<String>}
#[derive(Clone,Debug)]
pub struct ChangeLease {pub epoch:u64,pub generation:u64,pub change_generation:u64}
#[derive(Debug)]
pub(crate) enum ChangeWork {
    Commit{oid:String},Stash{entry:StashEntry},Uncommitted{untracked:bool},
    Compare{from:String,to:String},
    CompareWorktree{base:String,target:ResolvedChangeTarget,untracked:bool},
}
impl ResolvedChangeTarget {
    pub(crate) fn worktree_is_from(&self)->bool {
        matches!(self,Self::Compare{from:CompareEnd::Uncommitted,to:CompareEnd::Commit{..}})
    }
}
#[derive(Debug)]
pub(crate) struct CandidateFile {pub(crate) status:ChangeFileStatus,pub(crate) change:BoundChange,pub(crate) additions:Option<u64>,pub(crate) deletions:Option<u64>,pub(crate) similarity:Option<u8>}
#[derive(Debug)]
pub(crate) struct ChangeCandidate {pub(crate) target:ResolvedChangeTarget,pub(crate) commit:Option<ChangeCommitInfo>,pub(crate) comparison:Option<Comparison>,pub(crate) files:Vec<CandidateFile>,pub(crate) warnings:Vec<Warning>}
pub(crate) struct GraphQuery {
    pub(crate) result:GraphResult,pub(crate) refs:GraphRefs,pub(crate) roots:Vec<String>,pub(crate) flags:GraphFlags,pub(crate) options:GraphOptions,
    pub(crate) ref_ids:HashMap<Vec<u8>,String>,pub(crate) stashes:HashMap<String,StashEntry>,#[allow(dead_code)] pub(crate) displayed:HashSet<String>,#[allow(dead_code)] pub(crate) uncommitted_count:Option<u64>,
}
pub(crate) struct GraphSession {
    pub(crate) query:Option<GraphQuery>,pub(crate) generation:u64,pending:Option<GraphLease>,pending_more:bool,pending_options:Option<GraphOptions>,
    pub(crate) change:Option<ChangeBinding>,pub(crate) change_generation:u64,change_pending:Option<ChangeLease>,change_pending_target:Option<ChangeTarget>,change_pending_query:Option<String>,
}
impl Default for GraphSession {
    fn default()->Self {Self{query:None,generation:0,pending:None,pending_more:false,pending_options:None,change:None,change_generation:0,change_pending:None,change_pending_target:None,change_pending_query:None}}
}
pub(crate) fn valid_graph_token(value: &str) -> bool {
    !value.is_empty() && value.len() <= 255 && !value.starts_with('-') && !value.chars().any(char::is_control)
}
fn validate_token(value:&str)->Result<(),AppError> {
    if !valid_graph_token(value) {
        return Err(error(ErrorCode::InvalidRequest,"Branch selection contains an invalid value"));
    }
    Ok(())
}
fn validate_options(options:&GraphOptions)->Result<(),AppError> {
    for name in &options.hidden_remotes {validate_token(name)?;}
    Ok(())
}
fn graph_stash(entry:&StashEntry)->GraphStash {
    GraphStash{stash_id:entry.stash_id.clone(),selector:format!("refs/stash@{{{}}}",entry.index),base_oid:entry.base.clone(),untracked_oid:entry.untracked.clone()}
}
fn stash_commit(record:&crate::git::StashRecord,entry:&StashEntry)->GraphCommit {
    GraphCommit{hash:record.oid.clone(),parents:vec![record.base.clone()],author:record.author.clone(),email:record.email.clone(),date:record.date,message:record.subject.clone(),subject_utf8:Some(record.subject.clone()),labels:vec![],stash:Some(graph_stash(entry))}
}
impl Session {
    pub(crate) fn commits_by_email(&self,repo_id:&str,query_id:&str,emails:&[String])->Result<(Repo,Vec<Vec<String>>),AppError> {
        let repo=self.repo_binding(repo_id)?;
        id(query_id,128)?;
        let query=self.graph.query.as_ref().filter(|q|q.result.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
        let mut by_email:HashMap<String,Vec<String>>=HashMap::new();
        for commit in &query.result.commits {
            by_email.entry(crate::avatars::normalize_email(&commit.email)).or_default().push(commit.hash.clone());
        }
        let result=emails.iter().map(|email| by_email.get(&crate::avatars::normalize_email(email)).cloned().unwrap_or_default()).collect();
        Ok((repo,result))
    }
    #[allow(private_interfaces)] // the plan fixes this Session interface; GraphWork stays crate-private
    pub fn begin_graph(&mut self,req:&LoadGraphRequest)->Result<(GraphLease,GraphWork),AppError> {
        self.begin_graph_read(req,None,&[])
    }
    pub(crate) fn begin_graph_read(&mut self,req:&LoadGraphRequest,cancel:Option<&crate::exec::CancelToken>,retained_raw:&[Vec<u8>])->Result<(GraphLease,GraphWork),AppError> {
        self.begin_graph_read_saved(req,cancel,retained_raw,&[])
    }
    /// Admit the one graph read that restores a saved view. `saved_raw` are
    /// losslessly retained full ref identities from the repository view. They
    /// are bounded and validated here, then matched against the fresh selectable
    /// catalog inside this same read; they are never forwarded as Git
    /// arguments, names or old query identifiers.
    pub(crate) fn begin_graph_read_saved(&mut self,req:&LoadGraphRequest,cancel:Option<&crate::exec::CancelToken>,retained_raw:&[Vec<u8>],saved_raw:&[Vec<u8>])->Result<(GraphLease,GraphWork),AppError> {
        crate::exec::check_read_cancel(cancel)?;
        self.live()?;
        id(req.request_id(),64)?;
        let repo=self.repo_binding(req.repo_id())?;
        match req {
            LoadGraphRequest::Load {selection,options,count,..} => {
                if *count==0||*count>100000 {return Err(error(ErrorCode::InvalidRequest,"Graph load count outside limits"));}
                validate_options(options)?;
                if !saved_raw.is_empty() {
                    if saved_raw.len()>64 {return Err(error(ErrorCode::InvalidRequest,"Saved branch selection is too large"));}
                    let mut seen=HashSet::new();
                    for reference in saved_raw {
                        if reference.is_empty()||reference.len()>1024||reference.iter().any(|byte|*byte==0)
                            ||!reference.starts_with(b"refs/") {
                            return Err(error(ErrorCode::InvalidRequest,"Saved branch selection contains an invalid reference"));
                        }
                        if !seen.insert(reference.clone()) {
                            return Err(error(ErrorCode::InvalidRequest,"Saved branch selection contains a duplicate reference"));
                        }
                    }
                    if !matches!(selection,GraphSelection::Branches{..}) {
                        return Err(error(ErrorCode::InvalidRequest,"Saved branch selection requires a branch request"));
                    }
                }
                let selection=match selection {
                    GraphSelection::All=>PendingSelection::All,
                    GraphSelection::Head=>PendingSelection::Head,
                    GraphSelection::Branches {ref_ids,names,globs} => {
                        for value in names.iter().chain(globs.iter()) {validate_token(value)?;}
                        if !saved_raw.is_empty() {
                            PendingSelection::SavedBranches {raw:saved_raw.to_vec(),globs:globs.clone()}
                        } else {
                            if ref_ids.is_empty()&&retained_raw.is_empty()&&names.is_empty()&&globs.is_empty() {return Err(error(ErrorCode::InvalidRequest,"Branch selection must not be empty"));}
                            let mut raw=Vec::new();let mut seen=HashSet::new();
                            if !ref_ids.is_empty()||!retained_raw.is_empty() {
                                let q=self.graph.query.as_ref().ok_or_else(||error(ErrorCode::InvalidRef,"No current graph reference catalog"))?;
                                for raw_name in retained_raw {
                                    if !q.ref_ids.contains_key(raw_name) {return Err(error(ErrorCode::InvalidRef,"Selected reference is no longer in this catalog"));}
                                    if seen.insert(raw_name.clone()) {raw.push(raw_name.clone());}
                                }
                                for ref_id in ref_ids {
                                    id(ref_id,128)?;
                                    let (raw_name,_)=q.ref_ids.iter().find(|(_,value)|*value==ref_id).ok_or_else(||error(ErrorCode::InvalidRef,"Reference identifier is not in this catalog"))?;
                                    if seen.insert(raw_name.clone()) {raw.push(raw_name.clone());}
                                }
                            }
                            PendingSelection::Branches {raw,names:names.clone(),globs:globs.clone()}
                        }
                    },
                };
                let generation=next(self.graph.generation)?;
                let lease=GraphLease{epoch:self.epoch,generation,requested_count:*count};
                crate::exec::check_read_cancel(cancel)?;
                self.graph.generation=generation;
                self.graph.change=None;self.graph.change_pending=None;self.graph.change_pending_target=None;self.graph.change_pending_query=None;
                self.graph.pending=Some(lease.clone());self.graph.pending_more=false;self.graph.pending_options=Some(options.clone());
                Ok((lease,GraphWork::Load {repo,selection,options:options.clone()}))
            },
            LoadGraphRequest::More {query_id,count,..} => {
                if *count==0||*count>5000 {return Err(error(ErrorCode::InvalidRequest,"Graph more count outside limits"));}
                id(query_id,128)?;
                let q=self.graph.query.as_ref().filter(|q|q.result.query_id==*query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
                if self.graph.pending.is_some() {return Err(error(ErrorCode::Busy,"Graph is already loading"));}
                if !q.result.more_commits_available||q.result.requested_count>=100000 {return Err(error(ErrorCode::InvalidRequest,"No more graph commits can be loaded"));}
                let requested_count=q.result.requested_count.saturating_add(*count).min(100000);
                let refs=q.refs.clone();let roots=q.roots.clone();let flags=q.flags.clone();let options=q.options.clone();
                let generation=next(self.graph.generation)?;
                let lease=GraphLease{epoch:self.epoch,generation,requested_count};
                crate::exec::check_read_cancel(cancel)?;
                self.graph.generation=generation;
                self.graph.pending=Some(lease.clone());self.graph.pending_more=true;self.graph.pending_options=Some(options.clone());
                Ok((lease,GraphWork::More {repo,refs,roots,flags,options}))
            },
        }
    }
    #[cfg(test)]
    pub(crate) fn begin_change_details(&mut self,req:&ChangeDetailsRequest)->Result<(ChangeLease,Repo,ChangeWork,bool),AppError> {
        self.begin_change_details_read(req,None)
    }
    pub(crate) fn begin_change_details_read(&mut self,req:&ChangeDetailsRequest,cancel:Option<&crate::exec::CancelToken>)->Result<(ChangeLease,Repo,ChangeWork,bool),AppError> {
        crate::exec::check_read_cancel(cancel)?;
        self.live()?;id(&req.request_id,64)?;
        let repo=self.repo_binding(&req.repo_id)?;
        id(&req.query_id,128)?;
        let (work,use_mailmap)={
            let q=self.graph.query.as_ref().filter(|q|q.result.query_id==req.query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
            (resolve_change_work(&req.target,q,repo.format)?,q.options.use_mailmap)
        };
        let generation=self.graph.generation;
        let change_generation=next(self.graph.change_generation)?;
        let lease=ChangeLease{epoch:self.epoch,generation,change_generation};
        crate::exec::check_read_cancel(cancel)?;
        self.graph.change_generation=change_generation;
        self.graph.change=None;self.graph.change_pending=Some(lease.clone());
        self.graph.change_pending_target=Some(req.target.clone());self.graph.change_pending_query=Some(req.query_id.clone());
        Ok((lease,repo,work,use_mailmap))
    }
    fn check_change(&self,lease:&ChangeLease)->Result<(),AppError> {
        self.live()?;
        if self.epoch!=lease.epoch||self.graph.generation!=lease.generation||!self.graph.change_pending.as_ref().is_some_and(|p|p.epoch==lease.epoch&&p.generation==lease.generation&&p.change_generation==lease.change_generation) {
            return Err(error(ErrorCode::StaleRequest,"Change details operation is stale"));
        }
        Ok(())
    }
    pub(crate) fn finish_change_details(&mut self,lease:ChangeLease,result:Result<ChangeCandidate,AppError>)->Result<ChangeDetailsResult,AppError> {
        self.check_change(&lease)?;
        let query_id=self.graph.change_pending_query.clone().ok_or_else(||error(ErrorCode::StaleRequest,"Change details operation is stale"))?;
        let target=self.graph.change_pending_target.clone().ok_or_else(||error(ErrorCode::StaleRequest,"Change details operation is stale"))?;
        let prepared=result.and_then(|candidate| {
            if !change_target_matches(&target,&candidate.target) {return Err(error(ErrorCode::ParseError,"Change details target does not match the request"));}
            self.prepare_change(query_id,candidate)
        });
        self.graph.change_pending=None;self.graph.change_pending_target=None;self.graph.change_pending_query=None;
        let (binding,result)=prepared?;self.graph.change=Some(binding);Ok(result)
    }
    fn prepare_change(&self,query_id:String,c:ChangeCandidate)->Result<(ChangeBinding,ChangeDetailsResult),AppError> {
        if c.files.len()>10_000 {return Err(error(ErrorCode::OutputLimit,"Change details exceeded item limit"));}
        if !self.graph.query.as_ref().is_some_and(|q|q.result.query_id==query_id) {return Err(error(ErrorCode::StaleSession,"Query identifier is no longer active"));}
        let details_id=self.fresh("details2")?;
        let comparison=c.comparison;
        let reverse=c.target.worktree_is_from();
        let mut files=HashMap::new();let mut order=Vec::with_capacity(c.files.len());let mut output=Vec::with_capacity(c.files.len());
        for candidate in c.files {
            let file_id=self.fresh("file2")?;
            let (from,to)=match &candidate.change {
                BoundChange::Tree {change,..}=>(change.from.as_ref().map(|side|change_side(side,false)).transpose()?,change.to.as_ref().map(|side|change_side(side,false)).transpose()?),
                BoundChange::Range {change,..}=>(change.from.as_ref().map(|side|change_side(side,false)).transpose()?,change.to.as_ref().map(|side|change_side(side,false)).transpose()?),
                BoundChange::Worktree {change,..}=>(change.from.as_ref().map(|side|change_side(side,reverse)).transpose()?,change.to.as_ref().map(|side|change_side(side,!reverse)).transpose()?),
                BoundChange::Untracked {path,mode}=>{
                    let side=Some(untracked_side(path,mode)?);
                    if reverse {(side,None)}else{(None,side)}
                },
            };
            output.push(ChangeFile{file_id:file_id.clone(),status:candidate.status,from,to,additions:candidate.additions,deletions:candidate.deletions,similarity:candidate.similarity.map(u64::from)});
            order.push(file_id.clone());
            files.insert(file_id,BoundFile{status:candidate.status,change:candidate.change});
        }
        let mut warnings=c.warnings;warnings.truncate(32);
        let result=ChangeDetailsResult{details_id:details_id.clone(),target:c.target.clone(),commit:c.commit,files:output,code_review:None,warnings};
        Ok((ChangeBinding{details_id,query_id,target:c.target,comparison,files,order},result))
    }
    #[allow(dead_code)] // consumed by SP2 task 6
    pub(crate) fn bound_file(&self,repo_id:&str,query_id:&str,details_id:&str,file_id:&str)->Result<(Repo,ResolvedChangeTarget,BoundFile,GraphOptions),AppError> {
        self.live()?;let repo=self.repo_binding(repo_id)?;id(query_id,128)?;id(details_id,128)?;id(file_id,128)?;
        let q=self.graph.query.as_ref().filter(|q|q.result.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
        let binding=self.graph.change.as_ref().filter(|b|b.details_id==details_id&&b.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Details identifier is no longer active"))?;
        let file=binding.files.get(file_id).cloned().ok_or_else(||error(ErrorCode::InvalidFile,"File identifier is not in these details"))?;
        Ok((repo,binding.target.clone(),file,q.options.clone()))
    }
    /// Resolve the current details binding to the two directory-diff endpoints.
    /// The left end is always a commit/tree; `None` on the right means the
    /// working tree and must never be written as a Git argument.
    pub(crate) fn details_endpoints(&self,repo_id:&str,query_id:&str,details_id:&str)->Result<(Repo,String,Option<String>),AppError> {
        self.live()?;let repo=self.repo_binding(repo_id)?;id(query_id,128)?;id(details_id,128)?;
        let q=self.graph.query.as_ref().filter(|q|q.result.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
        let binding=self.graph.change.as_ref().filter(|b|b.details_id==details_id&&b.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Details identifier is no longer active"))?;
        match &binding.target {
            ResolvedChangeTarget::Commit {oid} => {
                q.result.commits.iter().find(|commit|commit.hash==*oid).ok_or_else(||error(ErrorCode::StaleSession,"Commit is no longer displayed"))?;
                // The graph hides parents at a shallow boundary, but the details
                // comparison was parsed from the commit object itself. Use that
                // recorded first parent so a shallow-boundary commit is never
                // mistaken for a root; only a real root has no parent.
                let from=match binding.comparison.as_ref().map(|comparison|&comparison.from) {
                    Some(ComparisonFrom::Commit {oid})=>oid.clone(),
                    Some(ComparisonFrom::EmptyTree)|None=>crate::git::empty_tree(repo.format).to_owned(),
                };
                Ok((repo,from,Some(oid.clone())))
            },
            ResolvedChangeTarget::Stash {oid,base_oid,..} => Ok((repo,base_oid.clone(),Some(oid.clone()))),
            ResolvedChangeTarget::Uncommitted {head_oid} => Ok((repo,head_oid.clone(),None)),
            ResolvedChangeTarget::Compare {from,to} => {
                let CompareEnd::Commit {oid:from}=from else {return Err(error(ErrorCode::InvalidRequest,"目录 diff 不支持从工作区到提交的比较"));};
                let to=match to {CompareEnd::Commit {oid}=>Some(oid.clone()),CompareEnd::Uncommitted=>None};
                Ok((repo,from.clone(),to))
            },
        }
    }
    /// Resolve the current details binding into the Code Review file identities.
    /// Any non-current repository or details identifier is stale, so a review
    /// cannot be started from another page's or repository's binding.
    pub(crate) fn details_paths(&self,repo_id:&str,details_id:&str)->Result<(Repo,ResolvedChangeTarget,Vec<String>),AppError> {
        let (repo,binding)=self.current_change_binding(repo_id,details_id)?;
        let paths=binding.order.iter().filter_map(|file_id|binding.files.get(file_id)).filter_map(|file|review_path(&file.change)).collect();
        Ok((repo,binding.target.clone(),paths))
    }
    /// Same binding checks as `details_paths` without formatting file paths,
    /// for the details code-review touch.
    pub(crate) fn details_repo_target(&self,repo_id:&str,details_id:&str)->Result<(Repo,ResolvedChangeTarget),AppError> {
        let (repo,binding)=self.current_change_binding(repo_id,details_id)?;
        Ok((repo,binding.target.clone()))
    }
    fn current_change_binding(&self,repo_id:&str,details_id:&str)->Result<(Repo,&ChangeBinding),AppError> {
        self.live()?;let repo=self.repo_binding(repo_id)?;id(details_id,128)?;
        let binding=self.graph.change.as_ref().filter(|b|b.details_id==details_id).ok_or_else(||error(ErrorCode::StaleSession,"Details identifier is no longer active"))?;
        if !self.graph.query.as_ref().is_some_and(|q|q.result.query_id==binding.query_id) {return Err(error(ErrorCode::StaleSession,"Query identifier is no longer active"));}
        Ok((repo,binding))
    }
    fn check_graph(&self,lease:&GraphLease)->Result<(),AppError> {
        self.live()?;
        if self.epoch!=lease.epoch||!self.graph.pending.as_ref().is_some_and(|p|p.epoch==lease.epoch&&p.generation==lease.generation&&p.requested_count==lease.requested_count) {
            return Err(error(ErrorCode::StaleRequest,"Graph operation is stale"));
        }
        Ok(())
    }
    #[allow(private_interfaces)] // the plan fixes this Session interface; GraphCandidate stays crate-private
    pub fn finish_graph(&mut self,lease:GraphLease,result:Result<GraphCandidate,AppError>)->Result<GraphResult,AppError> {
        self.check_graph(&lease)?;
        let more=self.graph.pending_more;
        let options=self.graph.pending_options.clone().ok_or_else(||error(ErrorCode::StaleRequest,"Graph operation is stale"))?;
        let prepared=result.and_then(|candidate|self.prepare_graph(&lease,candidate,more,&options));
        self.graph.pending=None;self.graph.pending_more=false;self.graph.pending_options=None;
        let query=prepared?;let result=query.result.clone();self.graph.query=Some(query);Ok(result)
    }
    fn prepare_graph(&self,lease:&GraphLease,mut c:GraphCandidate,more:bool,options:&GraphOptions)->Result<GraphQuery,AppError> {
        if c.refs.snapshot.refs.len()>5000||c.page.commits.len()>lease.requested_count||c.page.requested_count!=lease.requested_count {
            return Err(error(ErrorCode::ParseError,"Invalid graph candidate bounds"));
        }
        let repo=&self.repo.as_ref().ok_or_else(||error(ErrorCode::StaleSession,"No repository"))?.0;
        let mut page_hashes=HashSet::new();
        for node in &c.page.commits {
            validate_oid(&node.hash,repo.format).map_err(|code|error(code,"Invalid displayed commit"))?;
            if !page_hashes.insert(node.hash.clone()) {return Err(error(ErrorCode::ParseError,"Duplicate displayed commit"));}
        }
        let (query_id,ref_ids,stashes)=if more {
            let q=self.graph.query.as_ref().ok_or_else(||error(ErrorCode::StaleSession,"No graph query"))?;
            c.refs=q.refs.clone();c.roots=q.roots.clone();c.flags=q.flags.clone();
            (q.result.query_id.clone(),q.ref_ids.clone(),q.stashes.clone())
        } else {
            let query_id=self.fresh("graph")?;let mut ids=HashMap::new();
            for r in &c.refs.snapshot.refs {
                if ids.insert(r.raw_name.clone(),self.fresh("ref")?).is_some() {return Err(error(ErrorCode::ParseError,"Duplicate reference"));}
            }
            let mut stashes=HashMap::new();
            for record in &c.refs.stashes {
                let stash_id=self.fresh("stash")?;
                stashes.insert(stash_id.clone(),StashEntry{stash_id,index:record.index,oid:record.oid.clone(),base:record.base.clone(),untracked:record.untracked.clone()});
            }
            (query_id,ids,stashes)
        };
        let mut refs=Vec::with_capacity(c.refs.snapshot.refs.len());
        let mut branch_options=Vec::new();
        for r in &c.refs.snapshot.refs {
            let ref_id=ref_ids.get(&r.raw_name).ok_or_else(||error(ErrorCode::ParseError,"Missing reference binding"))?.clone();
            let symbolic_target=r.symbolic_target.as_ref().and_then(|raw|ref_ids.get(raw)).cloned();
            let remote=if r.kind==RefType::Remote {remote_of(&c.refs.remotes,&r.raw_name).map(|i|display_bytes(&c.refs.remotes[i]).0)} else {None};
            refs.push(GraphRef{ref_id:ref_id.clone(),name:r.name.clone(),r#type:r.kind,commit_oid:r.commit_oid.clone(),object_oid:r.object_oid.clone(),symbolic_target,annotated:r.annotated,remote:remote.clone()});
            if r.kind==RefType::Head||(r.kind==RefType::Remote&&r.symbolic_target.is_none()) {
                branch_options.push(BranchOption{ref_id:ref_id.clone(),name:r.name.clone(),r#type:if r.kind==RefType::Head {BranchType::Head}else {BranchType::Remote}});
            }
        }
        let mut labels:HashMap<String,Vec<GraphLabel>>=HashMap::new();
        for r in &c.refs.snapshot.refs {
            let visible=match r.kind {
                RefType::Head=>true,
                RefType::Tag=>options.show_tags,
                RefType::Remote=>{
                    if !options.show_remote_branches||hidden_remote(&c.refs,options,&r.raw_name) {false}
                    else if r.symbolic_target.is_some() {options.show_remote_heads}
                    else {true}
                },
            };
            if !visible {continue;}
            let Some(oid)=&r.commit_oid else {continue};
            if !page_hashes.contains(oid) {continue;}
            let ref_id=ref_ids.get(&r.raw_name).ok_or_else(||error(ErrorCode::ParseError,"Missing reference binding"))?.clone();
            let remote=if r.kind==RefType::Remote {remote_of(&c.refs.remotes,&r.raw_name).map(|i|display_bytes(&c.refs.remotes[i]).0)} else {None};
            labels.entry(oid.clone()).or_default().push(GraphLabel{ref_id,kind:r.kind,name:r.name.clone(),annotated:r.annotated,remote});
        }
        let mut commits=Vec::with_capacity(c.page.commits.len()+c.refs.stashes.len().min(1000));
        for node in c.page.commits {
            let node_labels=labels.remove(&node.hash).unwrap_or_default();
            commits.push(GraphCommit{hash:node.hash,parents:node.parent_hashes,author:node.author,email:node.email,date:node.date,subject_utf8:node.subject_utf8,message:node.message,labels:node_labels,stash:None});
        }
        if options.show_stashes {
            for record in &c.refs.stashes {
                if !page_hashes.contains(&record.oid) {continue;}
                let entry=stashes.values().find(|entry|entry.index==record.index).ok_or_else(||error(ErrorCode::ParseError,"Missing stash binding"))?;
                if let Some(node)=commits.iter_mut().find(|node|node.hash==record.oid) {
                    if node.stash.is_none() {node.stash=Some(graph_stash(entry));}
                }
            }
            let mut ordered=c.refs.stashes.iter().collect::<Vec<_>>();
            ordered.sort_by(|a,b|b.date.cmp(&a.date));
            let mut inserted=HashSet::new();let mut with_stashes=Vec::with_capacity(commits.len()+c.refs.stashes.len());
            for node in commits.drain(..) {
                for record in &ordered {
                    if record.base!=node.hash||page_hashes.contains(&record.oid)||!inserted.insert(record.oid.clone()) {continue;}
                    let entry=stashes.values().find(|entry|entry.index==record.index).ok_or_else(||error(ErrorCode::ParseError,"Missing stash binding"))?;
                    with_stashes.push(stash_commit(record,entry));
                }
                with_stashes.push(node);
            }
            commits=with_stashes;
        }
        let displayed=commits.iter().map(|node|node.hash.clone()).collect();
        let uncommitted=match c.uncommitted {
            Some(value)=>{
                let head=c.refs.snapshot.head.oid.clone().ok_or_else(||error(ErrorCode::ParseError,"Uncommitted node requires HEAD"))?;
                match value {Some(0)=>None,_=>Some(UncommittedSummary{parent_oid:head,change_count:value})}
            },
            None=>None,
        };
        let uncommitted_count=uncommitted.as_ref().and_then(|summary|summary.change_count);
        let selection=match c.flags.kind {
            SelectionKind::All=>EffectiveSelection::All,
            SelectionKind::Head=>EffectiveSelection::Head,
            SelectionKind::Branches=>{
                let mut selection_ids=Vec::with_capacity(c.flags.selected.len());
                for raw in &c.flags.selected {selection_ids.push(ref_ids.get(raw).ok_or_else(||error(ErrorCode::ParseError,"Missing selected branch binding"))?.clone());}
                EffectiveSelection::Branches{ref_ids:selection_ids,globs:c.flags.globs.clone()}
            },
        };
        let state=if commits.is_empty() {
            if c.roots.is_empty()&&c.flags.kind==SelectionKind::All&&c.refs.snapshot.head.kind==HeadKind::Unborn {HistoryState::EmptyRepository}else {HistoryState::EmptySelection}
        } else {HistoryState::Ready};
        let mut warnings=c.refs.snapshot.warnings.clone();
        warnings.extend(c.refs.warnings.clone());warnings.extend(c.warnings);warnings.truncate(32);
        let result=GraphResult {query_id:query_id.clone(),head:c.refs.snapshot.head.clone(),refs,branch_options,
            remotes:c.refs.remotes.iter().map(|name|display_bytes(name).0).collect(),selection,commits,uncommitted,
            requested_count:lease.requested_count,more_commits_available:c.page.more,limit_reached:lease.requested_count==100000&&c.page.more,
            warnings,state};
        Ok(GraphQuery{result,refs:c.refs,roots:c.roots,flags:c.flags,options:options.clone(),ref_ids,stashes,displayed,uncommitted_count})
    }
}
fn resolve_change_work(target:&ChangeTarget,q:&GraphQuery,format:ObjectFormat)->Result<ChangeWork,AppError> {
    match target {
        ChangeTarget::Commit{oid}=>{
            validate_oid(oid,format).map_err(|_|error(ErrorCode::InvalidOid,"Change target requires a full commit OID"))?;
            if !q.displayed.contains(oid) {return Err(error(ErrorCode::InvalidOid,"Commit is not displayed in this query"));}
            Ok(ChangeWork::Commit{oid:oid.clone()})
        },
        ChangeTarget::Stash{stash_id}=>{
            id(stash_id,128)?;
            let entry=q.stashes.get(stash_id).cloned().ok_or_else(||error(ErrorCode::InvalidRequest,"Stash identifier is not in this query"))?;
            Ok(ChangeWork::Stash{entry})
        },
        ChangeTarget::Uncommitted=>Ok(ChangeWork::Uncommitted{untracked:q.options.show_untracked}),
        ChangeTarget::Compare{from,to}=>{
            for end in [from,to] {
                if let CompareEnd::Commit{oid}=end {
                    validate_oid(oid,format).map_err(|_|error(ErrorCode::InvalidOid,"Change target requires a full commit OID"))?;
                }
            }
            if from==to {return Err(error(ErrorCode::InvalidRequest,"比较两端不能相同"));}
            for end in [from,to] {
                if let CompareEnd::Commit{oid}=end {
                    if !q.displayed.contains(oid) {return Err(error(ErrorCode::InvalidOid,"Commit is not displayed in this query"));}
                }
            }
            match (from,to) {
                (CompareEnd::Commit{oid:from},CompareEnd::Commit{oid:to})=>Ok(ChangeWork::Compare{from:from.clone(),to:to.clone()}),
                (CompareEnd::Commit{oid},CompareEnd::Uncommitted)|(CompareEnd::Uncommitted,CompareEnd::Commit{oid})=>Ok(ChangeWork::CompareWorktree {
                    base:oid.clone(),target:ResolvedChangeTarget::Compare{from:from.clone(),to:to.clone()},untracked:q.options.show_untracked,
                }),
                (CompareEnd::Uncommitted,CompareEnd::Uncommitted)=>Err(error(ErrorCode::InvalidRequest,"比较两端不能相同")),
            }
        },
    }
}
fn change_target_matches(request:&ChangeTarget,resolved:&ResolvedChangeTarget)->bool {
    match (request,resolved) {
        (ChangeTarget::Commit{oid},ResolvedChangeTarget::Commit{oid:actual})=>oid==actual,
        (ChangeTarget::Stash{stash_id},ResolvedChangeTarget::Stash{stash_id:actual,..})=>stash_id==actual,
        (ChangeTarget::Uncommitted,ResolvedChangeTarget::Uncommitted{..})=>true,
        (ChangeTarget::Compare{from,to},ResolvedChangeTarget::Compare{from:resolved_from,to:resolved_to})=>from==resolved_from&&to==resolved_to,
        _=>false,
    }
}
fn change_side(side:&RawSide,worktree:bool)->Result<ChangeSide,AppError> {
    let side=display_side(side)?;
    Ok(ChangeSide{display_path:side.display_path,display_components:side.display_components,path_encoding:side.path_encoding,mode:side.mode,object_kind:side.object_kind,object_oid:if worktree {None}else{Some(side.object_oid)}})
}
fn untracked_side(path:&[u8],mode:&str)->Result<ChangeSide,AppError> {
    if !matches!(mode,"100644"|"100755"|"120000") {return Err(error(ErrorCode::ParseError,"Invalid untracked file mode"));}
    let side=RawSide{path:path.to_vec(),mode:mode.into(),oid:"0".repeat(40),kind:ObjectKind::Blob};
    change_side(&side,true)
}
fn hidden_remote(refs:&GraphRefs,options:&GraphOptions,raw:&[u8])->bool {
    if options.hidden_remotes.is_empty() {return false;}
    match remote_of(&refs.remotes,raw) {Some(i)=>options.hidden_remotes.iter().any(|name|name.as_bytes()==refs.remotes[i].as_slice()),None=>false}
}
/// Display path used as the Code Review file identity: the right side when
/// present, otherwise the left side, in the order the details binding recorded.
fn review_path(change:&BoundChange)->Option<String> {
    match change {
        BoundChange::Tree {change,..}|BoundChange::Range {change,..}|BoundChange::Worktree {change,..}=>
            change.to.as_ref().or(change.from.as_ref()).map(|side|display_bytes(&side.path).0),
        BoundChange::Untracked {path,..}=>Some(display_bytes(path).0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Runner,Budget,RefSnapshot,DiscoveryEnv,discover_git,read_graph_log,read_graph_refs};
    use crate::test_common::TestRepo;
    use crate::types::{EffectiveSelection,TimestampSource,GraphOptions,GraphOrder,HeadKind,HistoryState,LoadGraphRequest,ObjectFormat};

    struct Fixture {_t:TestRepo,s:Session,info:RepoInfo,head:String}
    impl Fixture {
        fn new()->Self {
            let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");let head=t.commit("one");
            let r=Runner::new();let g=discover_git(&r,&DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);
            let mut s=Session::new();let info=s.set_repo(repo).unwrap();
            Self {_t:t,s,info,head}
        }
        fn head_state(&self)->HeadState {HeadState{kind:HeadKind::Attached,oid:Some(self.head.clone()),branch_name:Some("main".into())}}
        fn query(&self,query_id:&str,requested:usize,more:bool)->GraphQuery {
            let head=self.head_state();
            let refs=GraphRefs{snapshot:RefSnapshot{head:head.clone(),refs:vec![],shallow:false,warnings:vec![]},remotes:vec![],stashes:vec![],warnings:vec![]};
            GraphQuery {
                result:GraphResult{query_id:query_id.into(),head,refs:vec![],branch_options:vec![],remotes:vec![],selection:EffectiveSelection::All,commits:vec![],uncommitted:None,requested_count:requested,more_commits_available:more,limit_reached:false,warnings:vec![],state:HistoryState::Ready},
                refs,roots:vec![self.head.clone()],flags:GraphFlags{kind:SelectionKind::All,selected:vec![],globs:vec![],reflog:false},
                options:options(),ref_ids:HashMap::new(),stashes:HashMap::new(),displayed:HashSet::new(),uncommitted_count:None,
            }
        }
        fn candidate(&self,requested:usize,more:bool)->GraphCandidate {
            let q=self.s.graph.query.as_ref().unwrap();
            GraphCandidate{refs:q.refs.clone(),roots:q.roots.clone(),flags:q.flags.clone(),page:HistoryPage{commits:vec![],requested_count:requested,more},uncommitted:None,warnings:vec![]}
        }
    }
    fn options()->GraphOptions {
        GraphOptions{
            order:GraphOrder::Date,first_parent:false,include_reflogs:false,show_remote_branches:true,hidden_remotes:vec![],
            show_remote_heads:true,show_tags:true,show_commits_only_referenced_by_tags:true,show_stashes:true,show_uncommitted:true,
            show_untracked:true,use_mailmap:false,timestamp_source:TimestampSource::Author,
        }
    }
    fn load(f:&mut Fixture,selection:GraphSelection,count:usize)->Result<(GraphLease,GraphWork),AppError> {
        f.s.begin_graph(&LoadGraphRequest::Load{request_id:"g".into(),repo_id:f.info.repo_id.clone(),selection,options:options(),count})
    }
    fn branches(ref_ids:Vec<String>,names:Vec<String>,globs:Vec<String>)->GraphSelection {GraphSelection::Branches{ref_ids,names,globs}}
    fn dated_commit(t:&TestRepo,tree:&str,parents:&[&str],at:i64,message:&str)->String {
        let mut body=format!("tree {tree}\n");
        for parent in parents {body.push_str(&format!("parent {parent}\n"));}
        body.push_str(&format!("author A <a@x> {at} +0000\ncommitter A <a@x> {at} +0000\n\n{message}\n"));
        t.plumbing(&["hash-object","-w","-t","commit","--stdin"],body.as_bytes())
    }

    #[test]
    fn graph_more_rebuilds_displayed_from_visible_commits() {
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");let base=t.commit("one");let tree=t.oid("HEAD^{tree}");
        let x=dated_commit(&t,&tree,&[&base],200,"X");
        t.git(&["update-ref","refs/heads/feature/x",&x]);
        let r=Runner::new();let g=discover_git(&r,&DiscoveryEnv{path:None,excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);
        let mut s=Session::new();let info=s.set_repo(repo.clone()).unwrap();
        let globs=vec!["heads/feature/*".to_owned()];
        let load=LoadGraphRequest::Load{request_id:"g".into(),repo_id:info.repo_id.clone(),selection:GraphSelection::Branches{ref_ids:vec![],names:vec![],globs:globs.clone()},options:options(),count:1};
        let (lease,_)=s.begin_graph(&load).unwrap();
        let refs=read_graph_refs(&r,&g,&repo,&Budget::rpc()).unwrap();
        let page=read_graph_log(&r,&g,&repo,&[],&globs,false,&options(),1,&Budget::rpc()).unwrap();
        let first=s.finish_graph(lease,Ok(GraphCandidate{refs:refs.clone(),roots:vec![],flags:GraphFlags{kind:SelectionKind::Branches,selected:vec![],globs:globs.clone(),reflog:false},page,uncommitted:None,warnings:vec![]})).unwrap();
        assert_eq!(first.commits.iter().map(|c|c.hash.as_str()).collect::<Vec<_>>(),vec![x.as_str()]);
        assert!(s.graph.query.as_ref().unwrap().displayed.contains(&x));
        t.git(&["update-ref","refs/heads/feature/x",&base]);
        let more=LoadGraphRequest::More{request_id:"m".into(),repo_id:info.repo_id.clone(),query_id:first.query_id.clone(),count:1};
        let (lease,_)=s.begin_graph(&more).unwrap();
        let page=read_graph_log(&r,&g,&repo,&[],&globs,false,&options(),2,&Budget::rpc()).unwrap();
        let second=s.finish_graph(lease,Ok(GraphCandidate{refs,roots:vec![],flags:GraphFlags{kind:SelectionKind::All,selected:vec![],globs:vec![],reflog:false},page,uncommitted:None,warnings:vec![]})).unwrap();
        assert_eq!(second.commits.iter().map(|c|c.hash.as_str()).collect::<Vec<_>>(),vec![base.as_str()]);
        let query=s.graph.query.as_ref().unwrap();
        assert_eq!(query.displayed,HashSet::from([base.clone()]));
        assert!(!query.displayed.contains(&x),"removed commit must not stay authorized");
    }

    #[test]
    fn graph_more_count_saturates_at_limit() {
        let mut f=Fixture::new();
        f.s.graph.query=Some(f.query("graph_1",99990,true));
        let req=LoadGraphRequest::More{request_id:"m".into(),repo_id:f.info.repo_id.clone(),query_id:"graph_1".into(),count:5000};
        let (lease,_)=f.s.begin_graph(&req).unwrap();
        assert_eq!(lease.requested_count,100000);
        let c=f.candidate(100000,true);
        let result=f.s.finish_graph(lease,Ok(c)).unwrap();
        assert!(result.more_commits_available);assert!(result.limit_reached);
        assert_eq!(f.s.begin_graph(&req).unwrap_err().code,ErrorCode::InvalidRequest);
        assert!(f.s.graph.pending.is_none());
    }

    #[test]
    fn graph_more_requires_current_query() {
        let mut f=Fixture::new();
        f.s.graph.query=Some(f.query("graph_1",10,true));
        let stale=LoadGraphRequest::More{request_id:"m".into(),repo_id:f.info.repo_id.clone(),query_id:"graph_2".into(),count:1};
        assert_eq!(f.s.begin_graph(&stale).unwrap_err().code,ErrorCode::StaleSession);
        let history=LoadGraphRequest::More{request_id:"m".into(),repo_id:f.info.repo_id.clone(),query_id:"query_1".into(),count:1};
        assert_eq!(f.s.begin_graph(&history).unwrap_err().code,ErrorCode::StaleSession);
        assert_eq!(f.s.graph.query.as_ref().unwrap().result.query_id,"graph_1");
        assert!(f.s.graph.pending.is_none());
    }

    #[test]
    fn begin_graph_validates_selection_content() {
        let mut f=Fixture::new();
        for globs in [vec!["-x".to_owned()],vec![String::new()],vec!["a".repeat(256)],vec!["a\nb".to_owned()]] {
            assert_eq!(load(&mut f,branches(vec![],vec![],globs),10).unwrap_err().code,ErrorCode::InvalidRequest);
            assert!(f.s.graph.pending.is_none());
        }
        for names in [vec!["-x".to_owned()],vec![String::new()],vec!["a".repeat(256)],vec!["a\tb".to_owned()]] {
            assert_eq!(load(&mut f,branches(vec![],names,vec![]),10).unwrap_err().code,ErrorCode::InvalidRequest);
        }
        let mut o=options();o.hidden_remotes=vec!["a\nb".into()];
        let req=LoadGraphRequest::Load{request_id:"g".into(),repo_id:f.info.repo_id.clone(),selection:GraphSelection::All,options:o,count:10};
        assert_eq!(f.s.begin_graph(&req).unwrap_err().code,ErrorCode::InvalidRequest);
        assert_eq!(load(&mut f,branches(vec![],vec![],vec![]),10).unwrap_err().code,ErrorCode::InvalidRequest);
        assert_eq!(load(&mut f,branches(vec!["ref_1".into()],vec![],vec![]),10).unwrap_err().code,ErrorCode::InvalidRef);
        assert!(f.s.graph.pending.is_none());
    }

    fn change_query(f:&Fixture)->GraphQuery {
        let mut q=f.query("graph_1",10,false);q.displayed.insert(f.head.clone());q
    }
    fn change_req(f:&Fixture)->ChangeDetailsRequest {
        ChangeDetailsRequest {request_id:"d".into(),repo_id:f.info.repo_id.clone(),query_id:"graph_1".into(),target:ChangeTarget::Commit{oid:f.head.clone()}}
    }
    fn change_candidate(f:&Fixture,files:Vec<CandidateFile>)->ChangeCandidate {
        ChangeCandidate {target:ResolvedChangeTarget::Commit{oid:f.head.clone()},commit:None,comparison:None,files,warnings:vec![]}
    }
    fn untracked_file(path:&[u8])->CandidateFile {
        CandidateFile {status:ChangeFileStatus::U,change:BoundChange::Untracked{path:path.to_vec(),mode:"100644".into()},additions:None,deletions:None,similarity:None}
    }
    #[test]
    fn old_change_completion_cannot_publish_after_new_begin() {
        let mut f=Fixture::new();f.s.graph.query=Some(change_query(&f));
        let req=change_req(&f);
        let (old,_,work,_)=f.s.begin_change_details(&req).unwrap();
        assert!(matches!(work,ChangeWork::Commit{..}));
        let (new,_,_,_)=f.s.begin_change_details(&req).unwrap();
        assert_eq!(f.s.finish_change_details(old,Ok(change_candidate(&f,vec![]))).unwrap_err().code,ErrorCode::StaleRequest);
        assert!(f.s.graph.change_pending.is_some());
        let result=f.s.finish_change_details(new,Ok(change_candidate(&f,vec![]))).unwrap();
        assert!(result.details_id.starts_with("details2_"));
        assert!(f.s.graph.change.is_some());
    }
    #[test]
    fn change_finish_allocation_is_atomic_under_id_exhaustion() {
        let mut f=Fixture::new();f.s.graph.query=Some(change_query(&f));
        let req=change_req(&f);let (lease,_,_,_)=f.s.begin_change_details(&req).unwrap();
        f.s.seed_test_ids(u64::MAX-2);
        let files=vec![untracked_file(b"one"),untracked_file(b"two")];
        let e=f.s.finish_change_details(lease,Ok(change_candidate(&f,files))).unwrap_err();
        assert_eq!(e.code,ErrorCode::StaleSession);assert_eq!(e.message,crate::session::CAPACITY);
        assert!(f.s.graph.change.is_none());assert!(f.s.graph.change_pending.is_none());
        assert_eq!(f.s.ids.as_ref().unwrap().load(std::sync::atomic::Ordering::SeqCst),u64::MAX);
    }
    #[test]
    fn bound_file_requires_current_graph_and_binding() {
        let mut f=Fixture::new();f.s.graph.query=Some(change_query(&f));
        let req=change_req(&f);let (lease,_,_,_)=f.s.begin_change_details(&req).unwrap();
        let result=f.s.finish_change_details(lease,Ok(change_candidate(&f,vec![untracked_file(b"one")]))).unwrap();
        let file_id=result.files[0].file_id.clone();let details_id=result.details_id.clone();
        let (_,target,bound,options)=f.s.bound_file(&f.info.repo_id,"graph_1",&details_id,&file_id).unwrap();
        assert_eq!(target,ResolvedChangeTarget::Commit{oid:f.head.clone()});
        assert_eq!(bound.status,ChangeFileStatus::U);
        assert!(matches!(bound.change,BoundChange::Untracked{..}));
        assert_eq!(options,f.s.graph.query.as_ref().unwrap().options);assert!(options.show_untracked,"query options must be preserved");
        assert_eq!(f.s.bound_file(&f.info.repo_id,"graph_1","details2_999",&file_id).unwrap_err().code,ErrorCode::StaleSession);
        assert_eq!(f.s.bound_file(&f.info.repo_id,"graph_1",&details_id,"file2_999").unwrap_err().code,ErrorCode::InvalidFile);
        let mut next=f.query("graph_2",10,false);next.displayed.insert(f.head.clone());f.s.graph.query=Some(next);
        assert_eq!(f.s.bound_file(&f.info.repo_id,"graph_1",&details_id,&file_id).unwrap_err().code,ErrorCode::StaleSession);
    }
    #[test]
    fn load_clears_change_binding_and_pending() {
        let mut f=Fixture::new();f.s.graph.query=Some(change_query(&f));
        let req=change_req(&f);let (lease,_,_,_)=f.s.begin_change_details(&req).unwrap();
        let result=f.s.finish_change_details(lease,Ok(change_candidate(&f,vec![untracked_file(b"one")]))).unwrap();
        let file_id=result.files[0].file_id.clone();let details_id=result.details_id.clone();
        let load=LoadGraphRequest::Load{request_id:"g".into(),repo_id:f.info.repo_id.clone(),selection:GraphSelection::All,options:options(),count:10};
        f.s.begin_graph(&load).unwrap();
        assert!(f.s.graph.change.is_none());assert!(f.s.graph.change_pending.is_none());
        assert_eq!(f.s.bound_file(&f.info.repo_id,"graph_1",&details_id,&file_id).unwrap_err().code,ErrorCode::StaleSession);
    }
    #[test]
    fn failed_graph_finish_preserves_old_query_and_generation() {
        let mut f=Fixture::new();
        f.s.graph.query=Some(f.query("graph_1",10,true));
        let req=LoadGraphRequest::More{request_id:"m".into(),repo_id:f.info.repo_id.clone(),query_id:"graph_1".into(),count:1};
        let (lease,_)=f.s.begin_graph(&req).unwrap();
        assert_eq!(f.s.finish_graph(lease,Err(error(ErrorCode::GitFailed,"failure"))).unwrap_err().code,ErrorCode::GitFailed);
        assert_eq!(f.s.graph.query.as_ref().unwrap().result.query_id,"graph_1");
        assert!(f.s.graph.pending.is_none());
        let mut bad=f.candidate(11,true);bad.page.requested_count=9;
        let (lease,_)=f.s.begin_graph(&req).unwrap();
        assert_eq!(f.s.finish_graph(lease,Ok(bad)).unwrap_err().code,ErrorCode::ParseError);
        assert_eq!(f.s.graph.query.as_ref().unwrap().result.query_id,"graph_1");
        assert!(f.s.graph.pending.is_none());
    }
}
