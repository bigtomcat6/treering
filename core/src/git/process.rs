use std::{collections::HashMap, ffi::{OsStr,OsString}, io::{Read,Write}, path::Path, process::{Child, Command, Stdio}, sync::{Arc,Mutex,Condvar,mpsc,atomic::{AtomicBool,AtomicUsize,Ordering}}, time::{Duration,Instant}};
use crate::types::{AppError,ErrorCode};
use crate::exec::{CancelToken, OpPolicy, OpRunner, UserEnv};

pub(crate) fn error(code:ErrorCode, message:&str)->AppError { AppError::new("",code,message,true) }
fn cancel_error()->AppError { AppError::new("",ErrorCode::Cancelled,"读取已取消",true) }
fn cancelled(cancel:Option<&ReadCancellation>)->bool { cancel.is_some_and(ReadCancellation::is_cancelled) }
/// A local, cloneable cancellation token for one read operation. It never
/// cancels the shared Runner or any other child process.
#[derive(Clone,Default)]
pub struct ReadCancellation { cancelled:Arc<AtomicBool> }
impl ReadCancellation {
    pub fn new()->Self { Self::default() }
    pub fn cancel(&self) { self.cancelled.store(true,Ordering::SeqCst); }
    pub fn is_cancelled(&self)->bool { self.cancelled.load(Ordering::SeqCst) }
}
pub struct Budget { deadline:Instant }
impl Budget {
    pub fn rpc()->Self { Self::with_duration(Duration::from_secs(30)) }
    pub fn with_duration(d:Duration)->Self { Self { deadline:Instant::now()+d } }
    pub fn remaining(&self)->Result<Duration,AppError> { self.deadline.checked_duration_since(Instant::now()).filter(|d|!d.is_zero()).ok_or_else(||error(ErrorCode::Timeout,"RPC Git budget exhausted")) }
}
#[derive(Default)]
struct State {
    active:AtomicUsize,
    next:AtomicUsize,
    // Test-only spawn-attempt observer. Compiled out of production/integration
    // builds, so it is not a runtime hook or a public counter; it exists only so a
    // cfg(test) unit test can prove an invalid request never started a child. The
    // child registry can be empty after a child exits, so an empty registry alone
    // does not prove zero spawns happened.
    #[cfg(test)]
    started:AtomicUsize,
    cancelled:AtomicBool,
    children:Mutex<HashMap<usize,Arc<Mutex<Child>>>>,
    drained:Condvar,
}
#[derive(Clone,Default)]
pub struct Runner {state:Arc<State>, grouped_read:Option<(OpRunner, CancelToken)>}
struct Permit {state:Arc<State>,id:usize}
impl Drop for Permit {
    fn drop(&mut self) {
        let child=self.state.children.lock().unwrap().remove(&self.id);
        if let Some(child)=child {reap(&child);}
        let _registry=self.state.children.lock().unwrap();
        self.state.active.fetch_sub(1,Ordering::SeqCst);
        self.state.drained.notify_all();
    }
}
#[derive(Clone,Copy)]
pub(crate) struct ProcessPolicy { pub timeout:Duration, pub stdout_cap:usize, pub stderr_cap:usize }
#[derive(Debug)]
pub(crate) struct ProcessOutput { pub status:i32, pub stdout:Vec<u8>, pub stderr:Vec<u8> }

