use std::{collections::{HashMap,HashSet},sync::{Arc,Mutex,atomic::{AtomicU64,Ordering}}};
use crate::{git::{Repo,GitExec,RefSnapshot,HistoryPage,DetailData,NativeChange,display_bytes,display_side,history_roots},types::*};
use crate::projects::{StoreTicket,DropPublishTicket};
use crate::git::Budget;
mod actions;
mod graph;
pub use actions::{ActionLease,ReplacementDestination,ResolvedAction,ResolvedPull,ResolvedRef,ResolvedStash,ResolvedTarget};
pub use graph::GraphLease;
pub(crate) use graph::{GraphWork,GraphCandidate,GraphFlags,PendingSelection,SelectionKind,valid_graph_token};
#[allow(unused_imports)] // ChangeLease/BoundFile are consumed by SP2 task 6
pub(crate) use graph::{ChangeLease,ChangeWork,ChangeCandidate,CandidateFile,BoundChange,BoundFile};
#[allow(unused_imports)] // consumed by SP2 task 5 stash bindings
pub(crate) use graph::StashEntry;
pub(crate) use actions::{ActionSlot, preview_file_reset};

#[derive(Clone)]
pub struct OpenOwner {epoch:u64,generation:u64,pub(crate) ticket:StoreTicket}
#[derive(Debug,Clone,PartialEq,Eq)]
pub struct ActiveStamp {epoch:u64}
pub struct ActiveSnapshot {pub root:Option<std::path::PathBuf>,pub repo_id:Option<String>,pub stamp:ActiveStamp}
static DROPS:AtomicU64=AtomicU64::new(0);
pub enum DropAdmission {Work(DropLease),Publish(DropPublishLease),SummaryQueued}
pub struct DropPublishLease {pub(crate) session:Arc<Mutex<Session>>,pub(crate) owner:u64}
pub struct DropLease {
    pub(crate) responsibility:DropPublishLease,pub(crate) drop_id:u64,pub(crate) total:u64,
    pub(crate) lifecycle:u64,pub(crate) ticket:StoreTicket,
    pub(crate) publish:DropPublishTicket,pub(crate) budget:Budget,
}
pub(crate) struct DropRejection {pub summary:TreeDropSummary,pub publish:DropPublishTicket}
impl Drop for DropPublishLease {
    fn drop(&mut self) {match self.session.lock() {Ok(mut s)=>s.release_drop(self.owner),Err(p)=>p.into_inner().release_drop(self.owner)}}
}

pub(crate) const CAPACITY:&str="会话标识或代次容量已耗尽，请完全退出并重新启动应用。";
static IDS:AtomicU64=AtomicU64::new(0);
pub fn error(code:ErrorCode,message:&str)->AppError {AppError::new("",code,message,false)}
pub(crate) fn capacity()->AppError {error(ErrorCode::StaleSession,CAPACITY)}
fn next(value:u64)->Result<u64,AppError> {value.checked_add(1).ok_or_else(capacity)}
fn allocate(counter:&AtomicU64,prefix:&str)->Result<String,AppError> {
    let n=counter.fetch_update(Ordering::SeqCst,Ordering::SeqCst,|n|n.checked_add(1)).map_err(|_|capacity())?;
    Ok(format!("{prefix}_{}",n+1))
}
fn id(value:&str,max:usize)->Result<(),AppError> {validate_id(value,max).map_err(|code|error(code,"Invalid identifier"))}
pub struct HistoryCandidate {pub snapshot:RefSnapshot,pub page:HistoryPage,pub filter_raw:Option<Vec<u8>>,pub show_remote:bool}
#[derive(Debug,Clone)]
pub struct HistoryLease {pub epoch:u64,pub history_generation:u64,pub mode:HistoryMode,pub requested_count:usize}
#[derive(Debug,Clone)]
pub struct DetailsLease {pub epoch:u64,pub history_generation:u64,pub details_generation:u64}
struct Query {
    snapshot:RefSnapshot,roots:Vec<String>,filter_raw:Option<Vec<u8>>,show_remote:bool,
    ref_ids:HashMap<Vec<u8>,String>,displayed:HashSet<String>,result:HistoryResult,
}
struct DetailBinding {id:String,data:DetailData,files:HashMap<String,usize>}
struct HistoryPending {lease:HistoryLease,filter_raw:Option<Vec<u8>>,show_remote:bool}
struct DetailsPending {lease:DetailsLease,oid:String}

#[derive(Clone)]
pub(crate) struct RegistryBinding {
    pub repo_id:String,
    pub project_id:String,
    pub repository_id:String,
    pub repo:Repo,
}

