#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicUsize;
use std::{os::unix::ffi::OsStrExt,path::{Path,PathBuf},sync::{Arc,Mutex,MutexGuard,RwLock,atomic::{AtomicBool,Ordering}}};
use crate::{askpass::AskpassBroker,avatars::AvatarService,exec::{CancelToken,UserEnv,OpRunner,check_read_cancel},git::*,integrations::launcher::BackgroundLauncher,notice::Notifier,review::{ReviewStore,repo_key},session::{Session,HistoryCandidate,OpenOwner,RegistryBinding,history_ids,error},projects::StoreTicket,store::Clock,types::*,watcher::{RepoWatcher,WatchGate}};
pub use crate::session::{PickerLease,DropAdmission,DropLease,DropPublishLease};

/// Native folder picker behind `add_project`. Blocking: `pick_and_add` calls it
/// on the command worker after the picker lease is taken. The desktop layer
/// installs the dialog implementation; tests install a scripted one.
pub trait FolderPicker: Send + Sync {
    /// `Ok(None)` is a user cancel; `Err` means no usable selection was made.
    fn pick_folder(&self)->Result<Option<PathBuf>,AppError>;
}

mod actions;
mod files;
mod graph;
mod project_tree;
mod repo;
mod review;
mod repo_names;
mod settings;
use crate::settings::SettingsState;
use settings::UserEnvSource;
pub use settings::SettingsWriteError;
pub use project_tree::TreeScanLease;
pub use actions::{ResetFilePreview, WorkspaceIdentity};
#[cfg(debug_assertions)]
pub use project_tree::test_support as project_tree_test_support;
/// Test-support counter proving a window did not construct a second core
/// service. Compiled out of production builds.
#[cfg(any(test, feature = "test-support"))]
static SERVICE_CREATIONS:AtomicUsize=AtomicUsize::new(0);
static NEXT_SERVICE:std::sync::atomic::AtomicU64=std::sync::atomic::AtomicU64::new(1);
/// Number of core services constructed in this process (test support only).
#[cfg(any(test, feature = "test-support"))]
pub fn service_creation_count()->usize {SERVICE_CREATIONS.load(Ordering::SeqCst)}
/// Reset the test-support construction counter.
#[cfg(any(test, feature = "test-support"))]
pub fn reset_service_creation_count() {SERVICE_CREATIONS.store(0,Ordering::SeqCst);}