pub(crate) const GIT_ARGS:&[&str]=&[
    "--no-pager","--no-optional-locks","--no-lazy-fetch","--no-replace-objects","--literal-pathspecs",
    "-c","core.attributesFile=/dev/null","-c","diff.orderFile=/dev/null",
    "-c","core.fsmonitor=false","-c","log.showSignature=false","-c","mailmap.file=/dev/null","-c","mailmap.blob=",
];
fn command(exec:&Path,cwd:&Path,args:&[OsString])->Command {
    let mut c=Command::new(exec);
    c.current_dir(cwd).args(args);
    for (k,_) in std::env::vars_os() { if k.as_encoded_bytes().starts_with(b"GIT_") {c.env_remove(k);} }
    c.env("GIT_CONFIG_NOSYSTEM","1").env("GIT_CONFIG_GLOBAL","/dev/null").env("GIT_ATTR_NOSYSTEM","1").env("GIT_TERMINAL_PROMPT","0").env("LC_ALL","C");
    c
}
fn reader(mut pipe:impl Read,cap:usize,stderr:bool,tx:mpsc::Sender<AppError>)->Result<Vec<u8>,AppError> {
    let mut bytes=Vec::new();
    let mut block=[0;4096];
    loop {
        // Read at most cap+1 bytes in total, never an unbounded output buffer.
        let size=block.len().min(cap.saturating_sub(bytes.len()).saturating_add(1));
        match pipe.read(&mut block[..size]) {
            Ok(0)=>return Ok(bytes),
            Ok(n)=>{
                bytes.extend_from_slice(&block[..n]);
                if bytes.len()>cap {
                    let mut e=error(ErrorCode::OutputLimit,if stderr {"Git stderr exceeded limit"} else {"Git stdout exceeded limit"});
                    if stderr { e=error(ErrorCode::OutputLimit,&format!("Git stderr exceeded limit: {}",String::from_utf8_lossy(&bytes[..cap])));e.diagnostic_truncated=true; }
                    let _=tx.send(e.clone());return Err(e);
                }
            },
            Err(e) if e.kind()==std::io::ErrorKind::Interrupted=>continue,
            Err(e)=>{let diagnostic=if stderr {String::from_utf8_lossy(&bytes).into_owned()} else {String::new()};let e=error(ErrorCode::GitFailed,&format!("Git pipe read failed: {e}: {diagnostic}"));let _=tx.send(e.clone());return Err(e);},
        }
    }
}
fn reap(child:&Arc<Mutex<Child>>) {
    let mut c=child.lock().unwrap();
    let _=c.kill();
    let _=c.wait();
}
impl Runner {
    pub fn new()->Self {Self::default()}
    /// A dedicated, single-slot runner for a cancellable read sequence. Git
    /// runs in its own process group, so cancellation also closes pipes held
    /// by descendants. The caller can signal `cancel` without waiting.
    pub fn for_cancellable_read(cancel: CancelToken) -> Self {
        Self { grouped_read: Some((OpRunner::new(), cancel)), ..Self::default() }
    }
    #[cfg(test)] pub(crate) fn test_spawn_attempts(&self)->usize {self.state.started.load(Ordering::SeqCst)}
    /// Debug-only integration seam for proving a normal read is not affected by
    /// another read's local cancellation. It uses the same production run path.
    #[cfg(debug_assertions)]
    pub fn test_spawn_read(&self,exec:&Path,timeout:Duration)->Result<(),AppError> {
        let policy=ProcessPolicy {timeout,stdout_cap:1024,stderr_cap:1024};
        self.run(exec,Path::new("/"),&[],&[],policy,&Budget::with_duration(timeout)).map(|_|())
    }
    pub fn shutdown(&self) {
        if let Some((runner, cancel)) = &self.grouped_read {
            cancel.cancel();
            runner.shutdown();
            return;
        }
        let children={
            let registry=self.state.children.lock().unwrap();
            self.state.cancelled.store(true,Ordering::SeqCst);
            registry.values().cloned().collect::<Vec<_>>()
        };
        for child in children {reap(&child);}
        let mut registry=self.state.children.lock().unwrap();
        while self.state.active.load(Ordering::SeqCst)!=0 {registry=self.state.drained.wait(registry).unwrap();}
    }
    pub(crate) fn run(&self,exec:&Path,cwd:&Path,args:&[OsString],input:&[u8],policy:ProcessPolicy,budget:&Budget)->Result<ProcessOutput,AppError> {
        self.run_inner(exec,cwd,args,input,policy,budget,None,None)
    }
    pub(crate) fn run_cancellable(&self,exec:&Path,cwd:&Path,args:&[OsString],input:&[u8],policy:ProcessPolicy,budget:&Budget,cancel:&ReadCancellation)->Result<ProcessOutput,AppError> {
        self.run_inner(exec,cwd,args,input,policy,budget,None,Some(cancel))
    }
    pub(crate) fn run_with_path(&self,exec:&Path,cwd:&Path,args:&[OsString],input:&[u8],policy:ProcessPolicy,budget:&Budget,path:&OsStr)->Result<ProcessOutput,AppError> {
        self.run_inner(exec,cwd,args,input,policy,budget,Some(path),None)
    }
    fn run_inner(&self,exec:&Path,cwd:&Path,args:&[OsString],input:&[u8],policy:ProcessPolicy,budget:&Budget,path:Option<&OsStr>,cancel:Option<&ReadCancellation>)->Result<ProcessOutput,AppError> {
        if cancelled(cancel) {return Err(cancel_error());}
        let timeout = policy.timeout.min(budget.remaining()?);
        if let Some((runner, cancel)) = &self.grouped_read {
            // Keep the normal read configuration; don't hand helpers the
            // caller's PATH in this fixed-install, read-only mode.
            let mut cmd = command(exec, cwd, args);
            cmd.env("PATH", "/usr/bin:/bin");
            let mut vars: HashMap<_, _> = std::env::vars_os().collect();
            for (name, value) in cmd.get_envs() {
                match value {
                    Some(value) => { vars.insert(name.to_owned(), value.to_owned()); }
                    None => { vars.remove(name); }
                }
            }
            let env = UserEnv::exact(vars.into_iter().collect());
            let policy = OpPolicy { timeout, stdout_cap: policy.stdout_cap, stderr_cap: policy.stderr_cap };
            let output = runner.run(exec, cwd, args, &env, input, policy, cancel)?;
            return Ok(ProcessOutput { status: output.status, stdout: output.stdout, stderr: output.stderr });
        }
        let deadline=Instant::now()+timeout;
        let permit={
            let _registry=self.state.children.lock().unwrap();
            if self.state.cancelled.load(Ordering::SeqCst) {return Err(error(ErrorCode::StaleRequest,"Git runner shut down"));}
            let mut count=self.state.active.load(Ordering::SeqCst);
            loop {
                if count>=2 {return Err(error(ErrorCode::Busy,"Two Git processes are already running"));}
                match self.state.active.compare_exchange(count,count+1,Ordering::SeqCst,Ordering::SeqCst) {Ok(_)=>break,Err(n)=>count=n}
            }
            Permit {state:self.state.clone(),id:self.state.next.fetch_add(1,Ordering::Relaxed)}
        };
        let mut cmd=command(exec,cwd,args);
        if let Some(path)=path {cmd.env("PATH",path);}
        cmd.stdin(if input.is_empty() {Stdio::null()} else {Stdio::piped()}).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child={
            // Serialize registration against shutdown, not any wait/pipe work.
            let mut registry=self.state.children.lock().unwrap();
            if self.state.cancelled.load(Ordering::SeqCst) {return Err(error(ErrorCode::StaleRequest,"Git runner shut down"));}
            if cancelled(cancel) {return Err(cancel_error());}
            budget.remaining()?;
            if Instant::now()>=deadline {return Err(error(ErrorCode::Timeout,"Git deadline expired before spawn"));}
            #[cfg(test)]
            self.state.started.fetch_add(1,Ordering::SeqCst);
            let child=Arc::new(Mutex::new(cmd.spawn().map_err(|e|error(ErrorCode::GitUnavailable,&format!("Cannot start executable: {e}")))?));
            registry.insert(permit.id,child.clone());child
        };
        let (stdout,stderr,stdin)={let mut c=child.lock().unwrap();(c.stdout.take().unwrap(),c.stderr.take().unwrap(),c.stdin.take())};
        let (tx,rx)=mpsc::channel();
        let out_tx=tx.clone(); let err_tx=tx.clone();
        let a=std::thread::spawn(move||reader(stdout,policy.stdout_cap,false,out_tx));
        let b=std::thread::spawn(move||reader(stderr,policy.stderr_cap,true,err_tx));
        let writer=stdin.map(|mut pipe| {let input=input.to_vec();std::thread::spawn(move|| {
            pipe.write_all(&input).map_err(|e|{let e=error(ErrorCode::GitFailed,&format!("Git stdin write failed: {e}"));let _=tx.send(e.clone());e})
        })});
        let mut failure=None;
        let mut status=None;
        loop {
            if cancelled(cancel) {failure=Some(cancel_error());break;}
            if self.state.cancelled.load(Ordering::SeqCst) {failure=Some(error(ErrorCode::StaleRequest,"Git runner shut down"));break;}
            if let Ok(e)=rx.try_recv() {failure=Some(e);break;}
            if Instant::now()>=deadline {failure=Some(error(ErrorCode::Timeout,"Git process deadline exceeded"));break;}
            match child.lock().unwrap().try_wait() {
                Ok(Some(s))=>{status=Some(s);break;},
                Ok(None)=>{},
                Err(e)=>{failure=Some(error(ErrorCode::GitFailed,&format!("Git wait failed: {e}")));break;},
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if failure.is_some() {reap(&child);}
        // Both final reader results must be checked even when exit0 was observed first.
        let out=a.join().unwrap_or_else(|_|Err(error(ErrorCode::GitFailed,"stdout reader panicked")));
        let err=b.join().unwrap_or_else(|_|Err(error(ErrorCode::GitFailed,"stderr reader panicked")));
        let written=writer.map(|w|w.join().unwrap_or_else(|_|Err(error(ErrorCode::GitFailed,"stdin writer panicked")))).unwrap_or(Ok(()));
        // Killing for shutdown can itself cause a concurrent stdin BrokenPipe.
        let failure=if cancelled(cancel) {Some(cancel_error())} else if self.state.cancelled.load(Ordering::SeqCst) {Some(error(ErrorCode::StaleRequest,"Git runner shut down"))} else {failure};
        let failure=failure.or_else(||out.as_ref().err().cloned()).or_else(||err.as_ref().err().cloned()).or_else(||written.as_ref().err().cloned());
        if let Some(e)=failure {
            let diagnostic=match &err {Ok(bytes)=>String::from_utf8_lossy(bytes).into_owned(),Err(other) if other.message!=e.message=>other.message.clone(),_=>String::new()};
            let mut result=if diagnostic.is_empty() {e.clone()} else {error(e.code,&format!("{}: {diagnostic}",e.message))};
            result.diagnostic_truncated |= e.diagnostic_truncated || err.as_ref().err().is_some_and(|e|e.diagnostic_truncated);
            return Err(result);
        }
        let stdout=out?;let stderr=err?;written?;
        if cancelled(cancel) {return Err(cancel_error());}
        let status=status.and_then(|s|s.code()).ok_or_else(||error(ErrorCode::GitFailed,"Git exited by signal or unknown status"))?;
        Ok(ProcessOutput {status,stdout,stderr})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;
    fn node()->std::path::PathBuf {
        let default=if cfg!(target_os="linux") {"/usr/bin/node"} else {"/opt/homebrew/bin/node"};
        let p=std::env::var_os("TEST_NODE").map(Into::into).unwrap_or_else(||std::path::PathBuf::from(default));
        assert!(p.is_absolute()&&p.is_file());p
    }
    fn args(mode:&str)->Vec<OsString> { vec![std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/process-child.mjs").into_os_string(),mode.into()] }
    fn policy()->ProcessPolicy {ProcessPolicy {timeout:Duration::from_millis(100),stdout_cap:1024,stderr_cap:1024}}
    #[test] fn timeout_kills_and_reaps() { let r=Runner::new(); let out=r.run(&node(),Path::new("/"),&args("short-hang"),&[],policy(),&Budget::rpc()); assert!(matches!(out,Err(e) if e.code==ErrorCode::Timeout)); }
    #[test] fn both_pipes_are_bounded() { let r=Runner::new(); for mode in ["flood","stdout","stderr"] { let mut p=policy();p.timeout=Duration::from_secs(3);let out=r.run(&node(),Path::new("/"),&args(mode),&[],p,&Budget::rpc()); assert!(matches!(&out,Err(e) if e.code==ErrorCode::OutputLimit),"{mode} must fail with outputLimit: {out:?}");clean(&r); } }
    #[test] fn exited_child_cannot_hide_reader_limit() {
        // Deterministically observe exit0 before starting either production reader.
        let mut child=command(&node(),Path::new("/"),&args("exit0-limit")).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let stdout=child.stdout.take().unwrap();let stderr=child.stderr.take().unwrap();
        assert_eq!(child.wait().unwrap().code(),Some(0));
        let (tx,_rx)=mpsc::channel();let other=tx.clone();
        let a=std::thread::spawn(move||reader(stdout,1024,false,tx));let b=std::thread::spawn(move||reader(stderr,1024,true,other));
        assert_eq!(a.join().unwrap().unwrap_err().code,ErrorCode::OutputLimit);
        let e=b.join().unwrap().unwrap_err();assert_eq!(e.code,ErrorCode::OutputLimit);assert!(e.diagnostic_truncated);
        let r=Runner::new();let mut p=policy();p.timeout=Duration::from_secs(3);
        assert_eq!(r.run(&node(),Path::new("/"),&args("exit0-limit"),&[],p,&Budget::rpc()).unwrap_err().code,ErrorCode::OutputLimit);clean(&r);
    }
    fn clean(r:&Runner) {assert_eq!(r.state.active.load(Ordering::SeqCst),0);assert!(r.state.children.lock().unwrap().is_empty());}
    fn reaped(c:&Arc<Mutex<Child>>) {
        let pid=c.lock().unwrap().id();
        assert!(!Command::new("/bin/kill").args(["-0",&pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success(),"child {pid} still exists after cleanup");
        assert!(c.lock().unwrap().try_wait().unwrap().is_some());
    }
    fn started(r:&Runner,n:usize)->Vec<Arc<Mutex<Child>>> {
        let deadline=Instant::now()+Duration::from_secs(3);
        loop {
            let c=r.state.children.lock().unwrap().values().cloned().collect::<Vec<_>>();
            if c.len()==n {return c;}
            assert!(Instant::now()<deadline,"children failed to start");std::thread::sleep(Duration::from_millis(5));
        }
    }
    #[test] fn shutdown_joins_pipes_reaps_and_releases_both_permits() {
        let r=Runner::new();let mut threads=Vec::new();
        for i in 0..2 {let r=r.clone();threads.push(std::thread::spawn(move||{let mut p=policy();p.timeout=Duration::from_secs(10);let input=if i==0 {vec![65;512*1024]} else {vec![]};r.run(&node(),Path::new("/"),&args("hang"),&input,p,&Budget::rpc())}));}
        let children=started(&r,2);
        let before=Instant::now();
        assert_eq!(r.run(&node(),Path::new("/"),&args("env"),&[],policy(),&Budget::rpc()).unwrap_err().code,ErrorCode::Busy);
        assert!(before.elapsed()<Duration::from_millis(100));
        r.shutdown();clean(&r);
        for t in threads {assert_eq!(t.join().unwrap().unwrap_err().code,ErrorCode::StaleRequest);}
        for c in children {reaped(&c);}
        assert_eq!(r.run(&node(),Path::new("/"),&args("env"),&[],policy(),&Budget::rpc()).unwrap_err().code,ErrorCode::StaleRequest);
    }
    #[test] fn task6_repeated_shutdown_cleans_up_outside_session_lock() {
        use crate::{service::Service,git::DiscoveryEnv};
        let r=Runner::new();let service=Arc::new(Service::new(r.clone(),DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]}));
        let initial=service.begin_picker().unwrap();initial.session.lock().unwrap().seed_test_epoch(u64::MAX);
        assert!(service.cancel_picker(&initial).is_err());let lease=service.begin_picker().unwrap();drop(initial);
        let mut workers=Vec::new();
        for i in 0..2 {let r=r.clone();workers.push(std::thread::spawn(move||{
            let p=ProcessPolicy {timeout:Duration::from_secs(10),stdout_cap:1024,stderr_cap:1024};
            r.run(&node(),Path::new("/"),&args("hang"),&if i==0 {vec![65;512*1024]}else {vec![]},p,&Budget::rpc())
        }));}
        let children=started(&r,2);
        // Hold a child lock to keep shutdown inside its real wait phase. Once the
        // terminal transition is observed, Session must be independently lockable.
        let hold=children[0].lock().unwrap();let shutting={let service=service.clone();std::thread::spawn(move||service.shutdown())};
        let deadline=Instant::now()+Duration::from_secs(3);
        let available=loop {
            if let Ok(session)=lease.session.try_lock() {if session.live().is_err() {break true;}}
            if Instant::now()>=deadline {break false;}std::thread::yield_now();
        };
        let waiting=!shutting.is_finished();drop(hold);shutting.join().unwrap();service.shutdown();service.invalidate();clean(&r);
        for worker in workers {assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::StaleRequest);}
        for child in children {reaped(&child);}drop(lease);
        assert!(available,"shutdown held the Session mutex across child cleanup");assert!(waiting,"child wait was not controlled");
        assert!(service.bootstrap().is_err());assert!(matches!(service.begin_picker(),Err(e) if e.code==ErrorCode::StaleSession));
    }
    #[test] fn timeout_has_reaped_child_and_released_permit() {
        let r=Runner::new();let worker=r.clone();
        let t=std::thread::spawn(move|| {let mut p=policy();p.timeout=Duration::from_millis(300);worker.run(&node(),Path::new("/"),&args("hang"),&[],p,&Budget::rpc())});
        let children=started(&r,1);
        assert_eq!(t.join().unwrap().unwrap_err().code,ErrorCode::Timeout);
        clean(&r);reaped(&children[0]);r.shutdown();clean(&r);
    }
    #[test] fn local_cancellation_reaps_only_its_child() {
        let r=Runner::new();let token=ReadCancellation::new();let worker=r.clone();let cancel=token.clone();
        let t=std::thread::spawn(move|| {let mut p=policy();p.timeout=Duration::from_secs(10);worker.run_cancellable(&node(),Path::new("/"),&args("hang"),&[],p,&Budget::rpc(),&cancel)});
        let children=started(&r,1);
        token.cancel();
        assert_eq!(t.join().unwrap().unwrap_err().code,ErrorCode::Cancelled);
        clean(&r);reaped(&children[0]);
        let mut p=policy();p.timeout=Duration::from_secs(3);
        assert_eq!(r.run(&node(),Path::new("/"),&args("env"),&[],p,&Budget::rpc()).unwrap().status,0);clean(&r);
    }
    #[test] fn spawn_error_and_nonzero_exit_release_permit() {
        let r=Runner::new();
        assert_eq!(r.run(Path::new("/not/a/git-executable"),Path::new("/"),&[],&[],policy(),&Budget::rpc()).unwrap_err().code,ErrorCode::GitUnavailable);clean(&r);
        let mut p=policy();p.timeout=Duration::from_secs(3);
        assert_eq!(r.run(&node(),Path::new("/"),&args("unknown"),&[],p,&Budget::rpc()).unwrap().status,7);clean(&r);
    }
    #[test] fn budget_is_checked_before_spawn_and_is_not_refreshed() {
        let r=Runner::new();let b=Budget::with_duration(Duration::ZERO);
        assert_eq!(r.run(Path::new("/not/a/git-executable"),Path::new("/"),&[],&[],policy(),&b).unwrap_err().code,ErrorCode::Timeout);clean(&r);
        let b=Budget::with_duration(Duration::from_secs(1));
        let mut p=policy();p.timeout=Duration::from_secs(3);
        r.run(&node(),Path::new("/"),&args("short-hang"),&[],p,&b).unwrap();
        assert!(b.remaining().unwrap()<Duration::from_millis(800));
        assert_eq!(r.run(&node(),Path::new("/"),&args("hang"),&[],p,&b).unwrap_err().code,ErrorCode::Timeout);clean(&r);
    }
    #[test] fn controlled_stdin_is_written_concurrently_and_closed() {
        let r=Runner::new();let input=vec![65;512*1024];
        let p=ProcessPolicy {timeout:Duration::from_secs(3),stdout_cap:input.len(),stderr_cap:1024};
        let o=r.run(&node(),Path::new("/"),&args("echo"),&input,p,&Budget::rpc()).unwrap();
        assert_eq!(o.stdout,input);assert_eq!(o.status,0);clean(&r);
    }
    #[test] fn git_env_injection_is_removed() {
        let out=Command::new(std::env::current_exe().unwrap()).args(["--exact","git::process::tests::git_env_probe","--nocapture"])
            .env("RUN_GIT_ENV_PROBE","1").env("GIT_DIR","/hostile").env("GIT_TRACE","/hostile/trace")
            .env("GIT_CONFIG_COUNT","1").env("GIT_CONFIG_KEY_0","safe.directory").env("GIT_CONFIG_VALUE_0","*")
            .env("GIT_OBJECT_DIRECTORY","/hostile").env("GIT_EXTERNAL_DIFF","hostile").output().unwrap();
        assert!(out.status.success(),"{}",String::from_utf8_lossy(&out.stdout));
    }
    #[test] fn real_service_queries_do_not_write_inherited_git_trace_files() {
        use crate::test_common::TestRepo;
        use crate::types::ObjectFormat;
        // Exclusive owned root: no pre-existing directory is ever removed or
        // adopted, and Drop cleans up only the directory this test created.
        let trace_root=TestRepo::empty();
        let dir=trace_root.root.clone();
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        t.write(b"a",b"two\n");t.commit("two");
        let traces=[("GIT_TRACE","trace"),("GIT_TRACE2_EVENT","trace2"),("GIT_TRACE_PACKET","packet"),("GIT_TRACE_PERFORMANCE","perf"),("GIT_TRACE_SETUP","setup")];
        let mut command=Command::new(std::env::current_exe().unwrap());
        command.args(["--exact","git::process::tests::git_trace_env_probe","--nocapture"]);
        command.env("TASK10_TRACE_FIXTURE",&t.root).env("TASK10_TRACE_DIR",&dir);
        for (key,name) in traces {command.env(key,dir.join(name));}
        let out=command.output().unwrap();
        assert!(out.status.success(),"trace probe child failed: {}{}",String::from_utf8_lossy(&out.stdout),String::from_utf8_lossy(&out.stderr));
        for (_,name) in traces {assert!(!dir.join(name).exists(),"inherited GIT_* env wrote {name} after real Service queries");}
    }
    #[test] fn git_trace_env_probe() {
        let Some(fixture)=std::env::var_os("TASK10_TRACE_FIXTURE") else {return;};
        let Some(dir)=std::env::var_os("TASK10_TRACE_DIR") else {return;};
        use crate::types::{DetailsRequest,DiffRequest,LoadHistoryRequest};
        use crate::{test_common::TestService as Service,test_common::add_and_open,git::DiscoveryEnv};
        let service=Service::new(Runner::new(),DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]});
        service.bootstrap().unwrap();
        let info=add_and_open(&service,Path::new(&fixture)).unwrap();
        let h=service.history(LoadHistoryRequest::Initial {request_id:"h".into(),repo_id:info.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
        let d=service.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
        let change=d.file_changes.iter().find(|c|c.to.as_ref().is_some_and(|s|s.display_path=="a")||c.from.as_ref().is_some_and(|s|s.display_path=="a")).expect("file a in diff").clone();
        service.diff(DiffRequest {request_id:"f".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),details_id:d.details_id.clone(),file_id:change.file_id.clone()}).unwrap();
        service.shutdown();
        for name in ["trace","trace2","packet","perf","setup"] {
            assert!(!Path::new(&dir).join(name).exists(),"inherited GIT_* trace wrote {name} after real Service queries");
        }
    }
    #[test] fn run_with_path_changes_only_path() {
        fn environment(bytes:&[u8])->HashMap<Vec<u8>,Vec<u8>> {
            bytes.split(|b|*b==b'\n').filter(|line|!line.is_empty()).map(|line|{
                let split=line.iter().position(|b|*b==b'=').expect("environment entry has =");
                (line[..split].to_vec(),line[split+1..].to_vec())
            }).collect()
        }
        let r=Runner::new();
        let p=ProcessPolicy{timeout:Duration::from_secs(3),stdout_cap:64*1024,stderr_cap:1024};
        let normal=r.run(Path::new("/usr/bin/env"),Path::new("/"),&[],&[],p,&Budget::rpc()).unwrap();
        let path=std::ffi::OsStr::new("/fixture/bin:/usr/bin:/bin");
        let changed=r.run_with_path(Path::new("/usr/bin/env"),Path::new("/"),&[],&[],p,&Budget::rpc(),path).unwrap();
        let mut normal=environment(&normal.stdout);
        let mut changed=environment(&changed.stdout);
        assert_eq!(changed.remove(b"PATH".as_slice()),Some(path.as_bytes().to_vec()));
        normal.remove(b"PATH".as_slice());
        assert_eq!(changed,normal,"run_with_path changed a variable other than PATH");
        assert_eq!(changed.get(b"GIT_CONFIG_GLOBAL".as_slice()),Some(&b"/dev/null".to_vec()));
        clean(&r);
    }
    #[test] fn git_env_probe() {
        let r=Runner::new();let mut p=policy();p.timeout=Duration::from_secs(3);
        let o=r.run(&node(),Path::new("/"),&args("env"),&[],p,&Budget::rpc()).unwrap();
        let v:serde_json::Value=serde_json::from_slice(&o.stdout).unwrap();
        assert_eq!(v,serde_json::json!({"GIT_CONFIG_NOSYSTEM":"1","GIT_CONFIG_GLOBAL":"/dev/null","GIT_ATTR_NOSYSTEM":"1","GIT_TERMINAL_PROMPT":"0"}));
        if std::env::var_os("RUN_GIT_ENV_PROBE").is_some() {assert_eq!(std::env::var("GIT_DIR").unwrap(),"/hostile");}
        clean(&r);
    }
    #[test] fn timeout_keeps_bounded_stderr_diagnostic() {
        let r=Runner::new();let mut p=policy();p.timeout=Duration::from_millis(500);
        let e=r.run(&node(),Path::new("/"),&args("diagnostic-hang"),&[],p,&Budget::rpc()).unwrap_err();
        assert_eq!(e.code,ErrorCode::Timeout);assert!(e.message.contains("fixture diagnostic"));clean(&r);
    }
    #[test] fn writer_error_releases_permit() {
        let r=Runner::new();let mut p=policy();p.timeout=Duration::from_secs(3);
        let e=r.run(&node(),Path::new("/"),&args("unknown"),&vec![65;512*1024],p,&Budget::rpc()).unwrap_err();
        assert_eq!(e.code,ErrorCode::GitFailed);assert!(e.message.contains("stdin write failed"));clean(&r);
    }
    #[test] fn reader_error_keeps_already_read_diagnostic() {
        struct Broken {read:bool}
        impl Read for Broken {fn read(&mut self,b:&mut [u8])->std::io::Result<usize> {if self.read {return Err(std::io::Error::other("fixture pipe failure"));}self.read=true;b[..5].copy_from_slice(b"hello");Ok(5)}}
        let (tx,_rx)=mpsc::channel();let e=reader(Broken {read:false},1024,true,tx).unwrap_err();
        assert_eq!(e.code,ErrorCode::GitFailed);assert!(e.message.contains("hello"));
    }
    #[test] fn invalid_requests_do_not_attempt_a_git_spawn() {
        use crate::test_common::{TestRepo,add_and_scan,root_leaf};
        use crate::types::{DetailsRequest,DiffRequest,LoadHistoryRequest,ObjectFormat};
        use crate::{test_common::TestService as Service,git::DiscoveryEnv};
        let r=Runner::new();
        let service=Service::new(r.clone(),DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]});
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        t.write(b"a",b"two\n");t.commit("two");
        service.bootstrap().unwrap();
        let (snapshot,project_id)=add_and_scan(&service,&t.root).unwrap();
        let leaf=root_leaf(&snapshot);
        let info=service.open_project(&service.begin_open(&project_id,&leaf).unwrap()).unwrap().repo;
        let h=service.history(LoadHistoryRequest::Initial {request_id:"h".into(),repo_id:info.repo_id.clone(),filter_ref_id:None,show_remote_branches:true}).unwrap();
        // Establish a genuinely valid details id/wire state first, so the wrong
        // file binding below is isolated from the details binding.
        let real=service.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:h.commits[0].hash.clone()}).unwrap();
        let attempted=r.state.started.load(Ordering::SeqCst);
        assert!(attempted>0,"a real query must have attempted at least one Git spawn");
        let projects=service.list_projects().unwrap();
        assert!(service.begin_open("unknown-project",&leaf).is_err());
        assert!(service.begin_open(&project_id,"unknown-repository").is_err());
        assert!(service.begin_open(&project_id,&project_id).is_err(),"a parent ID cannot stand in for a leaf ID");
        assert!(service.remove_project("bad/path").is_err());assert!(service.remove_project("unknown-project").is_err());
        assert!(service.reorder_projects(&["unknown-project".into()]).is_err());
        assert_eq!(service.list_projects().unwrap(),projects);
        // Wrong opaque ids, stale query, wrong OID expression, a valid-format OID
        // that is not displayed and bad serde must all stop in the session/contract
        // layer without starting a Git child. The diff cases separately prove the
        // invalid details binding and the invalid file binding.
        assert!(service.history(LoadHistoryRequest::Initial {request_id:"h".into(),repo_id:"wrong-repo".into(),filter_ref_id:None,show_remote_branches:true}).is_err());
        assert!(service.history(LoadHistoryRequest::Refresh {request_id:"h".into(),repo_id:"wrong-repo".into(),filter_ref_id:None,show_remote_branches:true}).is_err());
        assert!(service.history(LoadHistoryRequest::More {request_id:"h".into(),repo_id:info.repo_id.clone(),query_id:"wrong-query".into()}).is_err());
        assert!(service.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:"wrong-query".into(),commit_oid:h.commits[0].hash.clone()}).is_err());
        assert!(service.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:"HEAD~1;rm".into()}).is_err());
        assert!(service.details(DetailsRequest {request_id:"d".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),commit_oid:"0".repeat(40)}).is_err());
        assert!(service.diff(DiffRequest {request_id:"f".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),details_id:"wrong-details".into(),file_id:real.file_changes[0].file_id.clone()}).is_err());
        assert!(service.diff(DiffRequest {request_id:"f".into(),repo_id:info.repo_id.clone(),query_id:h.query_id.clone(),details_id:real.details_id.clone(),file_id:"wrong-file".into()}).is_err());
        assert!(serde_json::from_str::<LoadHistoryRequest>(r#"{"mode":"more","requestId":"r","repoId":"p","queryId":null}"#).is_err());
        assert_eq!(r.state.started.load(Ordering::SeqCst),attempted,"an invalid request attempted a Git spawn");
        service.shutdown();clean(&r);
    }
    #[test] fn repo_names_have_no_repository_effects() {
        use crate::test_common::{RepoSnapshot,TestRepo};
        use crate::types::{GetRepoNamesRequest,ObjectFormat,RepoKey,RepoState};
        use crate::review::repo_key;
        use crate::git::DiscoveryEnv;
        use crate::service::Service;
        let data=TestRepo::empty();
        let t=TestRepo::new(ObjectFormat::Sha1);
        t.write(b"a",b"one\n");t.commit("one");
        t.write(b"b",b"two\n");t.commit("two");
        t.git(&["tag","fixture-tag"]);
        t.write(b"c",b"stash\n");t.git(&["stash","push","-m","fixture-stash"]);
        // A pending import is present but must never be read or trusted here.
        t.write(b".vscode/vscode-git-graph.json",b"{\n    \"exportedAt\": 100\n}\n");
        let pending=t.root.join(".vscode/vscode-git-graph.json");
        let pending_before=std::fs::read(&pending).unwrap();
        let sentinel=t.configure_hostile_helpers();
        let r=Runner::new();
        let service=Service::new(r.clone(),DiscoveryEnv {path:std::env::var_os("PATH"),excluded:vec![]});
        service.bind_data_dir(data.root.clone()).unwrap();
        service.bind_project_tree_paths(data.root.join("project-tree.json"),data.root.join("projects.json")).unwrap();
        service.bootstrap().unwrap();
        let (_snapshot,_project_id)=crate::test_common::add_and_scan(&service,&t.root).unwrap();
        let snapshot=RepoSnapshot::capture(&t);
        let root_hex=repo_key(&t.root);
        let mut state=RepoState::default();state.name=Some("Stored name".into());
        std::fs::write(data.root.join("repo-states.json"),serde_json::to_vec(&serde_json::json!({
            "version":1,"repos":{root_hex.clone():{"state":serde_json::to_value(&state).unwrap(),"lastImportAt":42}}
        })).unwrap()).unwrap();
        let states_before=std::fs::read(data.root.join("repo-states.json")).unwrap();
        let key=RepoKey::new(&root_hex).unwrap();
        let before=r.state.started.load(Ordering::SeqCst);
        let read=|keys:Option<Vec<RepoKey>>| {
            let lease=service.begin_project_operation().unwrap();
            service.get_repo_names(GetRepoNamesRequest {request_id:"names".into(),repo_keys:keys},&lease)
        };
        let valid=read(Some(vec![key.clone()])).unwrap();
        assert_eq!(valid.names[0].name.as_deref(),Some("Stored name"));
        assert!(valid.bindings.is_empty());
        assert_eq!(read(None).unwrap_err().code,ErrorCode::InvalidRequest);
        let empty=read(Some(vec![])).unwrap();
        assert!(empty.names.is_empty()&&empty.bindings.is_empty());
        let unknown=RepoKey::new("2f61").unwrap();
        assert_eq!(read(Some(vec![unknown])).unwrap_err().code,ErrorCode::InvalidRequest);
        assert_eq!(read(Some(vec![RepoKey::new("00").unwrap()])).unwrap_err().code,ErrorCode::InvalidRequest);
        assert_eq!(r.state.started.load(Ordering::SeqCst),before,"name reads must not attempt a Git spawn");
        assert!(!sentinel.exists(),"hostile repository helper ran during a name read");
        assert_eq!(std::fs::read(&pending).unwrap(),pending_before,"a pending import file must stay untouched");
        assert_eq!(std::fs::read(data.root.join("repo-states.json")).unwrap(),states_before,"a name read must not rewrite the store or move lastImportAt");
        assert_eq!(RepoSnapshot::capture(&t),snapshot,"HEAD/index/refs/config/worktree metadata must stay unchanged");
        clean(&r);
    }
    #[test] fn dropped_permit_cannot_orphan_registered_child() {
        let r=Runner::new();
        let child=Arc::new(Mutex::new(command(&node(),Path::new("/"),&args("hang")).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap()));
        let pid=child.lock().unwrap().id();r.state.active.store(1,Ordering::SeqCst);r.state.children.lock().unwrap().insert(0,child.clone());
        drop(Permit {state:r.state.clone(),id:0});
        let live=Command::new("/bin/kill").args(["-0",&pid.to_string()]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success();
        reap(&child); // Clean the fixture even on the expected RED path.
        assert!(!live,"permit drop orphaned a registered child");clean(&r);
    }
}