pub struct Session {
    pub(crate) epoch:u64,history_generation:u64,details_generation:u64,picker_generation:u64,
    bootstrap_generation:u64,bootstrap_pending:Option<(u64,u64)>,
    terminal:bool,closed:bool,repo:Option<(Repo,RepoInfo)>,query:Option<Query>,detail:Option<DetailBinding>,
    pub(crate) registry_binding:Option<RegistryBinding>,
    pub(crate) graph:graph::GraphSession,
    history_pending:Option<HistoryPending>,details_pending:Option<DetailsPending>,
    picker_owner:Option<(u64,u64)>,pub(crate) git:Option<GitExec>,
    open_generation:u64,open_owner:Option<OpenOwner>,picker_ticket:Option<StoreTicket>,
    pub(crate) drop_lifecycle:u64,
    pub(crate) drop_owner:Option<u64>,pub(crate) drop_pending:Option<DropRejection>,drop_ticket:Option<StoreTicket>,drop_publish:Option<DropPublishTicket>,
    project_ticket:StoreTicket,
    pub(crate) action:Option<ActionSlot>,action_seq:u64,
    #[cfg(test)] ids:Option<Arc<AtomicU64>>,
}
impl Session {
    pub fn new()->Self {Self {epoch:0,history_generation:0,details_generation:0,picker_generation:0,bootstrap_generation:0,bootstrap_pending:None,
        terminal:false,closed:false,repo:None,query:None,detail:None,registry_binding:None,graph:graph::GraphSession::default(),history_pending:None,details_pending:None,picker_owner:None,git:None,
        open_generation:0,open_owner:None,picker_ticket:None,drop_lifecycle:0,
        drop_owner:None,drop_pending:None,drop_ticket:None,drop_publish:None,
        project_ticket:StoreTicket::new(),action:None,action_seq:0,
        #[cfg(test)] ids:None}}
    fn allocator(&self)->&AtomicU64 {
        #[cfg(test)] if let Some(ids)=&self.ids {return ids;}
        &IDS
    }
    #[cfg(test)]
    pub(crate) fn seed_test_ids(&mut self,n:u64) {self.ids=Some(Arc::new(AtomicU64::new(n)));}
    #[cfg(test)]
    pub(crate) fn seed_test_epoch(&mut self,n:u64) {self.epoch=n;}
    pub(crate) fn live(&self)->Result<(),AppError> {
        if self.terminal {return Err(capacity());}
        if self.closed {return Err(error(ErrorCode::StaleSession,"Session is shut down"));}
        Ok(())
    }
    pub(crate) fn capacity_check(&self)->Result<(),AppError> {self.live()?;if self.allocator().load(Ordering::SeqCst)==u64::MAX {Err(capacity())}else {Ok(())}}
    fn fresh(&self,prefix:&str)->Result<String,AppError> {self.live()?;allocate(self.allocator(),prefix)}
    fn clear(&mut self) {self.repo=None;self.registry_binding=None;self.query=None;self.detail=None;self.graph=graph::GraphSession::default();self.history_pending=None;self.details_pending=None;self.bootstrap_pending=None;}
    pub(crate) fn invalidate(&mut self) {
        self.project_ticket.revoke();self.project_ticket=StoreTicket::new();
        self.revoke_open();if let Some(ticket)=&self.picker_ticket {ticket.revoke();}
        if let Some(ticket)=&self.drop_ticket {ticket.revoke();}if let Some(ticket)=&self.drop_publish {ticket.revoke();}
        if self.terminal||self.closed {self.clear();return;}
        match next(self.epoch).and_then(|epoch|Ok((epoch,next(self.drop_lifecycle)?))) {Ok((epoch,lifecycle))=>{self.epoch=epoch;self.drop_lifecycle=lifecycle;},Err(_)=>self.terminal=true}
        self.clear();
        // Native occupancy remains owned until its callback/cancel/Drop really ends.
    }
    pub(crate) fn close(&mut self) {self.invalidate();self.closed=true;self.git=None;}
    pub fn set_repo(&mut self,repo:Repo)->Result<RepoInfo,AppError> {
        self.live()?;if self.action_running() {return Err(error(ErrorCode::Busy,"已有写操作正在进行"));}
        let epoch=next(self.epoch)?;let repo_id=self.fresh("repo")?;
        let info=RepoInfo {repo_id,display_name:display_bytes(repo.root.file_name().unwrap_or(repo.root.as_os_str()).as_encoded_bytes()).0,
            display_path:display_bytes(repo.root.as_os_str().as_encoded_bytes()).0,object_format:repo.format};
        self.revoke_open();if let Some(ticket)=&self.picker_ticket {ticket.revoke();}
        self.clear();self.epoch=epoch;self.repo=Some((repo,info.clone()));Ok(info)
    }
    pub(crate) fn repo_binding(&self,repo_id:&str)->Result<Repo,AppError> {
        self.live()?;id(repo_id,128)?;
        self.repo.as_ref().filter(|(_,info)|info.repo_id==repo_id).map(|(r,_)|r.clone()).ok_or_else(||error(ErrorCode::StaleSession,"Repository identifier is no longer active"))
    }
    fn query_binding(&self,repo_id:&str,query_id:&str)->Result<&Query,AppError> {
        self.repo_binding(repo_id)?;id(query_id,128)?;
        self.query.as_ref().filter(|q|q.result.query_id==query_id).ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))
    }
    pub fn begin_history(&mut self,req:&LoadHistoryRequest)->Result<HistoryLease,AppError> {
        self.live()?;
        let (request_id,repo_id)=history_ids(req);id(request_id,64)?;self.repo_binding(repo_id)?;
        let (mode,n,filter_raw,show_remote)=match req {
            LoadHistoryRequest::More{query_id,..}=>{
                let q=self.query_binding(repo_id,query_id)?;
                if self.history_pending.is_some() {return Err(error(ErrorCode::Busy,"History is already loading"));}
                if !q.result.more_commits_available||q.result.requested_count>=2000 {return Err(error(ErrorCode::InvalidRequest,"No more history can be loaded"));}
                (HistoryMode::More,(q.result.requested_count+100).min(2000),q.filter_raw.clone(),q.show_remote)
            },
            LoadHistoryRequest::Initial{filter_ref_id,show_remote_branches,..}|LoadHistoryRequest::Refresh{filter_ref_id,show_remote_branches,..}=>{
                let raw=match filter_ref_id {
                    None=>None,
                    Some(ref_id)=>{id(ref_id,128)?;
                        let q=self.query.as_ref().ok_or_else(||error(ErrorCode::InvalidRef,"No current reference catalog"))?;
                        let raw=q.ref_ids.iter().find(|(_,v)|*v==ref_id).map(|(k,_)|k).ok_or_else(||error(ErrorCode::InvalidRef,"Reference identifier is not in this catalog"))?;
                        let native=q.snapshot.refs.iter().find(|r|&r.raw_name==raw).ok_or_else(||error(ErrorCode::InvalidRef,"Unknown reference"))?;
                        if native.kind==RefType::Tag||(native.kind==RefType::Remote&&native.symbolic_target.is_some()) {return Err(error(ErrorCode::InvalidRef,"Reference is not a branch filter"));}
                        Some(raw.clone())
                    }
                };
                (if matches!(req,LoadHistoryRequest::Initial{..}) {HistoryMode::Initial}else {HistoryMode::Refresh},300,raw,*show_remote_branches)
            }
        };
        let generation=next(self.history_generation)?;
        let lease=HistoryLease {epoch:self.epoch,history_generation:generation,mode,requested_count:n};
        self.history_generation=generation;self.detail=None;self.details_pending=None;
        self.history_pending=Some(HistoryPending {lease:lease.clone(),filter_raw,show_remote});Ok(lease)
    }
    pub(crate) fn history_work(&self,lease:&HistoryLease)->Result<(Repo,Option<RefSnapshot>,Option<Vec<String>>,Option<Vec<u8>>,bool),AppError> {
        self.check_history(lease)?;
        let p=self.history_pending.as_ref().ok_or_else(||error(ErrorCode::StaleRequest,"History operation ended"))?;
        let repo=self.repo.as_ref().ok_or_else(||error(ErrorCode::StaleSession,"No repository"))?.0.clone();
        let frozen=if lease.mode==HistoryMode::More {self.query.as_ref()}else {None};
        Ok((repo,frozen.map(|q|q.snapshot.clone()),frozen.map(|q|q.roots.clone()),p.filter_raw.clone(),p.show_remote))
    }
    fn check_history(&self,lease:&HistoryLease)->Result<(),AppError> {
        self.live()?;
        if self.epoch!=lease.epoch||!self.history_pending.as_ref().is_some_and(|p|p.lease.history_generation==lease.history_generation&&p.lease.mode==lease.mode&&p.lease.requested_count==lease.requested_count) {return Err(error(ErrorCode::StaleRequest,"History operation is stale"));}Ok(())
    }
    pub fn finish_history(&mut self,lease:HistoryLease,result:Result<HistoryCandidate,AppError>)->Result<HistoryResult,AppError> {
        self.check_history(&lease)?;
        let prepared=result.and_then(|candidate|self.prepare_history(&lease,candidate));
        self.history_pending=None;
        let query=prepared?;let result=query.result.clone();self.query=Some(query);Ok(result)
    }
    fn prepare_history(&self,lease:&HistoryLease,mut c:HistoryCandidate)->Result<Query,AppError> {
        if c.snapshot.refs.len()>5000||c.page.commits.len()>lease.requested_count||c.page.requested_count!=lease.requested_count {return Err(error(ErrorCode::ParseError,"Invalid history candidate bounds"));}
        let repo=&self.repo.as_ref().ok_or_else(||error(ErrorCode::StaleSession,"No repository"))?.0;
        let mut displayed=HashSet::new();for node in &c.page.commits {
            validate_oid(&node.hash,repo.format).map_err(|code|error(code,"Invalid displayed commit"))?;
            if !displayed.insert(node.hash.clone()) {return Err(error(ErrorCode::ParseError,"Duplicate displayed commit"));}
        }
        let (query_id,ref_ids)=if lease.mode==HistoryMode::More {
            let q=self.query.as_ref().ok_or_else(||error(ErrorCode::StaleSession,"No query"))?;
            c.snapshot=q.snapshot.clone();c.filter_raw=q.filter_raw.clone();c.show_remote=q.show_remote;
            (q.result.query_id.clone(),q.ref_ids.clone())
        }else {
            let query_id=self.fresh("query")?;let mut ids=HashMap::new();
            for r in &c.snapshot.refs {if ids.insert(r.raw_name.clone(),self.fresh("ref")?).is_some() {return Err(error(ErrorCode::ParseError,"Duplicate reference"));}}
            (query_id,ids)
        };
        let mut warnings=c.snapshot.warnings.clone();
        if c.filter_raw.as_ref().is_some_and(|raw|!c.snapshot.refs.iter().any(|r|&r.raw_name==raw&&(r.kind!=RefType::Remote||c.show_remote))) {
            c.filter_raw=None;warnings.push(Warning {code:"filterReset".into(),message:"所选分支已删除或远程分支已隐藏，已切回 All。".into()});
        }
        if warnings.len()>32 {return Err(error(ErrorCode::OutputLimit,"Too many history warnings"));}
        let roots=history_roots(&c.snapshot,c.filter_raw.as_deref(),c.show_remote)?;
        let mut refs=Vec::new();let mut options=Vec::new();
        for r in &c.snapshot.refs {
            let ref_id=ref_ids.get(&r.raw_name).ok_or_else(||error(ErrorCode::ParseError,"Missing reference binding"))?.clone();
            refs.push(CatalogRef {ref_id:ref_id.clone(),name:r.name.clone(),r#type:r.kind,commit_oid:r.commit_oid.clone(),symbolic_target:r.symbolic_target.as_ref().and_then(|raw|ref_ids.get(raw)).cloned()});
            if r.kind==RefType::Head||(r.kind==RefType::Remote&&c.show_remote&&r.symbolic_target.is_none()) {options.push(BranchOption {ref_id:ref_id.clone(),name:r.name.clone(),r#type:if r.kind==RefType::Head {BranchType::Head}else {BranchType::Remote}});}
        }
        let mut attached:HashMap<&str,Vec<GitRef>>=HashMap::new();
        for r in &refs {if r.r#type==RefType::Remote&&!c.show_remote {continue;}if let Some(oid)=&r.commit_oid {attached.entry(oid).or_default().push(GitRef {ref_id:r.ref_id.clone(),hash:oid.clone(),name:r.name.clone(),r#type:r.r#type});}}
        for node in &mut c.page.commits {node.refs=attached.remove(node.hash.as_str()).unwrap_or_default();}
        let state=if c.page.commits.is_empty() {if roots.is_empty()&&c.snapshot.head.kind==HeadKind::Unborn&&c.filter_raw.is_none() {HistoryState::EmptyRepository}else {HistoryState::EmptySelection}}else {HistoryState::Ready};
        let result=HistoryResult {query_id,head:c.snapshot.head.clone(),refs,branch_options:options,effective_filter:c.filter_raw.as_ref().and_then(|raw|ref_ids.get(raw)).cloned(),commits:c.page.commits,
            requested_count:lease.requested_count,more_commits_available:c.page.more,limit_reached:lease.requested_count==2000&&c.page.more,warnings,state};
        Ok(Query {snapshot:c.snapshot,roots,filter_raw:c.filter_raw,show_remote:c.show_remote,ref_ids,displayed,result})
    }
    pub fn begin_details(&mut self,req:&DetailsRequest)->Result<DetailsLease,AppError> {
        self.live()?;id(&req.request_id,64)?;let repo=self.repo_binding(&req.repo_id)?;
        let q=self.query_binding(&req.repo_id,&req.query_id)?;
        if self.history_pending.is_some() {return Err(error(ErrorCode::Busy,"History is loading"));}
        validate_oid(&req.commit_oid,repo.format).map_err(|code|error(code,"Details requires a full commit OID"))?;
        if !q.displayed.contains(&req.commit_oid) {return Err(error(ErrorCode::InvalidOid,"Commit is not displayed in this query"));}
        let generation=next(self.details_generation)?;
        let lease=DetailsLease {epoch:self.epoch,history_generation:self.history_generation,details_generation:generation};
        self.details_generation=generation;self.detail=None;self.details_pending=Some(DetailsPending {lease:lease.clone(),oid:req.commit_oid.clone()});Ok(lease)
    }
    fn check_details(&self,lease:&DetailsLease)->Result<(),AppError> {
        self.live()?;
        if self.epoch!=lease.epoch||self.history_generation!=lease.history_generation||!self.details_pending.as_ref().is_some_and(|p|p.lease.details_generation==lease.details_generation) {return Err(error(ErrorCode::StaleRequest,"Details operation is stale"));}Ok(())
    }
    pub fn finish_details(&mut self,lease:DetailsLease,result:Result<DetailData,AppError>)->Result<DetailsResult,AppError> {
        self.check_details(&lease)?;
        let prepared=result.and_then(|data|self.prepare_details(data));self.details_pending=None;
        let (binding,result)=prepared?;self.detail=Some(binding);Ok(result)
    }
    fn prepare_details(&self,data:DetailData)->Result<(DetailBinding,DetailsResult),AppError> {
        if data.changes.len()>10000||data.warnings.len()>32 {return Err(error(ErrorCode::OutputLimit,"Details candidate exceeds bounds"));}
        if self.details_pending.as_ref().is_none_or(|p|p.oid!=data.commit.hash) {return Err(error(ErrorCode::InvalidOid,"Details commit does not match selection"));}
        let details_id=self.fresh("details")?;let mut files=HashMap::new();let mut changes=Vec::new();
        for (i,c) in data.changes.iter().enumerate() {
            let file_id=self.fresh("file")?;
            changes.push(FileChange {file_id:file_id.clone(),status:c.status,from:c.from.as_ref().map(display_side).transpose()?,to:c.to.as_ref().map(display_side).transpose()?,additions:c.additions,deletions:c.deletions,similarity:c.similarity.map(u64::from)});
            files.insert(file_id,i);
        }
        let result=DetailsResult {details_id:details_id.clone(),commit_details:data.commit.clone(),comparison:data.comparison.clone(),file_changes:changes,warnings:data.warnings.clone()};
        Ok((DetailBinding {id:details_id,data,files},result))
    }
    pub fn diff_binding(&self,req:&DiffRequest)->Result<(Repo,Comparison,NativeChange),AppError> {
        self.live()?;id(&req.request_id,64)?;let repo=self.repo_binding(&req.repo_id)?;self.query_binding(&req.repo_id,&req.query_id)?;id(&req.details_id,128)?;id(&req.file_id,128)?;
        let d=self.detail.as_ref().filter(|d|d.id==req.details_id).ok_or_else(||error(ErrorCode::StaleSession,"Details identifier is no longer active"))?;
        let index=d.files.get(&req.file_id).ok_or_else(||error(ErrorCode::InvalidFile,"File identifier is not in these details"))?;
        Ok((repo,d.data.comparison.clone(),d.data.changes[*index].clone()))
    }
    pub(crate) fn diff_stamp(&self)->(u64,u64,u64) {(self.epoch,self.history_generation,self.details_generation)}
    pub(crate) fn check_diff(&self,stamp:(u64,u64,u64))->Result<(),AppError> {self.live()?;if self.diff_stamp()!=stamp||self.detail.is_none() {Err(error(ErrorCode::StaleRequest,"Diff operation is stale"))}else {Ok(())}}
    pub(crate) fn begin_picker(&mut self)->Result<(u64,u64),AppError> {
        self.live()?;if self.picker_owner.is_some() {return Err(error(ErrorCode::Busy,"A native picker is still unfinished"));}
        let generation=next(self.picker_generation)?;let owner=(self.epoch,generation);
        self.revoke_open();self.picker_ticket=Some(StoreTicket::new());
        self.picker_generation=generation;self.picker_owner=Some(owner);Ok(owner)
    }
    pub(crate) fn picker_store_ticket(&self,owner:(u64,u64))->Result<StoreTicket,AppError> {
        self.check_picker(owner)?;self.picker_ticket.clone().ok_or_else(||error(ErrorCode::StaleRequest,"Picker operation ended"))
    }
    pub(crate) fn check_picker(&self,owner:(u64,u64))->Result<(),AppError> {
        self.live()?;if self.picker_owner!=Some(owner)||self.epoch!=owner.0 {return Err(error(ErrorCode::StaleRequest,"Picker operation is stale"));}Ok(())
    }
    pub(crate) fn release_picker(&mut self,owner:(u64,u64)) {if self.picker_owner==Some(owner) {self.picker_owner=None;if let Some(t)=self.picker_ticket.take() {t.revoke();}}}
    fn revoke_open(&mut self) {if let Some(owner)=self.open_owner.take() {owner.ticket.revoke();}}
    pub(crate) fn reopen_stamp(&self)->Result<(u64,u64),AppError> {
        self.live()?;
        if self.has_repo()||self.open_owner.is_some() {return Err(error(ErrorCode::StaleRequest,"A repository selection superseded refresh"));}
        Ok((self.epoch,self.open_generation))
    }
    pub fn begin_open(&mut self,project_id:&str,repository_id:&str)->Result<OpenOwner,AppError> {
        self.live()?;id(project_id,128)?;id(repository_id,128)?;
        if self.action_running() {return Err(error(ErrorCode::Busy,"已有写操作正在进行"));}
        if self.picker_owner.is_some() {return Err(error(ErrorCode::Busy,"A native picker is still unfinished"));}
        let generation=next(self.open_generation)?;
        self.capacity_check()?;
        let owner=OpenOwner {epoch:self.epoch,generation,ticket:StoreTicket::new()};
        self.revoke_open();self.open_generation=generation;self.open_owner=Some(owner.clone());Ok(owner)
    }
    pub fn check_open(&self,owner:&OpenOwner)->Result<(),AppError> {
        self.live()?;
        if self.epoch!=owner.epoch || !self.open_owner.as_ref().is_some_and(|o|o.epoch==owner.epoch&&o.generation==owner.generation) {return Err(error(ErrorCode::StaleRequest,"Open operation is stale"));}Ok(())
    }
    pub fn release_open(&mut self,owner:&OpenOwner) {if self.open_owner.as_ref().is_some_and(|o|o.epoch==owner.epoch&&o.generation==owner.generation) {self.revoke_open();}}
    pub(crate) fn arrive_drop(&mut self,session:Arc<Mutex<Session>>,total:usize,budget:Budget)->Result<DropAdmission,AppError> {
        let total=u64::try_from(total).ok().filter(|n|*n<=MAX_SAFE_INTEGER as u64).ok_or_else(capacity)?;
        let drop_id=DROPS.fetch_update(Ordering::SeqCst,Ordering::SeqCst,|n|n.checked_add(1).filter(|n|*n<=MAX_SAFE_INTEGER as u64)).map_err(|_|capacity())?+1;
        let publish=DropPublishTicket::new(drop_id);
        if let Some(old)=self.drop_publish.replace(publish.clone()) {old.revoke();}
        if self.drop_owner.is_some() || self.live().is_err() || self.git.is_none() {
            self.drop_pending=Some(DropRejection {summary:TreeDropSummary {drop_id,revision:0,added:0,existing:0,rejected:total,expanded_project_ids:Vec::new()},publish});
            if self.drop_owner.is_some() {return Ok(DropAdmission::SummaryQueued);}
            self.drop_owner=Some(drop_id);return Ok(DropAdmission::Publish(DropPublishLease {session,owner:drop_id}));
        }
        self.drop_owner=Some(drop_id);let ticket=StoreTicket::new();self.drop_ticket=Some(ticket.clone());
        Ok(DropAdmission::Work(DropLease {responsibility:DropPublishLease {session,owner:drop_id},drop_id,total,lifecycle:self.drop_lifecycle,ticket,publish,budget}))
    }
    pub(crate) fn check_drop(&self,lease:&DropLease)->Result<(),AppError> {
        self.live()?;if self.drop_owner!=Some(lease.responsibility.owner)||self.drop_lifecycle!=lease.lifecycle {return Err(error(ErrorCode::StaleRequest,"Drop registration lifecycle is stale"));}Ok(())
    }
    pub(crate) fn release_drop(&mut self,owner:u64) {
        if self.drop_owner==Some(owner) {self.drop_pending=None;self.drop_owner=None;if let Some(ticket)=self.drop_ticket.take() {ticket.revoke();}}
    }
    pub(crate) fn drain_drop(&mut self,owner:u64)->Result<Option<DropRejection>,AppError> {
        if self.drop_owner!=Some(owner) {return Err(error(ErrorCode::StaleRequest,"Drop responsibility ended"));}
        if let Some(summary)=self.drop_pending.take() {return Ok(Some(summary));}
        self.release_drop(owner);Ok(None)
    }
    pub fn active_snapshot(&self)->Result<ActiveSnapshot,AppError> {
        self.live()?;Ok(ActiveSnapshot {root:self.repo.as_ref().map(|(r,_)|r.root.clone()),repo_id:self.repo.as_ref().map(|(_,i)|i.repo_id.clone()),stamp:ActiveStamp {epoch:self.epoch}})
    }
    pub(crate) fn has_repo(&self)->bool {self.repo.is_some()}
    pub(crate) fn project_operation_ticket(&self)->Result<StoreTicket,AppError> {self.live()?;Ok(self.project_ticket.clone())}
    pub(crate) fn check_project_operation(&self,ticket:&StoreTicket)->Result<(),AppError> {
        self.live()?;if !self.project_ticket.same_lifecycle(ticket) {return Err(error(ErrorCode::StaleRequest,"Project operation belongs to an old page"));}Ok(())
    }
    pub fn check_active(&self,stamp:&ActiveStamp)->Result<(),AppError> {self.live()?;if self.epoch!=stamp.epoch {Err(error(ErrorCode::StaleRequest,"Active repository changed while reading projects"))}else {Ok(())}}
    pub(crate) fn begin_bootstrap(&mut self)->Result<(u64,u64),AppError> {
        self.capacity_check()?;
        let generation=next(self.bootstrap_generation)?;
        self.invalidate();self.live()?;self.bootstrap_generation=generation;self.git=None;
        let owner=(self.epoch,generation);self.bootstrap_pending=Some(owner);Ok(owner)
    }
    pub(crate) fn finish_bootstrap(&mut self,owner:(u64,u64),result:Result<GitExec,AppError>)->Result<Bootstrap,AppError> {
        self.capacity_check()?;
        if self.epoch!=owner.0||self.bootstrap_pending!=Some(owner) {return Err(error(ErrorCode::StaleRequest,"Bootstrap operation is stale"));}
        self.bootstrap_pending=None;
        let mut reply=Bootstrap {git:GitState::Ready,git_version:None,display_git_path:None,active_repo:(),diagnostics:vec![]};
        match result {
            Ok(g)=>{reply.git_version=Some(g.version.clone());reply.display_git_path=Some(display_bytes(g.path.as_os_str().as_encoded_bytes()).0);self.git=Some(g);},
            Err(e)=>{reply.git=match e.code {ErrorCode::GitMissing=>GitState::Missing,ErrorCode::GitUnsupported=>GitState::Unsupported,ErrorCode::GitUnavailable=>GitState::Error,_=>return Err(e)};
                reply.diagnostics.push(Warning {code:format!("{:?}",e.code),message:e.message});}
        }Ok(reply)
    }
}
pub(crate) fn history_ids(req:&LoadHistoryRequest)->(&str,&str) {match req {LoadHistoryRequest::Initial{request_id,repo_id,..}|LoadHistoryRequest::Refresh{request_id,repo_id,..}|LoadHistoryRequest::More{request_id,repo_id,..}=>(request_id,repo_id)}}

pub struct PickerLease {pub(crate) session:Arc<Mutex<Session>>,pub(crate) owner:(u64,u64),pub(crate) ticket:StoreTicket,pub(crate) consumed:std::sync::atomic::AtomicBool}
impl Drop for PickerLease {fn drop(&mut self) {match self.session.lock() {Ok(mut s)=>s.release_picker(self.owner),Err(p)=>p.into_inner().release_picker(self.owner)}}}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn accepted_b_replaces_a_even_if_b_fails() {
        let mut s=Session::new();let a=s.begin_open("a","r1").unwrap();let b=s.begin_open("b","r2").unwrap();
        assert_eq!(s.check_open(&a).unwrap_err().code,ErrorCode::StaleRequest);
        s.release_open(&b);assert_eq!(s.check_open(&a).unwrap_err().code,ErrorCode::StaleRequest);
    }
    #[test]
    fn begin_failure_keeps_owner() {
        let mut s=Session::new();let a=s.begin_open("a","r1").unwrap();
        assert!(s.begin_open("bad/path","r2").is_err());assert!(s.check_open(&a).is_ok());
        assert!(s.begin_open("a","bad/path").is_err());assert!(s.check_open(&a).is_ok());
        s.open_generation=u64::MAX;assert!(s.begin_open("b","r2").is_err());assert!(s.check_open(&a).is_ok());
        s.picker_generation=u64::MAX;assert!(s.begin_picker().is_err());assert!(s.check_open(&a).is_ok());
    }
    #[test]
    fn picker_replaces_open_and_occupancy() {
        let mut s=Session::new();let a=s.begin_open("a","r1").unwrap();let p=s.begin_picker().unwrap();
        assert_eq!(s.check_open(&a).unwrap_err().code,ErrorCode::StaleRequest);
        assert!(matches!(s.begin_open("b","r2"),Err(e) if e.code==ErrorCode::Busy));
        s.invalidate();assert!(matches!(s.begin_open("b","r2"),Err(e) if e.code==ErrorCode::Busy));
        s.release_picker(p);let b=s.begin_open("b","r2").unwrap();s.release_open(&a);assert!(s.check_open(&b).is_ok());
    }
    #[test]
    fn successful_setter_revokes_selection_side_effects_only_after_preparation() {
        let mut f=Fixture::new();let owner=f.s.begin_open("a","r1").unwrap();let ticket=owner.ticket.clone();
        f.s.seed_test_ids(u64::MAX);assert!(f.s.set_repo(f.repo.clone()).is_err());
        assert!(ticket.test_admit().is_ok());f.s.seed_test_ids(0);let lifecycle=f.s.drop_lifecycle;
        f.s.set_repo(f.repo.clone()).unwrap();assert!(ticket.test_admit().is_err());assert_eq!(f.s.drop_lifecycle,lifecycle);
    }
    #[test]
    fn explicit_open_requires_both_ids_and_never_restores_auto() {
        let mut s=Session::new();
        assert!(s.begin_open("p","bad/path").is_err());
        s.open_generation=u64::MAX;assert!(s.begin_open("p","r1").is_err());s.open_generation=0;
        let a=s.begin_open("p","r1").unwrap();s.release_open(&a);
        let b=s.begin_open("p","r1").unwrap();s.release_open(&b);
    }
    use crate::{test_common::TestRepo,git::{Runner,Budget,DiscoveryEnv,discover_git,read_refs,read_details}};
    struct Fixture { _t:TestRepo,s:Session,repo:Repo,info:RepoInfo,snapshot:RefSnapshot,data:DetailData,oid:String,other_oid:String }
    impl Fixture {
        fn new()->Self {
            let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.write(b"b",b"two\n");let oid=t.commit("one");
            t.git(&["commit","--allow-empty","-m","second"]);let other_oid=t.oid("HEAD");
            t.git(&["branch","other"]);
            let r=Runner::new();let g=discover_git(&r,&DiscoveryEnv{path:std::env::var_os("PATH"),excluded:vec![]},&Budget::rpc()).unwrap();let repo=t.repo(&r,&g);
            let snapshot=read_refs(&r,&g,&repo,&Budget::rpc()).unwrap();let data=read_details(&r,&g,&repo,&oid,&Budget::rpc()).unwrap();
            let mut s=Session::new();s.ids=Some(Arc::new(AtomicU64::new(0)));let info=s.set_repo(repo.clone()).unwrap();
            Self {_t:t,s,repo,info,snapshot,data,oid,other_oid}
        }
        fn req(&self)->LoadHistoryRequest {LoadHistoryRequest::Initial{request_id:"h".into(),repo_id:self.info.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}}
        fn candidate(&self,n:usize,more:bool)->HistoryCandidate {HistoryCandidate {snapshot:self.snapshot.clone(),page:HistoryPage {commits:vec![GitCommitNode {hash:self.oid.clone(),parent_hashes:vec![],author:"a".into(),email:"e".into(),message:"m".into(),subject_utf8:Some("m".into()),date:1,refs:vec![]},GitCommitNode {hash:self.other_oid.clone(),parent_hashes:vec![self.oid.clone()],author:"a".into(),email:"e".into(),message:"second".into(),subject_utf8:Some("second".into()),date:2,refs:vec![]}],requested_count:n,more},filter_raw:None,show_remote:true}}
        fn history(&mut self)->HistoryResult {let req=self.req();let l=self.s.begin_history(&req).unwrap();let c=self.candidate(300,true);self.s.finish_history(l,Ok(c)).unwrap()}
        fn details_req(&self,h:&HistoryResult)->DetailsRequest {DetailsRequest {request_id:"d".into(),repo_id:self.info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:self.oid.clone()}}
        fn details(&mut self,h:&HistoryResult)->DetailsResult {let req=self.details_req(h);let l=self.s.begin_details(&req).unwrap();self.s.finish_details(l,Ok(self.data.clone())).unwrap()}
        fn diff_req(&self,h:&HistoryResult,d:&DetailsResult)->DiffRequest {DiffRequest {request_id:"f".into(),repo_id:self.info.repo_id.clone(),query_id:h.query_id.clone(),details_id:d.details_id.clone(),file_id:d.file_changes[0].file_id.clone()}}
        fn more(&self,h:&HistoryResult)->LoadHistoryRequest {LoadHistoryRequest::More {request_id:"m".into(),repo_id:self.info.repo_id.clone(),query_id:h.query_id.clone()}}
        fn exhaust_ids(&mut self,n:u64) {self.s.ids=Some(Arc::new(AtomicU64::new(n)));}
    }
    fn exhausted(e:AppError) {assert_eq!(e.code,ErrorCode::StaleSession);assert!(!e.retryable);assert_eq!(e.message,CAPACITY);assert!(!e.diagnostic_truncated);}
    #[test]
    fn setter_failure_preserves_published_state() {
        for boundary in ["ids","epoch"] {
            let mut f=Fixture::new();if boundary=="epoch" {f.s.epoch=u64::MAX;}let h=f.history();let d=f.details(&h);let req=f.diff_req(&h,&d);
            let other=TestRepo::new(ObjectFormat::Sha1);other.write(b"other",b"distinct content\n");let other_oid=other.commit("other repo");
            let r=Runner::new();let g=GitExec{path:crate::test_common::git_binary(),version:"fixture".into()};let other_repo=other.repo(&r,&g);
            assert_ne!(f.repo.root,other_repo.root);assert_ne!(f.oid,other_oid);let inventory=other.inventory();
            let picker=f.s.begin_picker().unwrap();let epoch=f.s.epoch;
            let maps=f.s.query.as_ref().unwrap().ref_ids.clone();let files=f.s.detail.as_ref().unwrap().files.clone();
            if boundary=="ids" {f.exhaust_ids(u64::MAX);}
            let saved_epoch=f.s.epoch;exhausted(f.s.set_repo(other_repo).unwrap_err());
            assert_eq!(f.s.epoch,saved_epoch);assert_eq!(f.s.query.as_ref().unwrap().result,h);assert!(f.s.diff_binding(&req).is_ok());
            assert_eq!(f.s.query.as_ref().unwrap().ref_ids,maps);assert_eq!(f.s.detail.as_ref().unwrap().files,files);assert_eq!(other.inventory(),inventory);
            assert_eq!(f.s.picker_owner,Some(picker));assert_eq!(f.s.repo.as_ref().unwrap().1,f.info);
            assert_eq!(f.s.epoch,epoch);assert!(f.s.check_picker(picker).is_ok());
        }
    }
    #[test]
    fn multi_id_publication_is_atomic_and_burns_ids() {
        for remaining in [1,2] {
        let mut f=Fixture::new();let h=f.history();let d=f.details(&h);let req=f.diff_req(&h,&d);
        let l=f.s.begin_history(&f.req()).unwrap();f.exhaust_ids(u64::MAX-remaining);let c=f.candidate(300,true);
        exhausted(f.s.finish_history(l,Ok(c)).unwrap_err());assert_eq!(f.s.query.as_ref().unwrap().result,h);assert!(f.s.diff_binding(&req).is_err());assert!(f.s.history_pending.is_none());assert_eq!(f.s.allocator().load(Ordering::SeqCst),u64::MAX);
        exhausted(f.s.fresh("discarded").unwrap_err());
        let mut f=Fixture::new();let h=f.history();let l=f.s.begin_details(&f.details_req(&h)).unwrap();f.exhaust_ids(u64::MAX-remaining);
        exhausted(f.s.finish_details(l,Ok(f.data.clone())).unwrap_err());assert!(f.s.detail.is_none());assert!(f.s.details_pending.is_none());assert_eq!(f.s.allocator().load(Ordering::SeqCst),u64::MAX);
        }
        let private=AtomicU64::new(0);let abandoned=allocate(&private,"query").unwrap();let later=allocate(&private,"query").unwrap();assert_ne!(abandoned,later);assert_eq!(later,"query_2");
    }
    #[test]
    fn checked_counter_boundaries_and_rejected_begin_keeps_owner() {
        let ids=AtomicU64::new(u64::MAX-1);assert_eq!(allocate(&ids,"repo").unwrap(),format!("repo_{}",u64::MAX));exhausted(allocate(&ids,"repo").unwrap_err());
        let mut f=Fixture::new();f.s.epoch=u64::MAX-1;f.s.set_repo(f.repo.clone()).unwrap();assert_eq!(f.s.epoch,u64::MAX);exhausted(f.s.set_repo(f.repo.clone()).unwrap_err());
        let mut f=Fixture::new();let h=f.history();let d=f.details(&h);let diff=f.diff_req(&h,&d);
        f.s.history_generation=u64::MAX-1;let old=f.s.begin_history(&f.req()).unwrap();let old_gen=old.history_generation;
        exhausted(f.s.begin_history(&f.req()).unwrap_err());assert_eq!(f.s.history_pending.as_ref().unwrap().lease.history_generation,old_gen);
        let c=f.candidate(300,true);assert!(f.s.finish_history(old,Ok(c)).is_ok());assert!(f.s.diff_binding(&diff).is_err());
        let h=f.s.query.as_ref().unwrap().result.clone();f.s.details_generation=u64::MAX-1;
        let old=f.s.begin_details(&f.details_req(&h)).unwrap();exhausted(f.s.begin_details(&f.details_req(&h)).unwrap_err());assert!(f.s.finish_details(old,Ok(f.data.clone())).is_ok());
        f.s.picker_generation=u64::MAX-1;let owner=f.s.begin_picker().unwrap();assert_eq!(owner.1,u64::MAX);assert_eq!(f.s.begin_picker().unwrap_err().code,ErrorCode::Busy);assert_eq!(f.s.picker_owner,Some(owner));
        f.s.release_picker(owner);exhausted(f.s.begin_picker().unwrap_err());assert!(f.s.query.is_some());assert!(f.s.detail.is_some());
        let mut s=Session::new();s.bootstrap_generation=u64::MAX-1;let owner=s.begin_bootstrap().unwrap();exhausted(s.begin_bootstrap().unwrap_err());assert_eq!(s.bootstrap_pending,Some(owner));
        assert!(s.finish_bootstrap(owner,Ok(GitExec{path:"/usr/bin/git".into(),version:"2.50.1".into()})).is_ok());
    }
    #[test]
    fn failure_n_unchanged_duplicate_more_busy_and_accepted_failure_revokes_details() {
        let mut f=Fixture::new();let h=f.history();let d=f.details(&h);let req=f.diff_req(&h,&d);
        let l=f.s.begin_history(&f.more(&h)).unwrap();assert_eq!(l.requested_count,400);
        assert_eq!(f.s.begin_history(&f.more(&h)).unwrap_err().code,ErrorCode::Busy);assert!(f.s.diff_binding(&req).is_err());
        assert_eq!(f.s.begin_details(&f.details_req(&h)).unwrap_err().code,ErrorCode::Busy);
        assert_eq!(f.s.finish_history(l,Err(error(ErrorCode::GitFailed,"failure"))).unwrap_err().code,ErrorCode::GitFailed);
        assert_eq!(f.s.query.as_ref().unwrap().result,h);assert!(f.s.diff_binding(&req).is_err());assert!(f.s.history_pending.is_none());
        let l=f.s.begin_history(&f.more(&h)).unwrap();assert_eq!(l.requested_count,400);let c=f.candidate(400,true);let mut h=f.s.finish_history(l,Ok(c)).unwrap();
        while h.requested_count<2000 {let l=f.s.begin_history(&f.more(&h)).unwrap();let c=f.candidate(l.requested_count,true);h=f.s.finish_history(l,Ok(c)).unwrap();}
        assert!(h.limit_reached);assert!(h.more_commits_available);assert_eq!(h.query_id,f.s.query.as_ref().unwrap().result.query_id);assert!(f.s.begin_history(&f.more(&h)).is_err());assert!(f.s.query.as_ref().unwrap().displayed.len()<=2000);
    }
    #[test]
    fn old_history_and_details_finally_cannot_clear_new_and_aba_diff_is_stale() {
        let mut f=Fixture::new();let req=f.req();let old=f.s.begin_history(&req).unwrap();let new=f.s.begin_history(&req).unwrap();
        assert_eq!(f.s.finish_history(old,Err(error(ErrorCode::GitFailed,"old"))).unwrap_err().code,ErrorCode::StaleRequest);
        assert_eq!(f.s.history_pending.as_ref().unwrap().lease.history_generation,new.history_generation);
        let c=f.candidate(300,true);let h=f.s.finish_history(new,Ok(c)).unwrap();let req=f.details_req(&h);
        let a=f.s.begin_details(&req).unwrap();let mut other=req.clone();other.commit_oid=f.other_oid.clone();let b=f.s.begin_details(&other).unwrap();let a2=f.s.begin_details(&req).unwrap();
        assert_eq!(f.s.finish_details(a,Ok(f.data.clone())).unwrap_err().code,ErrorCode::StaleRequest);
        assert_eq!(f.s.finish_details(b,Err(error(ErrorCode::GitFailed,"old"))).unwrap_err().code,ErrorCode::StaleRequest);
        assert_eq!(f.s.details_pending.as_ref().unwrap().lease.details_generation,a2.details_generation);
        let d=f.s.finish_details(a2,Ok(f.data.clone())).unwrap();let diff=f.diff_req(&h,&d);let stamp=f.s.diff_stamp();assert!(f.s.diff_binding(&diff).is_ok());
        let l=f.s.begin_details(&req).unwrap();f.s.finish_details(l,Ok(f.data.clone())).unwrap();assert_eq!(f.s.check_diff(stamp).unwrap_err().code,ErrorCode::StaleRequest);assert!(f.s.diff_binding(&diff).is_err());
    }
    #[test]
    fn terminal_denies_numerically_matching_old_and_new_work() {
        for kind in ["history","details","diff","picker","bootstrap"] {
            let mut f=Fixture::new();f.s.epoch=u64::MAX;let h=f.history();let d=f.details(&h);let diff=f.diff_req(&h,&d);let stamp=f.s.diff_stamp();
            let history=if kind=="history" {Some(f.s.begin_history(&f.req()).unwrap())}else {None};
            let details=if kind=="details" {Some(f.s.begin_details(&f.details_req(&h)).unwrap())}else {None};
            let picker=if kind=="picker" {Some(f.s.begin_picker().unwrap())}else {None};
            let probe=if kind=="bootstrap" {f.s.epoch=u64::MAX-1;Some(f.s.begin_bootstrap().unwrap())}else {None};
            assert_eq!(f.s.epoch,u64::MAX);f.s.invalidate();assert_eq!(f.s.epoch,u64::MAX);assert!(f.s.terminal);assert!(f.s.query.is_none());assert!(f.s.history_pending.is_none());assert!(f.s.details_pending.is_none());
            if let Some(l)=history {let c=f.candidate(300,true);exhausted(f.s.finish_history(l,Ok(c)).unwrap_err());}
            if let Some(l)=details {exhausted(f.s.finish_details(l,Ok(f.data.clone())).unwrap_err());}
            if let Some(owner)=picker {exhausted(f.s.check_picker(owner).unwrap_err());assert_eq!(f.s.picker_owner,Some(owner));f.s.release_picker(owner);}
            if let Some(owner)=probe {exhausted(f.s.finish_bootstrap(owner,Ok(GitExec{path:"/usr/bin/git".into(),version:"2.50.1".into()})).unwrap_err());}
            exhausted(f.s.check_diff(stamp).unwrap_err());exhausted(f.s.diff_binding(&diff).unwrap_err());exhausted(f.s.begin_history(&f.req()).unwrap_err());exhausted(f.s.begin_details(&f.details_req(&h)).unwrap_err());exhausted(f.s.begin_picker().unwrap_err());exhausted(f.s.begin_bootstrap().unwrap_err());exhausted(f.s.set_repo(f.repo.clone()).unwrap_err());
            f.s.invalidate();f.s.close();exhausted(f.s.live().unwrap_err());
        }
    }
    #[test]
    fn picker_occupancy_survives_epoch_and_cleanup_cannot_clear_new_slot() {
        let mut f=Fixture::new();let old=f.s.begin_picker().unwrap();f.s.invalidate();
        assert_eq!(f.s.begin_picker().unwrap_err().code,ErrorCode::Busy);assert_eq!(f.s.check_picker(old).unwrap_err().code,ErrorCode::StaleRequest);
        f.s.release_picker(old);let new=f.s.begin_picker().unwrap();f.s.release_picker(old);assert_eq!(f.s.picker_owner,Some(new));
        f.s.release_picker(new);let old=f.s.begin_picker().unwrap();f.s.begin_bootstrap().unwrap();assert_eq!(f.s.begin_picker().unwrap_err().code,ErrorCode::Busy);f.s.release_picker(old);assert!(f.s.begin_picker().is_ok());
    }
    #[test]
    fn invalid_ids_and_details_oid_not_in_display() {
        let mut f=Fixture::new();let h=f.history();let d=f.details(&h);let good=f.diff_req(&h,&d);
        for oid in ["HEAD^".to_owned(),"a".repeat(39),"a".repeat(40)] {let mut req=f.details_req(&h);req.commit_oid=oid;assert_eq!(f.s.begin_details(&req).unwrap_err().code,ErrorCode::InvalidOid);}
        for field in ["repo","query","details","file","request"] {
            let mut req=good.clone();match field {"repo"=>req.repo_id="unknown".into(),"query"=>req.query_id="unknown".into(),"details"=>req.details_id="unknown".into(),"file"=>req.file_id="unknown".into(),_=>req.request_id="bad/path".into()}
            assert!(f.s.diff_binding(&req).is_err());
        }
        assert!(f.s.diff_binding(&good).is_ok());
        let tag=crate::git::NativeRef {raw_name:b"refs/tags/t".to_vec(),name:"t".into(),kind:RefType::Tag,object_oid:f.oid.clone(),commit_oid:Some(f.oid.clone()),symbolic_target:None,annotated:false};f.snapshot.refs.push(tag);let h=f.history();
        let mut req=f.req();if let LoadHistoryRequest::Initial {filter_ref_id,..}=&mut req {*filter_ref_id=Some(h.refs.iter().find(|r|r.r#type==RefType::Tag).unwrap().ref_id.clone());}
        assert_eq!(f.s.begin_history(&req).unwrap_err().code,ErrorCode::InvalidRef);
    }
    #[test]
    fn last_query_ref_details_file_ids_publish_without_wrap() {
        let mut f=Fixture::new();let l=f.s.begin_history(&f.req()).unwrap();let mut c=f.candidate(300,true);c.snapshot.refs.clear();f.exhaust_ids(u64::MAX-1);
        let h=f.s.finish_history(l,Ok(c)).unwrap();assert_eq!(h.query_id,format!("query_{}",u64::MAX));let old=h.clone();
        let l=f.s.begin_history(&f.req()).unwrap();let c=f.candidate(300,true);exhausted(f.s.finish_history(l,Ok(c)).unwrap_err());assert_eq!(f.s.query.as_ref().unwrap().result,old);
        let mut f=Fixture::new();let l=f.s.begin_history(&f.req()).unwrap();let c=f.candidate(300,true);assert_eq!(c.snapshot.refs.len(),2);f.exhaust_ids(u64::MAX-3);
        let h=f.s.finish_history(l,Ok(c)).unwrap();assert!(h.refs.iter().any(|r|r.ref_id==format!("ref_{}",u64::MAX)));exhausted(f.s.fresh("ref").unwrap_err());
        let mut f=Fixture::new();let h=f.history();let l=f.s.begin_details(&f.details_req(&h)).unwrap();let mut data=f.data.clone();data.changes.clear();f.exhaust_ids(u64::MAX-1);
        let d=f.s.finish_details(l,Ok(data)).unwrap();assert_eq!(d.details_id,format!("details_{}",u64::MAX));exhausted(f.s.fresh("details").unwrap_err());
        let mut f=Fixture::new();let h=f.history();let l=f.s.begin_details(&f.details_req(&h)).unwrap();assert_eq!(f.data.changes.len(),2);f.exhaust_ids(u64::MAX-3);
        let d=f.s.finish_details(l,Ok(f.data.clone())).unwrap();assert!(d.file_changes.iter().any(|c|c.file_id==format!("file_{}",u64::MAX)));assert!(f.s.diff_binding(&f.diff_req(&h,&d)).is_ok());exhausted(f.s.fresh("file").unwrap_err());
    }
    #[test]
    fn rejected_generation_begin_preserves_current_detail_binding() {
        let mut f=Fixture::new();let h=f.history();let d=f.details(&h);let req=f.diff_req(&h,&d);f.s.history_generation=u64::MAX;
        exhausted(f.s.begin_history(&f.req()).unwrap_err());assert!(f.s.diff_binding(&req).is_ok());assert!(f.s.history_pending.is_none());
        f.s.details_generation=u64::MAX;exhausted(f.s.begin_details(&f.details_req(&h)).unwrap_err());assert!(f.s.diff_binding(&req).is_ok());assert!(f.s.details_pending.is_none());
        f.s.picker_generation=u64::MAX;exhausted(f.s.begin_picker().unwrap_err());assert!(f.s.diff_binding(&req).is_ok());assert!(f.s.picker_owner.is_none());
    }
    #[test]
    fn exact_refs_and_detail_caps_publish_then_over_cap_preserves_complete_state() {
        let mut f=Fixture::new();let l=f.s.begin_history(&f.req()).unwrap();let mut c=f.candidate(300,true);
        let reference=c.snapshot.refs[0].clone();c.snapshot.refs=(0..5000).map(|i|{let mut r=reference.clone();r.raw_name=format!("refs/heads/r{i}").into_bytes();r.name=format!("r{i}");r}).collect();
        let saved=HistoryCandidate{snapshot:c.snapshot.clone(),page:c.page.clone(),filter_raw:c.filter_raw.clone(),show_remote:c.show_remote};let h=f.s.finish_history(l,Ok(c)).unwrap();assert_eq!(h.refs.len(),5000);
        let l=f.s.begin_history(&f.req()).unwrap();let mut c=saved;c.snapshot.refs.push(reference);assert_eq!(c.snapshot.refs.len(),5001);
        assert_eq!(f.s.finish_history(l,Ok(c)).unwrap_err().code,ErrorCode::ParseError);assert_eq!(f.s.query.as_ref().unwrap().result,h);
        let l=f.s.begin_details(&f.details_req(&h)).unwrap();let mut data=f.data.clone();data.changes=vec![data.changes[0].clone();10000];let saved=data.clone();
        let d=f.s.finish_details(l,Ok(data)).unwrap();assert_eq!(d.file_changes.len(),10000);let unique=d.file_changes.iter().map(|c|&c.file_id).collect::<HashSet<_>>();assert_eq!(unique.len(),10000);
        let l=f.s.begin_details(&f.details_req(&h)).unwrap();let mut data=saved;data.changes.push(data.changes[0].clone());
        assert_eq!(f.s.finish_details(l,Ok(data)).unwrap_err().code,ErrorCode::OutputLimit);assert!(f.s.detail.is_none());assert_eq!(f.s.query.as_ref().unwrap().result,h);
    }
    fn err<T>(r:Result<T,AppError>)->AppError {match r {Err(e)=>e,Ok(_)=>panic!("expected an error")}}
    fn rid(h:&HistoryResult,name:&str,kind:RefType)->String {h.refs.iter().find(|r|r.name==name&&r.r#type==kind).unwrap_or_else(||panic!("missing ref {name}")).ref_id.clone()}
    fn action_request(f:&Fixture,h:&HistoryResult,action:Action)->RunActionRequest {
        RunActionRequest {request_id:"act".into(),repo_id:f.info.repo_id.clone(),query_id:h.query_id.clone(),action}
    }
    fn checkout(name:&str,h:&HistoryResult)->Action {Action::CheckoutBranch {ref_id:rid(h,name,RefType::Head),pull_afterwards:None}}
    fn add_tag_ref(f:&mut Fixture)->String {
        let oid=f.oid.clone();let raw=b"refs/tags/t".to_vec();
        f.snapshot.refs.push(crate::git::NativeRef {raw_name:raw,name:"t".into(),kind:RefType::Tag,object_oid:oid.clone(),commit_oid:Some(oid),symbolic_target:None,annotated:false});
        "t".into()
    }
    #[test]
    fn begin_action_busy_when_slot_taken() {
        let mut f=Fixture::new();let h=f.history();let req=action_request(&f,&h,checkout("other",&h));
        let (lease,repo,_)=f.s.begin_action(&req).unwrap();
        assert_eq!(repo.root,f.repo.root);
        let busy=f.s.begin_action(&req).unwrap_err();
        assert_eq!(busy.code,ErrorCode::Busy);assert_eq!(busy.message,"已有写操作正在进行");
        f.s.finish_action(&lease);assert!(!f.s.action_running());assert!(f.s.begin_action(&req).is_ok());
    }
    #[test]
    fn begin_action_rejects_stale_ids() {
        let mut f=Fixture::new();let h=f.history();
        let mut req=action_request(&f,&h,checkout("other",&h));req.request_id="bad/path".into();
        assert_eq!(f.s.begin_action(&req).unwrap_err().code,ErrorCode::InvalidRequest);
        let mut req=action_request(&f,&h,checkout("other",&h));req.repo_id="unknown".into();
        assert_eq!(f.s.begin_action(&req).unwrap_err().code,ErrorCode::StaleSession);
        let mut req=action_request(&f,&h,checkout("other",&h));req.query_id="unknown".into();
        assert_eq!(f.s.begin_action(&req).unwrap_err().code,ErrorCode::StaleSession);
        assert!(!f.s.action_running());
    }
    #[test]
    fn resolved_kind_must_match() {
        let mut f=Fixture::new();add_tag_ref(&mut f);let h=f.history();
        let delete=Action::DeleteBranch {ref_id:rid(&h,"t",RefType::Tag),force:false,delete_on_remotes:vec![]};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,delete)).unwrap_err().code,ErrorCode::InvalidRef);
        let remote=Action::CheckoutRemoteBranch {ref_id:rid(&h,"other",RefType::Head),branch_name:"x".into()};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,remote)).unwrap_err().code,ErrorCode::InvalidRef);
        assert!(!f.s.action_running());
    }
    #[test]
    fn dash_leading_ref_rejected() {
        let mut f=Fixture::new();let oid=f.oid.clone();
        f.snapshot.refs.push(crate::git::NativeRef {raw_name:b"refs/heads/-x".to_vec(),name:"-x".into(),kind:RefType::Head,object_oid:oid.clone(),commit_oid:Some(oid),symbolic_target:None,annotated:false});
        let h=f.history();
        let e=f.s.begin_action(&action_request(&f,&h,checkout("-x",&h))).unwrap_err();
        assert_eq!(e.code,ErrorCode::InvalidName);assert!(!f.s.action_running());
    }
    #[test]
    fn symbolic_remote_head_rejected() {
        let mut f=Fixture::new();let oid=f.oid.clone();
        f.snapshot.refs.push(crate::git::NativeRef {raw_name:b"refs/remotes/origin/main".to_vec(),name:"origin/main".into(),kind:RefType::Remote,object_oid:oid.clone(),commit_oid:Some(oid),symbolic_target:None,annotated:false});
        f.snapshot.refs.push(crate::git::NativeRef {raw_name:b"refs/remotes/origin/HEAD".to_vec(),name:"origin/HEAD".into(),kind:RefType::Remote,object_oid:f.oid.clone(),commit_oid:Some(f.oid.clone()),symbolic_target:Some(b"refs/remotes/origin/main".to_vec()),annotated:false});
        let h=f.history();
        let action=Action::CheckoutRemoteBranch {ref_id:rid(&h,"origin/HEAD",RefType::Remote),branch_name:"head".into()};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,action)).unwrap_err().code,ErrorCode::InvalidRef);
        assert!(!f.s.action_running());
    }
    #[test]
    fn commit_must_be_displayed() {
        let mut f=Fixture::new();let h=f.history();let unknown="a".repeat(40);
        let create=Action::CreateBranch {name:"made".into(),target_oid:unknown.clone(),checkout:false,force:false};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,create)).unwrap_err().code,ErrorCode::InvalidOid);
        let checkout_commit=Action::CheckoutCommit {oid:unknown};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,checkout_commit)).unwrap_err().code,ErrorCode::InvalidOid);
        let merge=Action::Merge {target:ActionTarget::Commit {oid:"b".repeat(40)},no_fast_forward:false,squash:false,no_commit:false};
        assert_eq!(f.s.begin_action(&action_request(&f,&h,merge)).unwrap_err().code,ErrorCode::InvalidOid);
        assert!(!f.s.action_running());
    }
    #[test]
    fn remote_fields_resolve() {
        let mut f=Fixture::new();add_tag_ref(&mut f);let h=f.history();let branch=rid(&h,"other",RefType::Head);let tag=rid(&h,"t",RefType::Tag);let oid=f.oid.clone();
        let cases=[
            Action::DeleteBranch {ref_id:branch.clone(),force:false,delete_on_remotes:vec!["origin".into()]},
            Action::AddTag {name:"t2".into(),target_oid:oid.clone(),tag_type:TagType::Lightweight,message:String::new(),force:false,push_to_remote:Some("origin".into()),skip_remote_check:false},
            Action::DeleteTag {ref_id:tag.clone(),delete_on_remote:Some("origin".into())},
        ];
        for action in cases {
            let (lease,_,resolved)=f.s.begin_action(&action_request(&f,&h,action)).unwrap();
            match &resolved {
                ResolvedAction::DeleteBranch {delete_on_remotes,..} => assert_eq!(delete_on_remotes,&vec!["origin".to_string()]),
                ResolvedAction::AddTag {push_to_remote,..} => assert_eq!(push_to_remote.as_deref(),Some("origin")),
                ResolvedAction::DeleteTag {delete_on_remote,..} => assert_eq!(delete_on_remote.as_deref(),Some("origin")),
                other => panic!("unexpected resolution: {other:?}"),
            }
            assert!(resolved.has_network());
            assert!(f.s.action_running());
            f.s.finish_action(&lease);
        }
    }
    #[test]
    fn checkout_pull_afterwards_resolves() {
        let mut f=Fixture::new();let oid=f.oid.clone();
        f.snapshot.refs.push(crate::git::NativeRef {raw_name:b"refs/remotes/origin/main".to_vec(),name:"origin/main".into(),kind:RefType::Remote,object_oid:oid.clone(),commit_oid:Some(oid),symbolic_target:None,annotated:false});
        let h=f.history();
        let branch=rid(&h,"other",RefType::Head);let remote=rid(&h,"origin/main",RefType::Remote);
        let action=Action::CheckoutBranch {ref_id:branch,pull_afterwards:Some(PullAfterwards {remote_ref_id:remote,no_fast_forward:false,squash:false})};
        let (lease,_,resolved)=f.s.begin_action(&action_request(&f,&h,action)).unwrap();
        assert!(matches!(resolved,ResolvedAction::CheckoutBranch {pull_afterwards:Some(_),..}));
        assert!(f.s.action_running());f.s.finish_action(&lease);
    }
    #[test]
    fn finish_action_matches_slot_only() {
        let mut f=Fixture::new();let h=f.history();let req=action_request(&f,&h,checkout("other",&h));
        let old=f.s.begin_action(&req).unwrap().0;f.s.finish_action(&old);
        let new=f.s.begin_action(&req).unwrap().0;
        f.s.finish_action(&old);assert!(f.s.action_running());
        assert!(f.s.cancel_action(&new.request_id));f.s.finish_action(&new);assert!(!f.s.action_running());
    }
    #[test]
    fn cancel_action_by_request_id() {
        let mut f=Fixture::new();let h=f.history();let req=action_request(&f,&h,checkout("other",&h));
        let lease=f.s.begin_action(&req).unwrap().0;
        assert!(!f.s.cancel_action("other"));assert!(!lease.cancel.is_cancelled());
        assert!(f.s.cancel_action("act"));assert!(lease.cancel.is_cancelled());
        assert!(f.s.action_running());
        f.s.finish_action(&lease);assert!(!f.s.action_running());
    }
    #[test]
    fn open_and_set_repo_busy_while_running() {
        let mut f=Fixture::new();let h=f.history();let req=action_request(&f,&h,checkout("other",&h));
        let lease=f.s.begin_action(&req).unwrap().0;
        assert_eq!(err(f.s.begin_open("project","repository")).code,ErrorCode::Busy);
        assert_eq!(f.s.set_repo(f.repo.clone()).unwrap_err().code,ErrorCode::Busy);
        f.s.finish_action(&lease);
        let owner=f.s.begin_open("project","repository").unwrap();f.s.release_open(&owner);
    }
    #[test]
    fn invalidate_keeps_action_slot() {
        let mut f=Fixture::new();let h=f.history();let req=action_request(&f,&h,checkout("other",&h));
        let lease=f.s.begin_action(&req).unwrap().0;
        f.s.invalidate();
        assert!(f.s.action_running());assert_eq!(err(f.s.begin_open("project","repository")).code,ErrorCode::Busy);
        assert!(f.s.cancel_action("act"));assert!(lease.cancel.is_cancelled());
        f.s.finish_action(&lease);assert!(!f.s.action_running());
    }
}