pub struct Service {instance:u64,runner:Runner,pub(crate) action_reads:Runner,environment:DiscoveryEnv,session:Arc<Mutex<Session>>,pub(crate) tree:project_tree::TreeService,pub(crate) user_env:Mutex<Option<UserEnv>>,pub(crate) askpass:Mutex<Option<AskpassBroker>>,pub(crate) ops:OpRunner,pub(crate) notifier:Mutex<Option<Notifier>>,pub(crate) watch:Arc<Mutex<WatchGate>>,pub(crate) watcher:Mutex<Option<RepoWatcher>>,pub(crate) data_dir:Mutex<Option<PathBuf>>,pub(crate) settings:Mutex<Option<SettingsState>>,pub(crate) reviews:Mutex<Option<ReviewStore>>,pub(crate) repo_states:Mutex<Option<crate::repo_state::RepoStateStore>>,pub(crate) opener:Mutex<Option<Arc<dyn crate::opener::Opener>>>,pub(crate) save_picker:Mutex<Option<Arc<dyn crate::integrations::archive::SavePicker>>>,pub(crate) folder_picker:Mutex<Option<Arc<dyn FolderPicker>>>,pub(crate) terminal_base:Mutex<PathBuf>,pub(crate) background:Mutex<Option<Arc<dyn BackgroundLauncher>>>,pub(crate) clock:Arc<RwLock<Clock>>,pub(crate) env_source:Mutex<UserEnvSource>,pub(crate) avatars:Mutex<Option<Arc<AvatarService>>>}
pub struct OpenLease {session:Arc<Mutex<Session>>,pub(crate) owner:OpenOwner,project_id:String,repository_id:String,project_root:PathBuf,candidate_root:PathBuf,repo:Repo,consumed:AtomicBool}
/// A validated open that has not changed the active repository yet.
pub struct PreparedProjectOpen {lease:OpenLease, git:GitExec, repo:Repo, cancel:CancelToken}
impl PreparedProjectOpen {
    pub fn root(&self)->&Path { &self.repo.root }
}
pub struct MutationLease {session:Arc<Mutex<Session>>,ticket:StoreTicket}
impl Drop for OpenLease {fn drop(&mut self) {match self.session.lock() {Ok(mut s)=>s.release_open(&self.owner),Err(p)=>p.into_inner().release_open(&self.owner)}}}
fn attach<T>(result:Result<T,AppError>,request_id:&str)->Result<T,AppError> {result.map_err(|mut e|{e.request_id=request_id.into();e})}
fn own_metadata_revocation(s:&Session,epoch:u64,revoked:bool)->bool {revoked&&Some(s.epoch)==epoch.checked_add(1)}
impl Service {
    pub fn new(runner:Runner,environment:DiscoveryEnv)->Self {
        #[cfg(any(test, feature = "test-support"))]
        {let _=SERVICE_CREATIONS.fetch_add(1,Ordering::SeqCst);}
        Self {instance:NEXT_SERVICE.fetch_add(1,std::sync::atomic::Ordering::Relaxed),runner,action_reads:Runner::new(),environment,session:Arc::new(Mutex::new(Session::new())),tree:project_tree::TreeService::new(),user_env:Mutex::new(None),askpass:Mutex::new(None),ops:OpRunner::new(),notifier:Mutex::new(None),watch:Arc::new(Mutex::new(WatchGate::new())),watcher:Mutex::new(None),data_dir:Mutex::new(None),settings:Mutex::new(None),reviews:Mutex::new(None),repo_states:Mutex::new(None),opener:Mutex::new(None),save_picker:Mutex::new(None),folder_picker:Mutex::new(None),terminal_base:Mutex::new(std::env::temp_dir()),background:Mutex::new(None),clock:Arc::new(RwLock::new(crate::store::system_clock())),env_source:Mutex::new(UserEnvSource::Fixed),avatars:Mutex::new(None)}}
    pub fn set_opener(&self,opener:Arc<dyn crate::opener::Opener>) {
        *self.opener.lock().unwrap_or_else(|p|p.into_inner())=Some(opener);
    }
    /// Install the one desktop-owned external-diff launcher. Only the first
    /// installation wins: calls never create or replace a launcher.
    pub fn set_background_launcher(&self,launcher:Arc<dyn BackgroundLauncher>) {
        let mut slot=self.background.lock().unwrap_or_else(|p|p.into_inner());
        if slot.is_none() {*slot=Some(launcher);}
    }
    /// Narrow cross-crate test hook: hold the repo-state lock while the
    /// caller proves a concurrent path does not acquire it.
    #[cfg(feature = "test-support")]
    pub fn with_repo_states_locked<R>(&self,f:impl FnOnce()->R)->R {
        let _guard=self.repo_states.lock().unwrap_or_else(|p|p.into_inner());
        f()
    }
    pub fn set_save_picker(&self,picker:Arc<dyn crate::integrations::archive::SavePicker>) {
        *self.save_picker.lock().unwrap_or_else(|p|p.into_inner())=Some(picker);
    }
    pub fn set_folder_picker(&self,picker:Arc<dyn FolderPicker>) {
        *self.folder_picker.lock().unwrap_or_else(|p|p.into_inner())=Some(picker);
    }
    pub fn set_terminal_base(&self,dir:PathBuf) {
        *self.terminal_base.lock().unwrap_or_else(|p|p.into_inner())=dir;
    }
    pub fn set_user_env(&self,env:UserEnv) {
        // Lock order: env_source → user_env, matching update_settings.
        let mut source=self.env_source.lock().unwrap_or_else(|p|p.into_inner());
        *self.user_env.lock().unwrap_or_else(|p|p.into_inner())=Some(env);
        *source=UserEnvSource::Fixed;
    }
    pub fn set_notifier(&self,notifier:Notifier) {
        *self.notifier.lock().unwrap_or_else(|p|p.into_inner())=Some(notifier.clone());
        self.watch.lock().unwrap_or_else(|p|p.into_inner()).set_notifier(notifier);
    }
    pub fn current_user_env(&self)->Result<UserEnv,AppError> {self.user_env.lock().unwrap_or_else(|p|p.into_inner()).clone().ok_or_else(||error(ErrorCode::NotConfigured,"用户环境未初始化"))}
    fn lock(&self)->Result<MutexGuard<'_,Session>,AppError> {self.session.lock().map_err(|_|error(ErrorCode::StaleSession,"Session mutex is poisoned; restart the application"))}
    fn revoke_locked(&self,s:&mut Session) {
        let registry_binding=s.registry_binding.take();
        s.invalidate();
        // Only metadata revocation preserves a recovery identity; this is not
        // an active repo binding and cannot authorize any read or write.
        s.registry_binding=registry_binding;
        self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);
    }
    /// Stop and join the installed watcher only if no repository is current.
    /// The watcher lock serializes this cleanup with restart_watcher; the
    /// session check keeps an old invalidation's late cleanup from touching a
    /// watcher installed for a repository published after that invalidation.
    fn stop_watcher_if_unbound(&self) {
        let mut watcher=self.watcher.lock().unwrap_or_else(|p|p.into_inner());
        let bound=match self.session.lock() {Ok(s)=>s.has_repo(),Err(_)=>false};
        if bound {return;}
        self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);
        if let Some(watcher)=watcher.take() {watcher.stop();}
    }
    pub fn begin_project_operation(&self)->Result<MutationLease,AppError> {
        let ticket=self.lock()?.project_operation_ticket()?;Ok(MutationLease {session:self.session.clone(),ticket})
    }
    fn check_project_operation(&self,s:&Session,lease:&MutationLease)->Result<(),AppError> {
        if !Arc::ptr_eq(&self.session,&lease.session) {return Err(error(ErrorCode::StaleRequest,"Project operation belongs to another service"));}
        s.check_project_operation(&lease.ticket)
    }
    pub fn project_snapshot(&self,project_id:Option<&str>,lease:&MutationLease)->Result<ProjectSnapshot,AppError> {
        {let s=self.lock()?;self.check_project_operation(&s,lease)?;}
        self.tree_snapshot(project_id,lease)
    }
    pub fn remove_tree_project(&self,lease:&MutationLease,id:&str)->Result<ProjectSnapshot,AppError> {
        self.remove_tree_project_inner(lease,id)
    }
    pub fn list_projects(&self,lease:&MutationLease,project_id:Option<&str>)->Result<ProjectSnapshot,AppError> {
        {let s=self.lock()?;self.check_project_operation(&s,lease)?;}
        service_checkpoint(ServiceStage::BeforeProjectLock);
        self.tree_snapshot(project_id,lease)
    }
    pub fn remove_project(&self,lease:&MutationLease,id:&str)->Result<ProjectSnapshot,AppError> {
        validate_id(id,128).map_err(|c|error(c,"Invalid project identifier"))?;{let s=self.lock()?;self.check_project_operation(&s,lease)?;}
        service_checkpoint(ServiceStage::BeforeProjectLock);
        self.remove_tree_project_inner(lease,id)
    }
    pub fn reorder_projects(&self,lease:&MutationLease,project_id:Option<&str>,order:&[String])->Result<ProjectSnapshot,AppError> {
        {let s=self.lock()?;self.check_project_operation(&s,lease)?;}
        service_checkpoint(ServiceStage::BeforeProjectLock);
        self.reorder_tree_projects_inner(lease,project_id,order)
    }
    pub fn update_project_tree_state(&self,lease:&MutationLease,request:&UpdateProjectTreeStateRequest)->Result<ProjectSnapshot,AppError> {
        {let s=self.lock()?;self.check_project_operation(&s,lease)?;}
        self.update_tree_state_inner(lease,request)
    }
    pub fn begin_open(&self,project_id:&str,repository_id:&str)->Result<OpenLease,AppError> {
        self.begin_open_with(project_id,repository_id,None)
    }
    fn begin_open_with(&self,project_id:&str,repository_id:&str,cancel:Option<&CancelToken>)->Result<OpenLease,AppError> {
        validate_id(project_id,128).map_err(|c|error(c,"Invalid project identifier"))?;
        validate_id(repository_id,128).map_err(|c|error(c,"Invalid repository identifier"))?;
        let ticket={let s=self.lock()?;check_read_cancel(cancel)?;s.live()?;s.project_operation_ticket()?};
        // Lookup is a pure read: a rejected/removed/hidden leaf must not revoke
        // an earlier accepted open owner.
        let (project_root,candidate_root,repo)=self.open_tree_binding(&ticket,project_id,repository_id)?;
        let owner={let mut s=self.lock()?;ticket.admit()?;Self::git(&s)?;check_read_cancel(cancel)?;s.begin_open(project_id,repository_id)?};
        Ok(OpenLease {session:self.session.clone(),owner,project_id:project_id.into(),repository_id:repository_id.into(),project_root,candidate_root,repo,consumed:AtomicBool::new(false)})
    }
    /// Canonical project root accepted for registration. Ordinary folders and
    /// non-bare repositories are legal; linked/bare/.git/unverifiable roots are not.
    fn registerable_root(&self,path:&Path,budget:&Budget)->Result<PathBuf,AppError> {
        let (canonical,mut environment)=selection_environment(&self.environment,path)?;
        // A nearest nested marker hides older ancestor markers from
        // selection_environment; merge the full ancestor executable domains
        // before the first discovery spawn so repository PATH entries are
        // skipped, not probed and rejected after classification.
        environment.excluded.extend(executable_domains(&canonical)?);
        let git=discover_git_cancellable(&self.runner,&environment,budget,&ReadCancellation::new())?;
        match classify_project_root(&self.runner,&git,&canonical,budget,&ReadCancellation::new())? {
            RootKind::Folder|RootKind::Repository(_)=>Ok(canonical),
            RootKind::Linked=>Err(error(ErrorCode::InvalidRequest,"链接工作区不能登记为项目")),
            RootKind::Bare=>Err(error(ErrorCode::UnsupportedRepo,"不支持 bare 仓库项目")),
            RootKind::Forbidden=>Err(error(ErrorCode::InvalidRequest,"项目根不能是 .git")),
        }
    }
    pub fn open_project(&self,lease:&OpenLease)->Result<OpenProjectResult,AppError> {
        self.open_project_with(lease,&self.runner,None)
    }
    /// Cancellable explicit open on a job-owned runner. A concurrent project
    /// scan or name read then cannot make this fail with a transient Busy
    /// simply because the shared runner has both slots occupied.
    pub fn open_project_cancellable(&self,lease:&OpenLease,cancel:CancelToken)->Result<OpenProjectResult,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        let result=self.open_project_with(lease,&reads,Some(&cancel));
        reads.shutdown();
        result
    }
    fn open_project_with(&self,lease:&OpenLease,reads:&Runner,cancel:Option<&CancelToken>)->Result<OpenProjectResult,AppError> {
        if !Arc::ptr_eq(&self.session,&lease.session)||lease.consumed.swap(true,Ordering::SeqCst) {return Err(error(ErrorCode::StaleRequest,"Open lease is stale or already consumed"));}
        let result=self.read_project_open(lease,reads,cancel).and_then(|(git,repo)|self.bind_project_open(lease,git,repo,cancel));
        match self.session.lock() {Ok(mut s)=>s.release_open(&lease.owner),Err(p)=>p.into_inner().release_open(&lease.owner)}
        if let Ok(opened)=&result {self.restart_watcher(&opened.repo.repo_id);}
        result
    }
    /// Worker phase: admission and repo validation use the caller's one token.
    pub fn prepare_project_open(&self,project_id:&str,repository_id:&str,cancel:CancelToken)->Result<PreparedProjectOpen,AppError> {
        #[cfg(feature = "test-support")]
        {
            let hook=self.tree.before_open.lock().unwrap().take();
            if let Some(hook)=hook {hook();}
        }
        let lease=self.begin_open_with(project_id,repository_id,Some(&cancel))?;
        self.prepare_open(lease,cancel)
    }
    /// Resolve only a prior registry open revoked by metadata validation. A
    /// current binding needs no reopen; a newer explicit selection takes priority.
    pub fn prepare_project_reopen(&self,repo_id:&str,cancel:CancelToken)->Result<Option<PreparedProjectOpen>,AppError> {
        let (binding,stamp,ticket)={
            let s=self.lock()?;
            check_read_cancel(Some(&cancel))?;
            s.live()?;
            if s.repo_binding(repo_id).is_ok() {return Ok(None);}
            let stamp=s.reopen_stamp()?;
            let binding=s.registry_binding.clone().filter(|b|b.repo_id==repo_id)
                .ok_or_else(||error(ErrorCode::StaleSession,"The repository selection is no longer registered for refresh; select it again"))?;
            (binding,stamp,s.project_operation_ticket()?)
        };
        let RegistryBinding {project_id,repository_id,repo,..}=binding;
        let (project_root,candidate_root,cached)=self.open_tree_binding(&ticket,&project_id,&repository_id)?;
        if cached.root!=repo.root||cached.git_dir!=repo.git_dir||cached.common_dir!=repo.common_dir||cached.format!=repo.format||cached.identity()!=repo.identity() {
            return Err(error(ErrorCode::RepositoryChanged,"Registered repository identity changed; select it again"));
        }
        let owner={
            let mut s=self.lock()?;
            check_read_cancel(Some(&cancel))?;
            ticket.admit()?;
            if s.reopen_stamp()?!=stamp {return Err(error(ErrorCode::StaleRequest,"A repository selection superseded refresh"));}
            s.begin_open(&project_id,&repository_id)?
        };
        let lease=OpenLease {session:self.session.clone(),owner,project_id,repository_id,project_root,candidate_root,repo,consumed:AtomicBool::new(false)};
        self.prepare_open(lease,cancel).map(Some)
    }
    fn prepare_open(&self,lease:OpenLease,cancel:CancelToken)->Result<PreparedProjectOpen,AppError> {
        let reads=Runner::for_cancellable_read(cancel.clone());
        // Reads synchronously reap their children. Shutting down this runner
        // would also cancel the caller's token before foreground publication.
        let (git,repo)=self.read_project_open(&lease,&reads,Some(&cancel))?;
        Ok(PreparedProjectOpen {lease,git,repo,cancel})
    }
    /// Commit the accepted candidate alongside the caller's UI publication.
    /// Only touches in-memory authority. Start the watcher separately on a worker.
    pub fn publish_project_open(&self,open:PreparedProjectOpen)->Result<OpenProjectResult,AppError> {
        self.bind_project_open(&open.lease,open.git,open.repo,Some(&open.cancel))
    }
    fn read_project_open(&self,lease:&OpenLease,reads:&Runner,cancel:Option<&CancelToken>)->Result<(GitExec,Repo),AppError> {
            // Entry lease and presence check happen before any open Git spawn.
            {let s=self.lock()?;check_read_cancel(cancel)?;s.check_open(&lease.owner)?;Self::git(&s)?;}
            let budget=Budget::rpc();
            // Capture every discovery/classification result before the final
            // owner/page/terminal gate; only the gate may reorder an error.
            let work=(|| -> Result<(GitExec,Repo),AppError> {
                let (_parent,candidate_canonical,environment)=self.open_discovery_environment(&lease.project_root,&lease.candidate_root)?;
                if candidate_canonical.as_os_str().as_bytes()!=lease.repo.root.as_os_str().as_bytes() {
                    return Err(error(ErrorCode::RepositoryChanged,"Registered repository root changed"));
                }
                // Fresh discovery in the parent/candidate/ancestor domains: never
                // query the cached Session executable first and then reject it.
                let read_cancel=cancel.cloned().map(ReadCancellation::from).unwrap_or_else(ReadCancellation::new);
                let git=discover_git_cancellable(reads,&environment,&budget,&read_cancel)?;
                revalidate_repo(reads,&git,&lease.repo,&budget)?;
                let classified=classify_project_root(reads,&git,&candidate_canonical,&budget,&read_cancel)?;
                let repo=match classified {
                    RootKind::Repository(repo) if repo.root==lease.repo.root&&repo.git_dir==lease.repo.git_dir&&repo.common_dir==lease.repo.common_dir&&repo.format==lease.repo.format&&repo.identity()==lease.repo.identity()=>repo,
                    _=>return Err(error(ErrorCode::RepositoryChanged,"Registered repository identity changed")),
                };
                Ok((git,repo))
            })();
            service_checkpoint(ServiceStage::Selected);
            let s=self.lock()?;
            check_read_cancel(cancel)?;
            s.check_open(&lease.owner)?;
            work
    }
    fn bind_project_open(&self,lease:&OpenLease,git:GitExec,repo:Repo,cancel:Option<&CancelToken>)->Result<OpenProjectResult,AppError> {
            if !Arc::ptr_eq(&self.session,&lease.session) {return Err(error(ErrorCode::StaleRequest,"Open lease belongs to another service"));}
            let repo_key=RepoKey::new(&repo_key(&repo.root)).map_err(|_|error(ErrorCode::RepositoryChanged,"Repository key changed"))?;
            let mut s=self.lock()?;
            s.check_open(&lease.owner)?;
            check_read_cancel(cancel)?;
            let info=s.set_repo(repo.clone())?;s.git=Some(git);
            s.registry_binding=Some(RegistryBinding {repo_id:info.repo_id.clone(),project_id:lease.project_id.clone(),repository_id:lease.repository_id.clone(),repo});
            self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);
            Ok(OpenProjectResult {project_id:lease.project_id.clone(),repository_id:lease.repository_id.clone(),repo_key,repo:info})
    }
    fn git(s:&Session)->Result<GitExec,AppError> {s.live()?;s.git.clone().ok_or_else(||error(ErrorCode::GitUnavailable,"Bootstrap has not discovered a usable Git"))}
    /// The currently published Git executable, if bootstrap has discovered one.
    pub fn current_git(&self)->Option<GitExec> {self.lock().ok().and_then(|s|s.git.clone())}
    pub fn arrive_drop(&self,total:usize)->Result<DropAdmission,AppError> {
        let budget=Budget::rpc();self.lock()?.arrive_drop(self.session.clone(),total,budget)
    }
    pub fn process_drop(&self,lease:DropLease,paths:Vec<PathBuf>)->Result<Option<u64>,AppError> {
        if !Arc::ptr_eq(&self.session,&lease.responsibility.session)||paths.len() as u64!=lease.total {return Err(error(ErrorCode::InvalidRequest,"Drop lease or path count does not match"));}
        self.ensure_ready(&lease.ticket)?;
        let mut summary=TreeDropSummary {drop_id:lease.drop_id,revision:0,added:0,existing:0,rejected:lease.total,expanded_project_ids:Vec::new()};
        for path in paths.into_iter().take(crate::types::project_tree::DROP_EXPANSIONS) {
            if lease.budget.remaining().is_err()||self.lock()?.check_drop(&lease).is_err() {break;}
            let registration=self.registerable_root(&path,&lease.budget);
            service_checkpoint(ServiceStage::DropSelected);
            #[cfg(debug_assertions)]
            project_tree::test_support::checkpoint(project_tree::test_support::Stage::DropSelected);
            let root=match registration {Ok(root)=>root,Err(_)=>continue};
            if self.lock()?.check_drop(&lease).is_err() {break;}
            let outcome=self.register_project(root,&lease.ticket,Some(&lease.budget));
            match outcome {
                Ok((project,added))=>{
                    if added {summary.added+=1;}else {summary.existing+=1;}
                    summary.rejected-=1;
                    if !summary.expanded_project_ids.contains(&project) {summary.expanded_project_ids.push(project);}
                }
                Err(failure)=>{
                    if failure.committed {summary.added+=1;summary.rejected-=1;}
                    if failure.error.code==ErrorCode::StaleSession {return Err(failure.error);}
                    // An expired shared budget at the real admission point is the
                    // stop reason; it must not add this item or a later one.
                    if matches!(failure.error.code,ErrorCode::Timeout|ErrorCode::StorageFailed|ErrorCode::OutputLimit) {break;}
                }
            }
        }
        #[cfg(test)] DROP_SUMMARY_HOOK.with(|h|if let Some(h)=h.borrow_mut().as_mut() {h(&summary);});
        let revision=self.record_drop(summary,&lease.publish)?;
        self.drain_drop_rejections(&lease.responsibility,revision)
    }
    pub fn publish_drop_rejections(&self,lease:DropPublishLease)->Result<Option<u64>,AppError> {
        if !Arc::ptr_eq(&self.session,&lease.session) {return Err(error(ErrorCode::StaleRequest,"Drop publisher belongs to another service"));}
        self.drain_drop_rejections(&lease,None)
    }
    fn drain_drop_rejections(&self,lease:&DropPublishLease,mut revision:Option<u64>)->Result<Option<u64>,AppError> {
        loop {
            service_checkpoint(ServiceStage::DropDraining);
            let pending=self.lock()?.drain_drop(lease.owner)?;
            let Some(pending)=pending else {service_checkpoint(ServiceStage::DropReleased);return Ok(revision);};
            if let Some(published)=self.record_drop(pending.summary,&pending.publish)? {revision=Some(published);}
        }
    }
    pub fn bootstrap(&self)->Result<Bootstrap,AppError> {
        let owner=match self.lock() {
            Ok(mut s)=>{
                let begun=s.begin_bootstrap();
                let unbound=!s.has_repo();
                if unbound {self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);}
                match begun {
                    Ok(owner)=>owner,
                    Err(e)=>{drop(s);if unbound {self.stop_watcher_if_unbound();}return Err(e);}
                }
            }
            Err(e)=>{self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);self.stop_watcher_if_unbound();return Err(e);}
        };
        self.stop_watcher_if_unbound();
        let budget=Budget::rpc();let result=discover_git(&self.runner,&self.environment,&budget);
        self.lock()?.finish_bootstrap(owner,result)
    }
    pub fn begin_picker(&self)->Result<PickerLease,AppError> {
        let (owner,ticket)={let mut s=self.lock()?;let owner=s.begin_picker()?;let ticket=s.picker_store_ticket(owner)?;(owner,ticket)};
        Ok(PickerLease {session:self.session.clone(),owner,ticket,consumed:AtomicBool::new(false)})
    }
    fn consume(&self,lease:&PickerLease)->Result<(),AppError> {
        if !Arc::ptr_eq(&self.session,&lease.session) {return Err(error(ErrorCode::StaleRequest,"Picker belongs to another service"));}
        if lease.consumed.compare_exchange(false,true,Ordering::SeqCst,Ordering::SeqCst).is_err() {return Err(error(ErrorCode::StaleRequest,"Picker callback was already consumed"));}Ok(())
    }
    pub fn add_selected(&self,lease:&PickerLease,path:&Path)->Result<AddProjectResult,AppError> {
        self.add_selected_completion(lease,path,||{})
    }
    fn add_selected_completion(&self,lease:&PickerLease,path:&Path,completed:impl FnOnce())->Result<AddProjectResult,AppError> {
        self.consume(lease)?;
        let result=(|| {
            {let s=self.lock()?;s.check_picker(lease.owner)?;Self::git(&s)?;if s.action_running() {return Err(error(ErrorCode::Busy,"已有写操作正在进行"));}}
            let mutation=self.begin_project_operation()?;
            let root={let budget=Budget::rpc();self.registerable_root(path,&budget)};
            completed();
            service_checkpoint(ServiceStage::Selected);
            // Capture classification, registration and snapshot before the final
            // owner gate so a late failure cannot bypass the accepted owner.
            let outcome=(|| {
                let registration=root.map_err(|error|project_tree::RegisterFailure {error,committed:false})
                    .and_then(|root| self.register_project(root,&lease.ticket,None));
                let (project_id,added)=match registration {Ok(value)=>value,Err(failure)=>return Err(failure.error)};
                let snapshot=self.tree_snapshot(Some(&project_id),&mutation)?;
                Ok((project_id,added,snapshot))
            })();
            let gate=self.lock().and_then(|s|s.check_picker(lease.owner));
            if let Err(error)=gate {return Err(error);}
            let (project_id,added,snapshot)=outcome?;
            Ok(AddProjectResult::Added {project_id,existing:!added,snapshot})
        })();
        // Callback owns the selection processing until it ends, including errors.
        match self.session.lock() {Ok(mut s)=>s.release_picker(lease.owner),Err(p)=>p.into_inner().release_picker(lease.owner)}
        result
    }
    /// Worker half of `add_project`: show the installed picker, then finish the
    /// lease with the selection or the cancel. A picker failure returns before
    /// consuming the lease, whose drop releases the picker slot.
    pub fn pick_and_add(&self,lease:&PickerLease)->Result<AddProjectResult,AppError> {
        let picker=self.folder_picker.lock().unwrap_or_else(|p|p.into_inner()).clone()
            .ok_or_else(||AppError::new("",ErrorCode::GitFailed,"The native folder picker did not start",true))?;
        match picker.pick_folder()? {
            Some(path)=>self.add_selected(lease,&path),
            None=>self.cancel_picker(lease),
        }
    }
    pub fn cancel_picker(&self,lease:&PickerLease)->Result<AddProjectResult,AppError> {
        self.consume(lease)?;
        let result=self.lock().and_then(|s|s.check_picker(lease.owner)).map(|()|AddProjectResult::Cancelled {});
        match self.session.lock() {Ok(mut s)=>s.release_picker(lease.owner),Err(p)=>p.into_inner().release_picker(lease.owner)}
        result
    }
    fn revalidate(&self,git:&GitExec,repo:&Repo,epoch:u64,budget:&Budget,revoked:&mut bool)->Result<(),AppError> {
        self.revalidate_with(&self.runner,git,repo,epoch,budget,revoked,None)
    }
    /// The same metadata authority for one job-owned read runner. Cancellation
    /// only closes that runner's children; the shared runner and other jobs are
    /// untouched.
    fn revalidate_with(&self,reads:&Runner,git:&GitExec,repo:&Repo,epoch:u64,budget:&Budget,revoked:&mut bool,cancel:Option<&CancelToken>)->Result<(),AppError> {
        match revalidate_repo(reads,git,repo,budget) {
            Ok(())=>Ok(()),
            Err(e)=>{
                let mut s=self.lock()?;
                check_read_cancel(cancel)?;
                s.live()?;
                if s.epoch!=epoch {return Err(error(ErrorCode::StaleRequest,"Repository validation belongs to an old operation"));}
                if metadata_validation_failure(&e) {
                    self.revoke_locked(&mut s);
                    *revoked=true;
                    let live=s.live();
                    drop(s);
                    self.stop_watcher_if_unbound();
                    live?;
                }
                Err(e)
            }
        }
    }
    /// Immutable native ref identities captured by one retained graph query.
    /// This is the narrow bridge from a displayed ref id to exact raw ref
    /// bytes; it never reads live refs.
    pub fn retained_native_refs(&self,repo_id:&str,query_id:&str)->Result<Vec<NativeRef>,AppError> {
        let s=self.lock()?;
        s.repo_binding(repo_id)?;
        validate_id(query_id,128).map_err(|code|error(code,"Invalid query identifier"))?;
        let q=s.graph.query.as_ref().filter(|query|query.result.query_id==query_id)
            .ok_or_else(||error(ErrorCode::StaleSession,"Query identifier is no longer active"))?;
        Ok(q.refs.snapshot.refs.clone())
    }
    pub fn history(&self,request:LoadHistoryRequest)->Result<HistoryResult,AppError> {
        let request_id=history_ids(&request).0.to_owned();
        attach((|| {
            let (lease,git,work)={let mut s=self.lock()?;let git=Self::git(&s)?;let lease=s.begin_history(&request)?;let work=s.history_work(&lease)?;(lease,git,work)};
            let (repo,frozen,roots,filter_raw,show_remote)=work;let budget=Budget::rpc();
            let mut metadata_revoked=false;
            let result:Result<HistoryCandidate,AppError>=(|| {
                self.revalidate(&git,&repo,lease.epoch,&budget,&mut metadata_revoked)?;
                let snapshot=match frozen {Some(snapshot)=>snapshot,None=>read_refs(&self.runner,&git,&repo,&budget)?};
                let effective=filter_raw.as_deref().filter(|raw|snapshot.refs.iter().any(|r|r.raw_name==*raw&&(r.kind!=RefType::Remote||show_remote)));
                let roots=match roots {Some(roots)=>roots,None=>history_roots(&snapshot,effective,show_remote)?};
                let page=read_history(&self.runner,&git,&repo,&roots,lease.requested_count,&budget)?;
                Ok(HistoryCandidate {snapshot,page,filter_raw,show_remote})
            })();
            let mut s=self.lock()?;
            // Metadata invalidation revoked the lease; preserve that RPC's diagnostic.
            if s.epoch!=lease.epoch {s.live()?;if own_metadata_revocation(&s,lease.epoch,metadata_revoked) {if let Err(e)=result {return Err(e);}}return Err(error(ErrorCode::StaleRequest,"History operation is stale"));}
            s.finish_history(lease,result)
        })(),&request_id)
    }
    pub fn details(&self,request:DetailsRequest)->Result<DetailsResult,AppError> {
        attach((|| {
            let (lease,git,repo)={let mut s=self.lock()?;let git=Self::git(&s)?;let lease=s.begin_details(&request)?;let repo=s.repo_binding(&request.repo_id)?;(lease,git,repo)};
            let budget=Budget::rpc();let mut metadata_revoked=false;
            let result=self.revalidate(&git,&repo,lease.epoch,&budget,&mut metadata_revoked).and_then(|()|read_details(&self.runner,&git,&repo,&request.commit_oid,&budget));
            let mut s=self.lock()?;
            if s.epoch!=lease.epoch {s.live()?;if own_metadata_revocation(&s,lease.epoch,metadata_revoked) {if let Err(e)=result {return Err(e);}}return Err(error(ErrorCode::StaleRequest,"Details operation is stale"));}
            s.finish_details(lease,result)
        })(),&request.request_id)
    }
    pub fn diff(&self,request:DiffRequest)->Result<DiffResult,AppError> {
        attach((|| {
            let (git,repo,comparison,change,stamp)={let s=self.lock()?;let git=Self::git(&s)?;let (repo,comparison,change)=s.diff_binding(&request)?;(git,repo,comparison,change,s.diff_stamp())};
            let budget=Budget::rpc();self.revalidate(&git,&repo,stamp.0,&budget,&mut false)?;
            let (result,invalid_metadata)=read_file_diff_origin(&self.runner,&git,&repo,&comparison,&change,&budget);
            self.finish_diff(stamp,result,invalid_metadata)
        })(),&request.request_id)
    }
    fn finish_diff(&self,stamp:(u64,u64,u64),result:Result<DiffResult,AppError>,invalid_metadata:bool)->Result<DiffResult,AppError> {
        let mut s=self.lock()?;s.live()?;
        if s.epoch!=stamp.0 {return Err(error(ErrorCode::StaleRequest,"Diff operation is stale"));}
        // Only the pure layer's actual pre/post validation sets this origin tag;
        // patch failures and ref snapshot races cannot revoke metadata authority.
        if invalid_metadata&&result.is_err() {
            self.revoke_locked(&mut s);
            let live=s.live();
            drop(s);
            self.stop_watcher_if_unbound();
            live?;
            return result;
        }
        s.check_diff(stamp)?;result
    }
    pub fn invalidate(&self) {
        {
            let mut s=self.session.lock().unwrap_or_else(|p|p.into_inner());
            s.registry_binding=None;
            self.revoke_locked(&mut s);
        }
        service_checkpoint(ServiceStage::Revoked);
        self.invalidate_project_scans();
        self.stop_watcher_if_unbound();
    }
    pub fn shutdown(&self) {
        let avatars=self.avatars.lock().unwrap_or_else(|p|p.into_inner()).take();
        if let Some(avatars)=avatars {avatars.shutdown();}
        // Close the credential broker first: a pending helper then exits and
        // lets its Git process fail before the process executors are shut down.
        if let Some(broker)=self.askpass.lock().unwrap_or_else(|p|p.into_inner()).take() {broker.shutdown();}
        match self.session.lock() {
            Ok(mut s)=>{s.close();self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);},
            Err(p)=>{let mut s=p.into_inner();s.close();self.watch.lock().unwrap_or_else(|p|p.into_inner()).activate(None);}
        }
        self.invalidate_project_scans();
        self.stop_watcher();
        self.runner.shutdown();
        self.action_reads.shutdown();
        self.ops.shutdown();
    }
}

#[derive(Clone,Copy,PartialEq,Eq)]
enum ServiceStage {BeforeProjectLock,Selected,DropSelected,DropDraining,DropReleased,ChangeDiffPostRead,ProcessEnvironment,RepoStateResolved,Revoked,ArchiveRenamed,RepoNamesBeforeStore,RepoNamesAfterStore}
#[cfg(test)]
thread_local! {static SERVICE_HOOK:std::cell::RefCell<Option<Box<dyn FnMut(ServiceStage)>>>=std::cell::RefCell::new(None);}
fn service_checkpoint(stage:ServiceStage) {#[cfg(test)] SERVICE_HOOK.with(|h| {if let Some(h)=h.borrow_mut().as_mut() {h(stage);}});let _=stage;}
#[cfg(test)] struct TestServiceHook;
#[cfg(test)] impl TestServiceHook {fn install(h:impl FnMut(ServiceStage)+'static)->Self {SERVICE_HOOK.with(|s| *s.borrow_mut()=Some(Box::new(h)));Self}}
#[cfg(test)] impl Drop for TestServiceHook {fn drop(&mut self) {SERVICE_HOOK.with(|s| *s.borrow_mut()=None);}}
#[cfg(test)] thread_local! {static DROP_SUMMARY_HOOK:std::cell::RefCell<Option<Box<dyn FnMut(&TreeDropSummary)>>>=std::cell::RefCell::new(None);}
#[cfg(test)] struct TestDropSummaryHook;
#[cfg(test)] impl TestDropSummaryHook {fn install(h:impl FnMut(&TreeDropSummary)+'static)->Self {DROP_SUMMARY_HOOK.with(|s|*s.borrow_mut()=Some(Box::new(h)));Self}}
#[cfg(test)] impl Drop for TestDropSummaryHook {fn drop(&mut self) {DROP_SUMMARY_HOOK.with(|s|*s.borrow_mut()=None);}}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{session::CAPACITY,test_common::{TestRepo,TestService,graph_options,add_and_scan,add_and_open,root_leaf}};
    use std::ffi::OsString;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    fn env()->DiscoveryEnv {DiscoveryEnv{path:std::env::var_os("PATH"),excluded:vec![]}}
    fn fixture()->(TestRepo,TestService,RepoInfo) {
        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
        let s=TestService::new(Runner::new(),env());s.lock().unwrap().seed_test_ids(0);s.bootstrap().unwrap();
        let info=add_and_open(&s,&t.root).unwrap();(t,s,info)
    }
    fn initial(info:&RepoInfo)->LoadHistoryRequest {LoadHistoryRequest::Initial{request_id:"realRequest".into(),repo_id:info.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}}
    #[test]
    fn t5_cancelled_open_cannot_replace_active_binding() {
        let (_t,s,info)=fixture();
        let other=TestRepo::new(ObjectFormat::Sha1);
        let (snapshot,project)=add_and_scan(&s,&other.root).unwrap();
        let lease=s.begin_open(&project,&root_leaf(&snapshot)).unwrap();
        let cancel=crate::exec::CancelToken::new();
        let signal=cancel.clone();
        let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::Selected {signal.cancel();});
        assert_eq!(s.open_project_cancellable(&lease,cancel).unwrap_err().code,ErrorCode::Cancelled);
        assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_ok());
    }
    #[test]
    fn t5_late_open_without_lease_cannot_displace_candidate_and_shutdown_revokes_pending_open() {
        let (_t,s,info)=fixture();
        let other=TestRepo::new(ObjectFormat::Sha1);
        let (snapshot,project)=add_and_scan(&s,&other.root).unwrap();
        let leaf=root_leaf(&snapshot);
        let candidate=s.prepare_project_open(&project,&leaf,CancelToken::new()).unwrap();
        let late=CancelToken::new();late.cancel();
        assert_eq!(s.prepare_project_open(&project,&leaf,late).err().unwrap().code,ErrorCode::Cancelled);
        assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_ok(),"prepared, not delivered");
        let opened=s.publish_project_open(candidate).unwrap();
        let pending=s.prepare_project_open(&project,&leaf,CancelToken::new()).unwrap();
        s.shutdown();
        assert!(s.publish_project_open(pending).is_err());
        assert!(s.lock().unwrap().repo_binding(&opened.repo.repo_id).is_err());
    }
    #[test]
    fn t5_late_cancelled_reads_preserve_newer_details() {
        let (_t,s,info)=fixture();
        let load=LoadGraphRequest::Load{request_id:"graph".into(),repo_id:info.repo_id.clone(),selection:GraphSelection::All,options:graph_options(),count:10};
        let graph=s.load_graph(load.clone()).unwrap();
        let details=ChangeDetailsRequest{request_id:"details".into(),repo_id:info.repo_id.clone(),query_id:graph.query_id.clone(),target:ChangeTarget::Commit{oid:graph.commits[0].hash.clone()}};
        let published=s.get_change_details(details.clone()).unwrap();
        let cancel=crate::exec::CancelToken::new();cancel.cancel();
        assert_eq!(s.load_graph_cancellable(load,cancel.clone()).unwrap_err().code,ErrorCode::Cancelled);
        assert_eq!(s.get_change_details_cancellable(details,cancel).unwrap_err().code,ErrorCode::Cancelled);
        let request=ChangeDiffRequest{request_id:"diff".into(),repo_id:info.repo_id,query_id:graph.query_id,details_id:published.details_id,file_id:published.files[0].file_id.clone()};
        s.get_change_diff(request).unwrap();
    }
    #[test]
    fn action_prechecks_use_the_dedicated_runner_not_history_slots() {
        let (_t,s,info)=fixture();
        let home=TestRepo::empty();
        let global=home.root.join("gitconfig");
        std::fs::write(&global,b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
        s.set_user_env(UserEnv::for_test(&home.root,&global,&crate::test_common::git_binary()));
        let h=s.history(initial(&info)).unwrap();
        let main=h.refs.iter().find(|r|r.name=="master").expect("fixture branch").ref_id.clone();
        // Hold both history read slots open until the release file appears, so
        // the action really runs while the main runner is saturated.
        let release=home.root.join("release-reads");
        let script=format!("while [ ! -e '{}' ] && [ -d '{}' ]; do /bin/sleep 0.02; done",release.display(),home.root.display());
        let mut workers=Vec::new();
        for _ in 0..2 {
            let runner=s.runner.clone();let script=script.clone();
            workers.push(std::thread::spawn(move||{
                let policy=crate::git::ProcessPolicy {timeout:std::time::Duration::from_secs(20),stdout_cap:1024,stderr_cap:1024};
                let _=runner.run(std::path::Path::new("/bin/sh"),std::path::Path::new("/"),&[OsString::from("-c"),OsString::from(script)],b"",policy,&Budget::with_duration(std::time::Duration::from_secs(30)));
            }));
        }
        let deadline=std::time::Instant::now()+std::time::Duration::from_secs(5);
        while s.runner.test_spawn_attempts()<2 {assert!(std::time::Instant::now()<deadline);std::thread::sleep(std::time::Duration::from_millis(10));}
        let result=s.run_action(RunActionRequest {request_id:"act".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),
            action:Action::CheckoutBranch {ref_id:main,pull_afterwards:None}}).unwrap();
        assert_eq!(result.status,ActionStatus::Succeeded);
        std::fs::write(&release,b"go").unwrap();
        for w in workers {w.join().unwrap();}
    }
    #[test]
    fn late_invalidate_cleanup_cannot_stop_new_watcher() {
        use crate::notice::Notice;
        use std::sync::mpsc::channel;
        fn receive(rx:&std::sync::mpsc::Receiver<Notice>,seen:&mut u64,what:&str)->u64 {
            match rx.recv_timeout(std::time::Duration::from_secs(5)) {
                Ok(Notice::RepoChanged { revision, .. })=>{assert!(revision>*seen,"{what}: revision {revision} must exceed {seen}");*seen=revision;revision},
                Ok(Notice::PromptPending(_))=>panic!("{what}: unexpected prompt notice"),
                Ok(Notice::AvatarsReady(_))=>panic!("{what}: unexpected avatar notice"),
                Err(error)=>panic!("{what}: no notification within 5 s: {error:?}"),
            }
        }
        let a=TestRepo::new(ObjectFormat::Sha1);a.write(b"a",b"one\n");a.commit("one");
        let b=TestRepo::new(ObjectFormat::Sha1);b.write(b"b",b"one\n");b.commit("one");
        let s=Arc::new(TestService::new(Runner::new(),env()));s.bootstrap().unwrap();
        let (tx,rx)=channel();s.set_notifier(Arc::new(move|notice|{let _=tx.send(notice);}));
        let (a_snapshot,a_project)=add_and_scan(&s,&a.root).unwrap();
        let _=a_project;
        let (b_snapshot,b_project)=add_and_scan(&s,&b.root).unwrap();
        let a_leaf=root_leaf(&a_snapshot);let b_leaf=root_leaf(&b_snapshot);
        s.invalidate();
        let lease=s.begin_open(&a_project,&a_leaf).unwrap();s.open_project(&lease).unwrap();
        a.write(b"before-late-cleanup",b"changed\n");
        let mut seen=0;receive(&rx,&mut seen,"A watcher");
        let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
        let worker={let s=s.clone();let r=ready.clone();let e=end.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::Revoked {r.wait();e.wait();});
            s.invalidate();
        })};
        ready.wait();
        assert!(s.list_projects().unwrap().list.active_repo_id.is_none());
        let lease=s.begin_open(&b_project,&b_leaf).unwrap();
        let opened=s.open_project(&lease).unwrap();
        b.write(b"while-old-cleanup-paused",b"changed\n");
        receive(&rx,&mut seen,"B watcher before old cleanup");
        end.wait();worker.join().unwrap();
        assert_eq!(s.list_projects().unwrap().list.active_repo_id,Some(opened.repo.repo_id));
        while let Ok(Notice::RepoChanged { revision, .. })=rx.try_recv() {assert!(revision>seen,"drained revision must be monotonic");seen=revision;}
        b.write(b"after-late-cleanup",b"changed\n");
        receive(&rx,&mut seen,"B watcher after old cleanup");
        s.shutdown();
    }
    #[test]
    fn selection_never_executes_cached_repo_git_even_from_subdirectory() {
        for subdir in [false,true] {
            let (t,s,_info)=fixture();let h=s.history(initial(&_info)).unwrap();
            t.write(b"sub/keep",b"owned");
            let marker=t.root.join("unsafe-executed");
            let fake=t.executable(b"bin/git",format!("#!/bin/sh\n: > '{}'\nexec '{}' \"$@\"\n",marker.display(),crate::test_common::git_binary().display()).as_bytes());
            s.lock().unwrap().git=Some(GitExec{path:fake,version:"2.47.1".into()});
            let lease=s.begin_picker().unwrap();let path=if subdir {t.root.join("sub")}else {t.root.clone()};
            let added=s.add_selected(&lease,&path).unwrap();
            let AddProjectResult::Added { project_id,.. }=added else { panic!("added") };
            assert!(!marker.exists(),"unsafe cached Git executed during selection");
            let snapshot=s.list_projects().unwrap();
            assert!(snapshot.list.projects.iter().any(|project| project.project_id==project_id));
            // Selection never opens: the previously active repository is unchanged
            // and no repository materializes from the added parent.
            assert_eq!(snapshot.list.active_repo_id.as_deref(),Some(_info.repo_id.as_str()),"selection must not open a repository");
            assert!(!marker.exists(),"unsafe Git adopted for selection");
            assert!(s.lock().unwrap().repo_binding(&_info.repo_id).is_ok());
            assert!(!h.query_id.is_empty());
        }
    }
    #[test]
    fn parent_marker_excludes_path_probe_and_failed_discovery_keeps_cache() {
        for subdir in [false,true] {
            let (t,mut s,info)=fixture();t.write(b"sub/keep",b"owned");let marker=t.root.join("unsafe-probe");
            let fake=t.executable(b"bin/git",format!("#!/bin/sh\n: > '{}'\nprintf 'git version 2.47.1\\n'\n",marker.display()).as_bytes());
            s.environment=DiscoveryEnv{path:Some(t.root.join("bin").into_os_string()),excluded:vec!["/opt/homebrew".into(),"/usr".into()]};
            s.lock().unwrap().git=Some(GitExec{path:fake.clone(),version:"fixture".into()});
            let lease=s.begin_picker().unwrap();let path=if subdir {t.root.join("sub")}else {t.root.clone()};
            assert_eq!(s.add_selected(&lease,&path).unwrap_err().code,ErrorCode::GitMissing);
            assert!(!marker.exists(),"repo-contained PATH candidate was probed");
            let ss=s.lock().unwrap();assert!(ss.repo_binding(&info.repo_id).is_ok());assert_eq!(ss.git.as_ref().unwrap().path,fake);
        }
    }
    fn work(s:&Service,total:usize)->DropLease {match s.arrive_drop(total).unwrap() {DropAdmission::Work(l)=>l,_=>panic!("expected Work")}}
    fn dropped(s:&TestService,paths:Vec<PathBuf>)->TreeDropSummary {
        let total=paths.len();match s.arrive_drop(total).unwrap() {
            DropAdmission::Work(l)=>{s.process_drop(l,paths).unwrap();},
            DropAdmission::Publish(l)=>{s.publish_drop_rejections(l).unwrap();},
            DropAdmission::SummaryQueued=>panic!("unexpected busy"),
        }
        s.list_projects().unwrap().list.last_drop.unwrap()
    }
    #[test]
    fn drop_registers_expands_without_auto_open() {
        let s=TestService::new(Runner::new(),env());s.bootstrap().unwrap();
        let t=TestRepo::new(ObjectFormat::Sha1);
        let one=dropped(&s,vec![t.root.clone()]);
        assert_eq!((one.added,one.existing,one.rejected),(1,0,0));
        assert_eq!(one.expanded_project_ids.len(),1);
        let list=s.list_projects().unwrap().list;
        assert_eq!(list.projects.len(),1);
        assert!(list.projects[0].expanded);
        assert_eq!(list.active_repo_id,None);
        assert!(!s.lock().unwrap().has_repo(),"Drop must never set the active repository");
        let summary=list.last_drop.unwrap();
        assert_eq!(summary.drop_id,one.drop_id);assert_eq!(summary.revision,one.revision);
    }
    #[test]
    fn drop_counts_canonical_paths_and_limits() {
        let s=TestService::new(Runner::new(),env());s.bootstrap().unwrap();
        let zero=dropped(&s,vec![]);assert_eq!((zero.added,zero.existing,zero.rejected,zero.expanded_project_ids.len()),(0,0,0,0));
        let t=TestRepo::new(ObjectFormat::Sha1);
        let one=dropped(&s,vec![t.root.clone()]);assert_eq!((one.added,one.existing,one.rejected),(1,0,0));
        let duplicate=dropped(&s,vec![t.root.clone(),t.root.clone()]);assert_eq!((duplicate.added,duplicate.existing,duplicate.rejected),(0,2,0));
        let folder=TestRepo::empty();folder.write(b"file",b"plain");
        let ordinary=dropped(&s,vec![folder.root.clone()]);assert_eq!((ordinary.added,ordinary.existing,ordinary.rejected),(1,0,0));
        let bare=TestRepo::empty();bare.git(&["init","--bare"]);
        let bad=dropped(&s,vec![bare.root.clone()]);assert_eq!((bad.added,bad.existing,bad.rejected,bad.expanded_project_ids.len()),(0,0,1,0));
        let twenty=dropped(&s,vec![t.root.clone();21]);assert_eq!((twenty.added,twenty.existing,twenty.rejected),(0,20,1));assert!(twenty.expanded_project_ids.len()<=20);
        let mut truncated=vec![folder.root.join("file");20];truncated.push(t.root.clone());let last=dropped(&s,truncated);assert_eq!((last.added,last.existing,last.rejected),(0,0,21));
    }
    #[test]
    fn drop_latest_busy_owner() {
        let s=Arc::new(TestService::new(Runner::new(),env()));s.bootstrap().unwrap();let t=TestRepo::new(ObjectFormat::Sha1);
        let lease=work(&s,1);let a_id=lease.drop_id;let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
        let worker={let s=s.clone();let r=ready.clone();let e=end.clone();let root=t.root.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::DropSelected {r.wait();e.wait();});s.process_drop(lease,vec![root])
        })};
        ready.wait();for n in [2,3] {assert!(matches!(s.arrive_drop(n).unwrap(),DropAdmission::SummaryQueued));}
        end.wait();worker.join().unwrap().unwrap();
        let list=s.list_projects().unwrap().list;assert_eq!(list.projects.len(),1);let summary=list.last_drop.unwrap();assert!(summary.drop_id>a_id);
        assert_eq!((summary.added,summary.existing,summary.rejected),(0,0,3));assert!(s.lock().unwrap().drop_owner.is_none());
    }
    #[test]
    fn drop_revoke_before_store_admission_has_no_commit() {
        let s=Arc::new(TestService::new(Runner::new(),env()));s.bootstrap().unwrap();let t=TestRepo::new(ObjectFormat::Sha1);let lease=work(&s,1);
        let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
        let worker={let s=s.clone();let r=ready.clone();let e=end.clone();let root=t.root.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::DropSelected {r.wait();e.wait();});s.process_drop(lease,vec![root])
        })};
        ready.wait();s.invalidate();end.wait();worker.join().unwrap().unwrap();let list=s.list_projects().unwrap().list;assert!(list.projects.is_empty());assert!(list.last_drop.is_none());
    }
    #[test]
    fn drop_busy_summary_and_zero_budget_never_spawn() {
        let s=Arc::new(TestService::new(Runner::new(),env()));s.bootstrap().unwrap();
        let a=TestRepo::new(ObjectFormat::Sha1);let b=TestRepo::new(ObjectFormat::Sha1);
        let lease=work(&s,1);let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
        let seen=Arc::new(Mutex::new(None));let out=seen.clone();
        let worker={let s=s.clone();let r=ready.clone();let e=end.clone();let root=a.root.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::DropSelected {r.wait();e.wait();});
            let summary=TestDropSummaryHook::install(move|summary|*out.lock().unwrap()=Some(summary.clone()));
            let result=s.process_drop(lease,vec![root]);
            drop(summary);result
        })};
        ready.wait();
        for total in [2,3] {assert!(matches!(s.arrive_drop(total).unwrap(),DropAdmission::SummaryQueued));}
        end.wait();worker.join().unwrap().unwrap();
        let list=s.list_projects().unwrap().list;let summary=list.last_drop.unwrap();assert_eq!(summary.rejected,3);assert!(summary.expanded_project_ids.is_empty());
        let hook_summary=seen.lock().unwrap().clone().unwrap();assert_eq!((hook_summary.added,hook_summary.rejected),(1,0));
        let zero=work(&s,1);let mut zero=zero;zero.budget=Budget::with_duration(std::time::Duration::ZERO);let before=s.runner.test_spawn_attempts();
        s.process_drop(zero,vec![b.root.clone()]).unwrap();assert_eq!(s.runner.test_spawn_attempts(),before);
        assert_eq!(s.list_projects().unwrap().list.last_drop.unwrap().rejected,1);
    }
    #[test]
    fn drop_budget_includes_scheduling_and_is_shared_across_items() {
        let s=TestService::new(Runner::new(),env());s.bootstrap().unwrap();let t=TestRepo::new(ObjectFormat::Sha1);
        let mut lease=work(&s,1);lease.budget=Budget::with_duration(std::time::Duration::from_millis(5));let before=s.runner.test_spawn_attempts();
        std::thread::sleep(std::time::Duration::from_millis(15));s.process_drop(lease,vec![t.root.clone()]).unwrap();assert_eq!(s.runner.test_spawn_attempts(),before);
        let summary=s.list_projects().unwrap().list.last_drop.unwrap();assert_eq!((summary.added,summary.existing,summary.rejected),(0,0,1));
        let mut lease=work(&s,2);lease.budget=Budget::with_duration(std::time::Duration::from_millis(500));
        let started=Arc::new(AtomicBool::new(false));let observed=Arc::new(AtomicUsize::new(0));let got=started.clone();let count=observed.clone();let runner=s.runner.clone();
        let _hook=TestServiceHook::install(move|at|if at==ServiceStage::DropSelected {assert!(!got.swap(true,Ordering::SeqCst),"no second selection after budget");count.store(runner.test_spawn_attempts(),Ordering::SeqCst);std::thread::sleep(std::time::Duration::from_millis(550));});
        s.process_drop(lease,vec![t.root.clone(),t.root.clone()]).unwrap();assert!(started.load(Ordering::SeqCst));assert_eq!(s.runner.test_spawn_attempts(),observed.load(Ordering::SeqCst));let summary=s.list_projects().unwrap().list.last_drop.unwrap();assert_eq!((summary.added,summary.existing,summary.rejected),(0,0,2));
        assert!(s.list_projects().unwrap().list.projects.is_empty(),"no registration may complete after the shared budget expired");
    }
    #[test]
    fn drop_rechecks_budget_after_waiting_for_store_lock() {
        let s=Arc::new(TestService::new(Runner::new(),env()));s.bootstrap().unwrap();let t=TestRepo::new(ObjectFormat::Sha1);
        let mut lease=work(&s,1);lease.budget=Budget::with_duration(std::time::Duration::from_millis(250));
        let classified=Arc::new(Barrier::new(2));let resume=Arc::new(Barrier::new(2));
        let observed=Arc::new(std::sync::atomic::AtomicUsize::new(0));let seen=observed.clone();let runner=s.runner.clone();
        let worker={let s=s.clone();let c=classified.clone();let r=resume.clone();let root=t.root.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|at|if at==ServiceStage::DropSelected {seen.store(runner.test_spawn_attempts(),Ordering::SeqCst);c.wait();std::thread::sleep(std::time::Duration::from_millis(320));r.wait();});
            s.process_drop(lease,vec![root])
        })};
        classified.wait();
        // Acquire the real coordination lock while the worker is outside it; it
        // then blocks at Store admission until this thread releases it.
        let s2=s.clone();
        let acquired=Arc::new(Barrier::new(2));let done=Arc::new(Barrier::new(2));
        let a2=acquired.clone();
        let d2=done.clone();
        let locker=std::thread::spawn(move||{
            let _commit=s2.tree.commit.lock().unwrap_or_else(|p|p.into_inner());
            a2.wait();
            d2.wait();
        });
        acquired.wait();
        resume.wait();
        done.wait();
        locker.join().unwrap();
        worker.join().unwrap().unwrap();
        let summary=s.list_projects().unwrap().list.last_drop.unwrap();
        assert_eq!((summary.added,summary.rejected),(0,1),"{summary:?}");
        assert!(s.list_projects().unwrap().list.projects.is_empty());
        assert_eq!(s.runner.test_spawn_attempts(),observed.load(Ordering::SeqCst),"registration must not spawn after the lock wait");
    }
    #[test]
    fn open_late_gate_prioritizes_new_owner_and_terminal() {
        for terminal in [false,true] {for success in [false,true] {
            let (t,s,_info)=fixture();let s=Arc::new(s);
            let (snapshot,project)=add_and_scan(&s,&t.root).unwrap();let leaf=root_leaf(&snapshot);
            if !success {std::fs::rename(t.root.join(".git"),t.root.join("saved-git")).unwrap();}
            if terminal {s.lock().unwrap().seed_test_epoch(u64::MAX);}
            let lease=s.begin_open(&project,&leaf).unwrap();let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
            let worker={let s=s.clone();let ready=ready.clone();let end=end.clone();std::thread::spawn(move|| {
                let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::Selected {ready.wait();end.wait();});s.open_project(&lease)
            })};
            ready.wait();if terminal {s.invalidate();}else {let _b=s.begin_open(&project,&leaf).unwrap();}
            end.wait();let e=worker.join().unwrap().unwrap_err();
            if terminal {assert_eq!(e.message,CAPACITY,"success={success}");}else {assert_eq!(e.code,ErrorCode::StaleRequest,"success={success}");assert!(s.lock().unwrap().repo_binding(&_info.repo_id).is_ok());}
        }}
    }
    #[test]
    fn setup_tree_binding_is_path_only_and_lazy() {
        use crate::project_tree::test_support::{install,Stage};
        let data=TestRepo::empty();let new_path=data.root.join("private/project-tree.json");let legacy=data.root.join("private/projects.json");
        let calls=Arc::new(std::sync::atomic::AtomicUsize::new(0));let count=calls.clone();
        let _hook=install(move|stage,_|if stage==Stage::DirOpen {count.fetch_add(1,std::sync::atomic::Ordering::SeqCst);});
        let s=Service::new(Runner::new(),env());s.bind_project_tree_paths(new_path.clone(),legacy).unwrap();
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst),0,"binding must not load or create storage");
        assert!(!new_path.parent().unwrap().exists());
        let lease=s.begin_project_operation().unwrap();s.list_projects(&lease,None).unwrap();
        assert!(calls.load(std::sync::atomic::Ordering::SeqCst)>0,"the first list must initialize lazily");
        assert!(new_path.parent().unwrap().exists());
    }
    #[test]
    fn drop_fault_counts_keep_pre_and_post_commit_facts() {
        use crate::project_tree::test_support::{fail_next,Fault};
        let s=TestService::new(Runner::new(),env());s.bootstrap().unwrap();s.list_projects().unwrap();let a=TestRepo::new(ObjectFormat::Sha1);let b=TestRepo::new(ObjectFormat::Sha1);
        fail_next(Fault::Write);
        let failed=dropped(&s,vec![a.root.clone()]);assert_eq!((failed.added,failed.rejected),(0,1));assert!(s.list_projects().unwrap().list.projects.is_empty());
        fail_next(Fault::ParentSync);
        let committed=dropped(&s,vec![b.root.clone()]);assert_eq!((committed.added,committed.rejected),(1,0));
        let list=s.list_projects().unwrap().list;assert_eq!(list.projects.len(),1);assert_eq!(list.warnings[0].code,"projectTreeDurabilityUncertain");
    }
    #[test]
    fn open_accepts_leaf_after_remove_and_rejects_hidden_or_unknown() {        let t=TestRepo::new(ObjectFormat::Sha1);t.write(b"a",b"one\n");t.commit("one");
        let s=TestService::new(Runner::new(),env());s.bootstrap().unwrap();
        let (snapshot,project_id)=add_and_scan(&s,&t.root).unwrap();let leaf=root_leaf(&snapshot);
        assert!(matches!(s.begin_open("unknown",&leaf),Err(e) if e.code==ErrorCode::InvalidRequest));
        assert!(matches!(s.begin_open(&project_id,"unknown"),Err(e) if e.code==ErrorCode::InvalidRequest));
        let lease=s.begin_open(&project_id,&leaf).unwrap();
        s.remove_project(&project_id).unwrap();
        assert_eq!(s.open_project(&lease).unwrap().repository_id,leaf);
        s.invalidate();
        let (snapshot,project_id)=add_and_scan(&s,&t.root).unwrap();let leaf=root_leaf(&snapshot);
        let change=UpdateProjectTreeStateRequest{request_id:"hide".into(),project_id:project_id.clone(),change:TreeStateChange::Hidden{repository_id:leaf.clone(),hidden:true}};
        s.update_project_tree_state(&s.begin_project_operation().unwrap(),&change).unwrap();
        assert!(matches!(s.begin_open(&project_id,&leaf),Err(e) if e.code==ErrorCode::InvalidRequest));
    }
    #[test]
    fn root_remove_and_active_stamp() {
        let data=TestRepo::empty();let t=TestRepo::new(ObjectFormat::Sha1);let s=Service::new(Runner::new(),env());
        s.bind_data_dir(data.root.clone()).unwrap();
        s.bind_project_tree_paths(data.root.join("project-tree.json"),data.root.join("projects.json")).unwrap();
        s.bootstrap().unwrap();
        let (snapshot,project_id)=add_and_scan(&s,&t.root).unwrap();let leaf=root_leaf(&snapshot);
        let lease=s.begin_open(&project_id,&leaf).unwrap();s.remove_project(&s.begin_project_operation().unwrap(),&project_id).unwrap();
        assert!(matches!(s.begin_open(&project_id,&leaf),Err(e) if e.code==ErrorCode::InvalidRequest));
        let opened=s.open_project(&lease).unwrap();let list=s.list_projects(&s.begin_project_operation().unwrap(),None).unwrap();
        assert!(list.list.projects.is_empty());assert_eq!(list.list.active_repo_id,Some(opened.repo.repo_id));assert!(list.list.active_project_ids.is_empty());
        let stamp=s.lock().unwrap().active_snapshot().unwrap().stamp;s.invalidate();assert_eq!(s.lock().unwrap().check_active(&stamp).unwrap_err().code,ErrorCode::StaleRequest);
    }
    #[test]
    fn accepted_b_failure_does_not_publish_a() {
        let (_t,s,info)=fixture();let p=s.list_projects().unwrap().list.projects[0].project_id.clone();
        let other=TestRepo::new(ObjectFormat::Sha1);
        let (snapshot,q)=add_and_scan(&s,&other.root).unwrap();let q_leaf=root_leaf(&snapshot);
        let a_leaf=s.list_projects().unwrap().list.projects[0].project_id.clone();
        let _=a_leaf;
        let (a_snapshot,_)=add_and_scan(&s,&_t.root).unwrap();let a_leaf=root_leaf(&a_snapshot);
        std::fs::rename(other.root.join(".git"),other.root.join("saved-git")).unwrap();
        let a=s.begin_open(&p,&a_leaf).unwrap();let b=s.begin_open(&q,&q_leaf).unwrap();
        assert!(matches!(s.open_project(&b).unwrap_err().code,ErrorCode::RepositoryChanged|ErrorCode::RepoUnavailable|ErrorCode::NotRepository));
        assert_eq!(s.open_project(&a).unwrap_err().code,ErrorCode::StaleRequest);assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_ok());
    }
    #[test]
    fn canonical_change_rejected_without_registration() {
        use std::os::unix::fs::symlink;
        let (t,s,_info)=fixture();let (snapshot,p)=add_and_scan(&s,&t.root).unwrap();let leaf=root_leaf(&snapshot);
        let other=TestRepo::new(ObjectFormat::Sha1);
        let saved=t.root.with_extension("saved");std::fs::rename(&t.root,&saved).unwrap();symlink(&other.root,&t.root).unwrap();
        let e=s.open_project(&s.begin_open(&p,&leaf).unwrap()).unwrap_err();assert_eq!(e.code,ErrorCode::RepositoryChanged);
        assert_eq!(s.list_projects().unwrap().list.projects.len(),1);
        std::fs::remove_file(&t.root).unwrap();std::fs::rename(saved,&t.root).unwrap();
    }
    #[test]
    fn refs_snapshot_race_and_ordinary_query_gitfailed_keep_old_query() {
        for race in [false,true] {
            let (t,s,info)=fixture();let first=t.oid("HEAD");t.git(&["branch","race"]);t.write(b"a",b"second\n");let second=t.commit("second");
            let h=s.history(initial(&info)).unwrap();let fake=TestRepo::empty();let marker=fake.root.join("first-capture");
            let action=if race {format!("'{}' \"$@\"; status=$?; if [ ! -e '{}' ]; then : > '{}'; printf '{}\\n' > '{}'; fi; exit $status",crate::test_common::git_binary().display(),marker.display(),marker.display(),second,t.root.join(".git/refs/heads/race").display())}else {"printf 'ordinary refs query failure\\n' >&2; exit 1".into()};
            let binary=fake.executable(b"git",format!("#!/bin/sh\ncase \" $* \" in *' for-each-ref '*) {};; esac\nexec '{}' \"$@\"\n",action,crate::test_common::git_binary().display()).as_bytes());
            s.lock().unwrap().git=Some(GitExec{path:binary,version:"fixture".into()});
            let e=s.history(initial(&info)).unwrap_err();assert_eq!(e.request_id,"realRequest");assert_eq!(e.code,if race {ErrorCode::RepositoryChanged}else {ErrorCode::GitFailed});
            assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_ok());
            assert!(s.details(DetailsRequest{request_id:"oldQuery".into(),repo_id:info.repo_id,query_id:h.query_id,commit_oid:first}).is_ok());
        }
    }
    #[test]
    fn failed_selection_late_gate_prioritizes_epoch_and_terminal() {
        for terminal in [false,true] {for success in [false,true] {
            let (_t,s,_info)=fixture();let s=Arc::new(s);let before=s.list_projects().unwrap().list.projects.len();
            let candidate=TestRepo::empty();
            // A plain file really fails classification; an empty directory is a
            // legal ordinary project, so it cannot stand in for the failure arm.
            let success_repo=if success {let repo=TestRepo::new(ObjectFormat::Sha1);repo.write(b"a",b"new\n");repo.commit("new");Some(repo)}else {None};
            let path=match &success_repo {Some(repo)=>repo.root.clone(),None=>{candidate.write(b"plain-file",b"not a directory");candidate.root.join("plain-file")}};
            if terminal {s.lock().unwrap().seed_test_epoch(u64::MAX);}
            let lease=s.begin_picker().unwrap();let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
            let worker={let s=s.clone();let ready=ready.clone();let end=end.clone();let path=path.clone();std::thread::spawn(move||s.add_selected_completion(&lease,&path,||{ready.wait();end.wait();}))};
            ready.wait();s.invalidate();assert!(matches!(s.begin_picker(),Err(e) if e.code==if terminal {ErrorCode::StaleSession}else {ErrorCode::Busy}));
            end.wait();let e=worker.join().unwrap().unwrap_err();
            if terminal {
                // The terminal epoch gate wins over both a successful
                // registration path and a true classification failure.
                assert_eq!(e.code,ErrorCode::StaleSession);assert_eq!(e.message,CAPACITY);
                assert!(matches!(s.begin_picker(),Err(e) if e.message==CAPACITY));
                let stored=s.tree.inner.lock().unwrap().store.as_ref().map(|store|store.projects().len());
                assert_eq!(stored,Some(before),"terminal revoke must register neither arm");
            }else {
                // An old owner gets one stable gate error, never the underlying
                // classification result; the mutation is not observable.
                assert_eq!(e.code,ErrorCode::StaleRequest);
                assert_eq!(s.list_projects().unwrap().list.projects.len(),before);
                assert_eq!(s.list_projects().unwrap().list.active_repo_id,None);
                let retry=s.add_selected(&s.begin_picker().unwrap(),&path);
                if success {
                    let AddProjectResult::Added {existing,snapshot,..}=retry.unwrap() else {panic!("ordinary project must register after recovery")};
                    assert!(!existing);assert_eq!(snapshot.list.projects.len(),before+1);
                }else {
                    assert_eq!(retry.unwrap_err().code,ErrorCode::RepoUnavailable);
                    assert_eq!(s.list_projects().unwrap().list.projects.len(),before);
                }
            }
        }}
    }
    #[test]
    fn known_allocator_capacity_bootstrap_is_explicit_error_not_ready() {
        let (_t,s,info)=fixture();s.lock().unwrap().seed_test_ids(u64::MAX);
        let e=s.bootstrap().unwrap_err();assert_eq!(e.code,ErrorCode::StaleSession);assert_eq!(e.message,CAPACITY);assert!(!e.retryable);
        let e=s.history(initial(&info)).unwrap_err();assert_eq!(e.request_id,"realRequest");assert_eq!(e.message,CAPACITY);
        assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_ok());
    }
    #[test]
    fn terminal_rpc_actual_request_id_and_normal_shutdown_deny_work() {
        let (t,s,info)=fixture();s.lock().unwrap().seed_test_epoch(u64::MAX);let lease=s.begin_picker().unwrap();s.invalidate();
        let e=s.history(initial(&info)).unwrap_err();assert_eq!(e.request_id,"realRequest");assert_eq!(e.message,CAPACITY);
        assert_eq!(s.bootstrap().unwrap_err().message,CAPACITY);assert!(matches!(s.begin_picker(),Err(e) if e.message==CAPACITY));assert_eq!(s.add_selected(&lease,&t.root).unwrap_err().message,CAPACITY);
        let e=s.details(DetailsRequest{request_id:"detailsActual".into(),repo_id:info.repo_id.clone(),query_id:"q".into(),commit_oid:"a".repeat(40)}).unwrap_err();assert_eq!(e.request_id,"detailsActual");assert_eq!(e.message,CAPACITY);
        let e=s.diff(DiffRequest{request_id:"diffActual".into(),repo_id:info.repo_id,query_id:"q".into(),details_id:"d".into(),file_id:"f".into()}).unwrap_err();assert_eq!(e.request_id,"diffActual");assert_eq!(e.message,CAPACITY);
        s.shutdown();s.shutdown();s.invalidate();assert_eq!(s.bootstrap().unwrap_err().message,CAPACITY);
        let (_,s,info)=fixture();s.shutdown();s.shutdown();s.invalidate();assert_eq!(s.history(initial(&info)).unwrap_err().code,ErrorCode::StaleSession);assert!(s.bootstrap().is_err());assert!(s.begin_picker().is_err());
    }
    #[test]
    fn bootstrap_probe_a_cannot_overwrite_b_or_terminal() {
        for terminal in [false,true] {
            let s=Arc::new(Service::new(Runner::new(),env()));s.lock().unwrap().seed_test_ids(0);
            let begun=Arc::new(Barrier::new(2));let finish=Arc::new(Barrier::new(2));
            let a={let s=s.clone();let begun=begun.clone();let finish=finish.clone();std::thread::spawn(move||{
                let owner=s.lock().unwrap().begin_bootstrap().unwrap();let result=discover_git(&s.runner,&s.environment,&Budget::rpc());begun.wait();finish.wait();s.lock().unwrap().finish_bootstrap(owner,result)
            })};
            begun.wait();assert_eq!(s.bootstrap().unwrap().git,GitState::Ready);let path=s.lock().unwrap().git.as_ref().unwrap().path.clone();
            if terminal {s.lock().unwrap().seed_test_epoch(u64::MAX);s.invalidate();}
            finish.wait();let e=a.join().unwrap().unwrap_err();
            if terminal {assert_eq!(e.message,CAPACITY);}else {assert_eq!(e.code,ErrorCode::StaleRequest);assert_eq!(s.lock().unwrap().git.as_ref().unwrap().path,path);}
        }
    }
    #[test]
    fn private_poison_mutex_returns_errors_and_cleanup_does_not_panic() {
        let s=Service::new(Runner::new(),env());let lease=s.begin_picker().unwrap();
        assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(||{let _guard=s.session.lock().unwrap();panic!("private poison");})).is_err());
        assert_eq!(s.bootstrap().unwrap_err().code,ErrorCode::StaleSession);assert!(matches!(s.begin_picker(),Err(e) if e.code==ErrorCode::StaleSession));
        assert_eq!(s.cancel_picker(&lease).unwrap_err().code,ErrorCode::StaleSession);drop(lease);s.invalidate();s.shutdown();s.shutdown();
    }
    #[test]
    fn diff_metadata_failure_preserves_actual_diagnostic_and_revokes_ids() {
        let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let d=s.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
        let req=DiffRequest {request_id:"actualDiff".into(),repo_id:info.repo_id.clone(),query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
        t.replace_metadata_directory();let e=s.diff(req).unwrap_err();assert_eq!(e.code,ErrorCode::RepositoryChanged);assert_eq!(e.request_id,"actualDiff");assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_err());
    }
    #[test]
    fn corrupt_head_validation_gitfailed_revokes_matching_ids_with_diagnostic() {
        let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();t.write(b".git/HEAD",b"invalid head\n");
        let (git,repo)={let ss=s.lock().unwrap();(ss.git.clone().unwrap(),ss.repo_binding(&info.repo_id).unwrap())};
        let expected=revalidate_repo(&s.runner,&git,&repo,&Budget::rpc()).unwrap_err();assert_eq!(expected.code,ErrorCode::GitFailed);
        let e=s.history(initial(&info)).unwrap_err();assert_eq!(e.code,expected.code);assert_eq!(e.message,expected.message);assert_eq!(e.request_id,"realRequest");
        assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_err());
        assert!(s.details(DetailsRequest{request_id:"old".into(),repo_id:info.repo_id,query_id:h.query_id,commit_oid:h.commits[0].hash.clone()}).is_err());
    }
    #[test]
    fn actual_objects_refs_and_permission_validation_failures_revoke_only_matching_epoch() {
        for fault in ["objects","refs","HEAD"] {
            for older in [false,true] {
                let (t,s,info)=fixture();let (git,repo,epoch)={let ss=s.lock().unwrap();(ss.git.clone().unwrap(),ss.repo_binding(&info.repo_id).unwrap(),ss.epoch)};
                let current=if older {crate::test_common::add_and_open(&s,&t.root).unwrap()}else {info};
                let check=|| {
                    let original=revalidate_repo(&s.runner,&git,&repo,&Budget::rpc()).unwrap_err();assert_eq!(original.code,if fault=="HEAD" {ErrorCode::PermissionDenied}else {ErrorCode::GitFailed});
                    let mut revoked=false;let e=s.revalidate(&git,&repo,epoch,&Budget::rpc(),&mut revoked).unwrap_err();
                    if older {assert_eq!(e.code,ErrorCode::StaleRequest);assert!(!revoked);assert!(s.lock().unwrap().repo_binding(&current.repo_id).is_ok());}
                    else {assert!(revoked);assert_eq!(e,original);assert!(s.lock().unwrap().repo_binding(&current.repo_id).is_err());}
                };
                if fault=="HEAD" {t.with_metadata_permissions("HEAD",0,check);}else {t.move_metadata_entry(fault);check();}
            }
        }
    }
    #[test]
    fn metadata_faults_at_each_rpc_preserve_actual_diagnostic_and_request_id() {
        for rpc in ["history","details","diff"] {for fault in ["HEAD","objects","refs","permission"] {
            let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let details=DetailsRequest{request_id:"actualDetails".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()};
            let d=s.details(details.clone()).unwrap();let diff=DiffRequest{request_id:"actualDiff".into(),repo_id:info.repo_id.clone(),query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
            let (repo,git)={let ss=s.lock().unwrap();(ss.repo_binding(&info.repo_id).unwrap(),ss.git.clone().unwrap())};
            let check=|| {
                let expected=revalidate_repo(&s.runner,&git,&repo,&Budget::rpc()).unwrap_err();
                let e=match rpc {"history"=>s.history(initial(&info)).unwrap_err(),"details"=>s.details(details).unwrap_err(),_=>s.diff(diff).unwrap_err()};
                assert_eq!(e.code,if fault=="permission" {ErrorCode::PermissionDenied}else {ErrorCode::GitFailed});assert_eq!(e.message,expected.message);assert_eq!(e.retryable,expected.retryable);assert_eq!(e.diagnostic_truncated,expected.diagnostic_truncated);
                assert_eq!(e.request_id,match rpc {"history"=>"realRequest","details"=>"actualDetails",_=>"actualDiff"});assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_err());
            };
            match fault {"permission"=>t.with_metadata_permissions("HEAD",0,check),"HEAD"=>{t.write(b".git/HEAD",b"invalid\n");check();},_=>{t.move_metadata_entry(fault);check();}}
        }}
    }
    #[test]
    fn old_pure_diff_validation_origin_cannot_revoke_newer_repo() {
        let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let d=s.details(DetailsRequest{request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
        let req=DiffRequest{request_id:"old".into(),repo_id:info.repo_id,query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
        let (repo,comparison,change,stamp,git)={let ss=s.lock().unwrap();let (repo,comparison,change)=ss.diff_binding(&req).unwrap();(repo,comparison,change,ss.diff_stamp(),ss.git.clone().unwrap())};
        t.write(b".git/HEAD",b"invalid\n");let (result,invalid)=read_file_diff_origin(&s.runner,&git,&repo,&comparison,&change,&Budget::rpc());assert!(invalid);
        let other=TestRepo::new(ObjectFormat::Sha1);other.write(b"other",b"new\n");other.commit("new");let new=crate::test_common::add_and_open(&s,&other.root).unwrap();
        assert_eq!(s.finish_diff(stamp,result,invalid).unwrap_err().code,ErrorCode::StaleRequest);assert!(s.history(initial(&new)).is_ok());
    }
    #[test]
    fn ordinary_patch_gitfailed_origin_preserves_bindings_and_real_postvalidation_revokes() {
        for corrupt in [false,true] {
            let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let d=s.details(DetailsRequest{request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
            let req=DiffRequest{request_id:"realPatchFailure".into(),repo_id:info.repo_id.clone(),query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
            let fake=TestRepo::empty();let marker=fake.root.join("patch-executed");
            let action=if corrupt {format!("'{}' \"$@\"; status=$?; printf 'invalid\\n' > '{}'; exit $status",crate::test_common::git_binary().display(),t.root.join(".git/HEAD").display())}else {"printf 'ordinary patch failure\\n' >&2; exit 1".into()};
            let binary=fake.executable(b"git",format!("#!/bin/sh\ncase \" $* \" in *' -p '*) : > '{}'; {};; esac\nexec '{}' \"$@\"\n",marker.display(),action,crate::test_common::git_binary().display()).as_bytes());
            s.lock().unwrap().git=Some(GitExec{path:binary,version:"fixture".into()});
            let e=s.diff(req.clone()).unwrap_err();assert_eq!(e.code,ErrorCode::GitFailed);assert_eq!(e.request_id,"realPatchFailure");assert!(marker.exists());
            assert_eq!(s.lock().unwrap().diff_binding(&req).is_err(),corrupt);
            if !corrupt {assert!(e.message.contains("ordinary patch failure"));}
        }
    }
    #[test]
    fn old_metadata_failure_cannot_revoke_or_report_for_new_epoch() {
        let (t,s,info)=fixture();let (repo,epoch,git)={let ss=s.lock().unwrap();(ss.repo_binding(&info.repo_id).unwrap(),ss.epoch,ss.git.clone().unwrap())};
        s.invalidate();let new=crate::test_common::add_and_open(&s,&t.root).unwrap();
        t.replace_metadata_directory();let e=s.revalidate(&git,&repo,epoch,&Budget::rpc(),&mut false).unwrap_err();assert_eq!(e.code,ErrorCode::StaleRequest);assert!(s.lock().unwrap().repo_binding(&new.repo_id).is_ok());
    }
    #[test]
    fn metadata_diagnostic_eligibility_ends_when_new_repo_is_published() {
        let (t,s,info)=fixture();let other=TestRepo::new(ObjectFormat::Sha1);other.write(b"other",b"new\n");other.commit("new");
        let (git,repo,epoch)={let ss=s.lock().unwrap();(ss.git.clone().unwrap(),ss.repo_binding(&info.repo_id).unwrap(),ss.epoch)};
        t.write(b".git/HEAD",b"invalid\n");let mut revoked=false;assert_eq!(s.revalidate(&git,&repo,epoch,&Budget::rpc(),&mut revoked).unwrap_err().code,ErrorCode::GitFailed);
        assert!(own_metadata_revocation(&s.lock().unwrap(),epoch,revoked));
        let _new=crate::test_common::add_and_open(&s,&other.root).unwrap();
        assert!(!own_metadata_revocation(&s.lock().unwrap(),epoch,revoked),"old metadata diagnostic must not escape the newer epoch gate");
    }
    #[test]
    fn pure_diff_metadata_error_at_completion_revokes_registered_ids() {
        let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let d=s.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
        let req=DiffRequest {request_id:"f".into(),repo_id:info.repo_id.clone(),query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
        let (repo,comparison,change,stamp,git)={let ss=s.lock().unwrap();let (repo,comparison,change)=ss.diff_binding(&req).unwrap();(repo,comparison,change,ss.diff_stamp(),ss.git.clone().unwrap())};
        t.replace_metadata_directory();let (result,invalid)=read_file_diff_origin(&s.runner,&git,&repo,&comparison,&change,&Budget::rpc());assert_eq!(result.as_ref().unwrap_err().code,ErrorCode::RepositoryChanged);assert!(invalid);
        assert_eq!(s.finish_diff(stamp,result,invalid).unwrap_err().code,ErrorCode::RepositoryChanged);assert!(s.lock().unwrap().repo_binding(&info.repo_id).is_err());
    }
    fn change_fixture(t:&TestRepo,s:&TestService,info:&RepoInfo)->(GraphResult,ChangeDetailsResult) {
        t.write(b"a",b"two\n");
        let graph=s.load_graph(LoadGraphRequest::Load{request_id:"g".into(),repo_id:info.repo_id.clone(),selection:GraphSelection::All,options:graph_options(),count:100}).unwrap();
        let details=s.get_change_details(ChangeDetailsRequest{request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:graph.query_id.clone(),target:ChangeTarget::Uncommitted}).unwrap();
        (graph,details)
    }
    fn change_file_id(details:&ChangeDetailsResult,path:&str)->String {
        details.files.iter().find(|f|f.to.as_ref().is_some_and(|side|side.display_path==path)).unwrap().file_id.clone()
    }
    #[test]
    fn change_diff_post_read_metadata_failure_revokes_with_real_diagnostic() {
        let (t,s,info)=fixture();
        let (graph,details)=change_fixture(&t,&s,&info);
        let file_id=change_file_id(&details,"a");
        let t=Arc::new(t);let hook_t=t.clone();
        let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::ChangeDiffPostRead {hook_t.replace_metadata_directory();});
        let e=s.get_change_diff(ChangeDiffRequest{request_id:"changeDiff".into(),repo_id:info.repo_id.clone(),query_id:graph.query_id.clone(),details_id:details.details_id,file_id}).unwrap_err();
        assert_eq!(e.code,ErrorCode::RepositoryChanged);
        assert_eq!(e.request_id,"changeDiff");
        assert!(e.message.contains("Repository metadata identity changed"),"{}",e.message);
        let e=s.get_change_details(ChangeDetailsRequest{request_id:"d2".into(),repo_id:info.repo_id.clone(),query_id:graph.query_id,target:ChangeTarget::Uncommitted}).unwrap_err();
        assert_eq!(e.code,ErrorCode::StaleSession);
    }
    #[test]
    fn old_change_diff_completion_cannot_revoke_or_report_for_new_epoch() {
        let (t,s,info)=fixture();
        let (graph,details)=change_fixture(&t,&s,&info);
        let file_id=change_file_id(&details,"a");
        let request=ChangeDiffRequest{request_id:"oldDiff".into(),repo_id:info.repo_id.clone(),query_id:graph.query_id,details_id:details.details_id,file_id};
        let t=Arc::new(t);let s=Arc::new(s);
        let ready=Arc::new(Barrier::new(2));let end=Arc::new(Barrier::new(2));
        let worker={let s=s.clone();let t=t.clone();let ready=ready.clone();let end=end.clone();std::thread::spawn(move||{
            let _hook=TestServiceHook::install(move|stage|if stage==ServiceStage::ChangeDiffPostRead {ready.wait();t.replace_metadata_directory();end.wait();});
            s.get_change_diff(request)
        })};
        ready.wait();
        s.invalidate();
        let epoch=s.lock().unwrap().epoch;
        end.wait();
        let e=worker.join().unwrap().unwrap_err();
        assert_eq!(e.code,ErrorCode::StaleRequest);
        assert_eq!(e.request_id,"oldDiff");
        assert_eq!(s.lock().unwrap().epoch,epoch,"old completion revoked the new epoch");
    }
    #[test]
    fn pure_diff_corrupt_head_gitfailed_revokes_but_ordinary_gitfailed_does_not() {
        for metadata in [false,true] {
            let (t,s,info)=fixture();let h=s.history(initial(&info)).unwrap();let d=s.details(DetailsRequest{request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
            let req=DiffRequest{request_id:"f".into(),repo_id:info.repo_id.clone(),query_id:h.query_id,details_id:d.details_id,file_id:d.file_changes[0].file_id.clone()};
            let (repo,comparison,change,stamp,git)={let ss=s.lock().unwrap();let (repo,comparison,change)=ss.diff_binding(&req).unwrap();(repo,comparison,change,ss.diff_stamp(),ss.git.clone().unwrap())};
            let (result,invalid)=if metadata {t.write(b".git/HEAD",b"invalid\n");read_file_diff_origin(&s.runner,&git,&repo,&comparison,&change,&Budget::rpc())}else {(Err(error(ErrorCode::GitFailed,"ordinary patch failure")),false)};
            assert_eq!(invalid,metadata);assert_eq!(s.finish_diff(stamp,result,invalid).unwrap_err().code,ErrorCode::GitFailed);
            assert_eq!(s.lock().unwrap().repo_binding(&info.repo_id).is_err(),metadata);
        }
    }
}
