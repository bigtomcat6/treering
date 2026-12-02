mod userenv;
pub use userenv::UserEnv;
use std::{ffi::OsString, path::Path};

/// Cancels one running operation. Cheap to clone; all clones observe the same flag.
#[derive(Clone, Default)]
pub struct CancelToken(std::sync::Arc<std::sync::atomic::AtomicBool>);
impl CancelToken {
    pub fn new() -> Self { Self::default() }
    pub fn cancel(&self) { self.0.store(true, std::sync::atomic::Ordering::SeqCst); }
    pub fn is_cancelled(&self) -> bool { self.0.load(std::sync::atomic::Ordering::SeqCst) }
}

pub(crate) fn check_read_cancel(cancel:Option<&CancelToken>)->Result<(),crate::types::AppError> {
    if cancel.is_some_and(CancelToken::is_cancelled) {
        return Err(crate::session::error(crate::types::ErrorCode::Cancelled,"读取已取消"));
    }
    Ok(())
}

/// Limits one action process. `local()` matches the SP1 defaults.
#[derive(Clone, Copy)]
pub struct OpPolicy { pub timeout: std::time::Duration, pub stdout_cap: usize, pub stderr_cap: usize }
impl OpPolicy {
    pub fn local() -> Self { Self { timeout: std::time::Duration::from_secs(120), stdout_cap: 1024 * 1024, stderr_cap: 256 * 1024 } }
}

#[derive(Debug)]
pub struct OpOutput { pub status: i32, pub stdout: Vec<u8>, pub stderr: Vec<u8> }

use crate::{sys::{self,Signal},types::{AppError,ErrorCode}};
use std::{io::{Read,Write},os::unix::process::{CommandExt,ExitStatusExt},process::{Child,Command,Stdio},sync::{mpsc,Arc,Condvar,Mutex,atomic::{AtomicBool,Ordering}},time::{Duration,Instant}};

fn op_error(code:ErrorCode,message:&str)->AppError {AppError::new("",code,message,true)}
fn cancelled()->AppError {op_error(ErrorCode::Cancelled,"动作已取消")}
fn timed_out()->AppError {op_error(ErrorCode::Timeout,"动作进程超时")}
fn busy()->AppError {op_error(ErrorCode::Busy,"已有动作进程在运行")}
fn stale()->AppError {op_error(ErrorCode::StaleRequest,"动作进程已关闭")}

type Pipes=mpsc::Receiver<Result<Vec<u8>,AppError>>;
fn poll_pipe(rx:&Pipes,slot:&mut Option<Result<Vec<u8>,AppError>>,which:&str) {
    if slot.is_some() {return;}
    match rx.try_recv() {
        Ok(result)=>*slot=Some(result),
        Err(mpsc::TryRecvError::Disconnected)=>*slot=Some(Err(op_error(ErrorCode::GitFailed,which))),
        Err(mpsc::TryRecvError::Empty)=>{},
    }
}

#[derive(Default)]
struct OpState {
    busy:AtomicBool,
    cancelled:AtomicBool,
    // Guarded by this mutex: spawn/shutdown registration and slot release.
    child:Mutex<Option<Arc<Mutex<Child>>>>,
    drained:Condvar,
    #[cfg(test)]
    after_reap:Mutex<Option<Box<dyn FnOnce()+Send>>>,
    #[cfg(test)]
    shutdown_signals:Mutex<Vec<u32>>,
    // Test seam: records groups that reached the post-exit SIGTERM branch, so
    // the clean-exit test can assert "no grace" without a wall-clock bound.
    #[cfg(test)]
    grace_signals:Mutex<Vec<u32>>,
}

/// Single-slot executor for user-environment actions. One process at a time;
/// the child leads its own process group so timeout, cancellation and shutdown
/// can terminate grandchildren instead of only the direct child.
#[derive(Clone,Default)]
pub struct OpRunner {state:Arc<OpState>}

struct OpSlot {state:Arc<OpState>}
impl Drop for OpSlot {
    fn drop(&mut self) {
        // Every exit from `run`, including a panic, must reap the leader and
        // release the single slot. Deregister and reap under the same lock
        // `run`/`shutdown` use, so no observer can signal the pgid after the
        // leader has been reaped and its id released.
        let mut registry=self.state.child.lock().unwrap_or_else(|p|p.into_inner());
        if let Some(child)=registry.take() {
            // A registered child means `run` did not finish its own cleanup
            // (only possible on a panic). The unreaped leader still reserves its
            // pid, so a group SIGKILL cannot hit an unrelated group.
            let pid=child.lock().unwrap_or_else(|p|p.into_inner()).id();
            let _=sys::kill_group(pid,Signal::Kill);
            let _=sys::reap(pid);
        }
        self.state.busy.store(false,Ordering::SeqCst);
        self.state.drained.notify_all();
    }
}

fn reader(mut pipe:impl Read,cap:usize)->Result<Vec<u8>,AppError> {
    let mut bytes=Vec::new();
    let mut block=[0u8;8192];
    loop {
        // At most cap+1 bytes: the extra byte is what proves the limit broke.
        let size=block.len().min(cap.saturating_sub(bytes.len()).saturating_add(1));
        match pipe.read(&mut block[..size]) {
            Ok(0)=>return Ok(bytes),
            Ok(n)=>{
                bytes.extend_from_slice(&block[..n]);
                if bytes.len()>cap {return Err(op_error(ErrorCode::OutputLimit,"动作进程输出超出上限"));}
            },
            Err(e) if e.kind()==std::io::ErrorKind::Interrupted=>continue,
            Err(e)=>return Err(op_error(ErrorCode::GitFailed,&format!("动作进程管道读取失败：{e}"))),
        }
    }
}

fn status_code(status:std::process::ExitStatus)->i32 {
    status.code().unwrap_or_else(||128+status.signal().unwrap_or(0))
}

/// Joins a worker only if it finishes before `deadline`. A pipe reader or
/// writer blocked on a descendant that escaped the process group is detached
/// instead of making `run` hang past its bound. The worker owns only its pipe,
/// so detaching cannot lose data the caller still needs.
fn join_bounded(handle:Option<std::thread::JoinHandle<()>>,deadline:Instant) {
    let Some(handle)=handle else {return;};
    while !handle.is_finished() {
        if Instant::now()>=deadline {return;}
        std::thread::sleep(Duration::from_millis(5));
    }
    let _=handle.join();
}

impl OpRunner {
    pub fn new()->Self {Self::default()}

    /// Stops the running action, escalates to SIGKILL if it ignores SIGTERM,
    /// and waits for the slot to be released. Later runs return `StaleRequest`.
    pub fn shutdown(&self) {
        let mut registry=self.state.child.lock().unwrap_or_else(|p|p.into_inner());
        self.state.cancelled.store(true,Ordering::SeqCst);
        // Signal while holding the registration lock: `run` cannot reap the
        // leader and clear the entry in between, so this signal can only reach
        // the group that was registered here.
        if let Some(child)=registry.as_ref() {
            let pid=child.lock().unwrap_or_else(|p|p.into_inner()).id();
            #[cfg(test)]
            self.state.shutdown_signals.lock().unwrap_or_else(|p|p.into_inner()).push(pid);
            let _=sys::kill_group(pid,Signal::Term);
        }
        let start=Instant::now();
        let mut escalated=false;
        while self.state.busy.load(Ordering::SeqCst) {
            if start.elapsed()>=Duration::from_secs(5) {break;}
            if !escalated&&start.elapsed()>=Duration::from_secs(2) {
                escalated=true;
                if let Some(child)=registry.as_ref() {
                    let pid=child.lock().unwrap_or_else(|p|p.into_inner()).id();
                    #[cfg(test)]
                    self.state.shutdown_signals.lock().unwrap_or_else(|p|p.into_inner()).push(pid);
                    let _=sys::kill_group(pid,Signal::Kill);
                }
            }
            let (guard,_)=self.state.drained.wait_timeout(registry,Duration::from_millis(20)).unwrap_or_else(|p|p.into_inner());
            registry=guard;
        }
    }

    pub fn run(&self,exec:&Path,cwd:&Path,args:&[OsString],env:&UserEnv,input:&[u8],policy:OpPolicy,cancel:&CancelToken)->Result<OpOutput,AppError> {
        self.run_tracked(exec,cwd,args,env,input,policy,cancel).0
    }

    /// Same as `run`, plus whether this call actually spawned a process. A
    /// failure after spawn (shutdown, timeout, cancellation) still reports
    /// `true`; callers must not infer that fact from the error code.
    pub(crate) fn run_tracked(&self,exec:&Path,cwd:&Path,args:&[OsString],env:&UserEnv,input:&[u8],policy:OpPolicy,cancel:&CancelToken)->(Result<OpOutput,AppError>,bool) {
        let mut spawned=false;
        let result=self.run_inner(exec,cwd,args,env,input,policy,cancel,&mut spawned);
        (result,spawned)
    }

    fn run_inner(&self,exec:&Path,cwd:&Path,args:&[OsString],env:&UserEnv,input:&[u8],policy:OpPolicy,cancel:&CancelToken,spawned:&mut bool)->Result<OpOutput,AppError> {
        let _slot={
            let _registry=self.state.child.lock().unwrap_or_else(|p|p.into_inner());
            if self.state.cancelled.load(Ordering::SeqCst) {return Err(stale());}
            if self.state.busy.compare_exchange(false,true,Ordering::SeqCst,Ordering::SeqCst).is_err() {return Err(busy());}
            OpSlot {state:self.state.clone()}
        };
        let deadline=Instant::now()+policy.timeout;
        let mut cmd=Command::new(exec);
        cmd.current_dir(cwd).args(args);
        env.apply(&mut cmd);
        cmd.stdin(if input.is_empty() {Stdio::null()} else {Stdio::piped()}).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        let child={
            // Spawning and shutdown registration share this lock so shutdown
            // cannot miss a child born after the flag was set.
            let mut registry=self.state.child.lock().unwrap_or_else(|p|p.into_inner());
            if self.state.cancelled.load(Ordering::SeqCst) {return Err(stale());}
            if cancel.is_cancelled() {return Err(cancelled());}
            let child=Arc::new(Mutex::new(cmd.spawn().map_err(|e|op_error(ErrorCode::GitUnavailable,&format!("无法启动程序：{e}")))?));
            *spawned=true;
            *registry=Some(child.clone());child
        };
        let pid=child.lock().unwrap_or_else(|p|p.into_inner()).id();
        let (stdout,stderr,stdin)={let mut c=child.lock().unwrap_or_else(|p|p.into_inner());(c.stdout.take().unwrap(),c.stderr.take().unwrap(),c.stdin.take())};
        let (out_tx,out_rx)=mpsc::channel();let (err_tx,err_rx)=mpsc::channel();
        let out_thread=std::thread::spawn(move||{let result=reader(stdout,policy.stdout_cap);let _=out_tx.send(result);});
        let err_thread=std::thread::spawn(move||{let result=reader(stderr,policy.stderr_cap);let _=err_tx.send(result);});
        let write_thread=stdin.map(|mut pipe|{let input=input.to_vec();std::thread::spawn(move||{let _=pipe.write_all(&input);})});

        let mut out_result=None;let mut err_result=None;let mut status=None;let mut failure=None;
        let mut exited=Instant::now();
        loop {
            poll_pipe(&out_rx,&mut out_result,"动作进程标准输出读取线程异常退出");
            poll_pipe(&err_rx,&mut err_result,"动作进程标准错误读取线程异常退出");
            if self.state.cancelled.load(Ordering::SeqCst) {failure=Some(stale());break;}
            if cancel.is_cancelled() {failure=Some(cancelled());break;}
            if Instant::now()>=deadline {failure=Some(timed_out());break;}
            if let Some(Err(e))=out_result.as_ref() {failure=Some(e.clone());break;}
            if let Some(Err(e))=err_result.as_ref() {failure=Some(e.clone());break;}
            // Observe without reaping: the unreaped leader keeps its pid, and
            // therefore the process group id, reserved for group signals below.
            match sys::poll_exit(pid) {
                Ok(Some(s))=>{status=Some(s);exited=Instant::now();break;},
                Ok(None)=>{},
                Err(e)=>{failure=Some(op_error(ErrorCode::GitFailed,&format!("动作进程等待失败：{e}")));break;},
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        // A leader exit does not mean the group is gone: descendants may still
        // run and hold the stdout/stderr pipes, or neither. On a failure
        // terminate at once. On a clean exit let the pipes drain naturally for a
        // moment, but never treat a pipe EOF as proof that the group finished:
        // while any group member can still receive a signal, give it SIGTERM
        // and up to 2 s to clean up, then escalate to SIGKILL. Every phase keeps
        // observing cancellation, shutdown and the deadline.
        let mut term_at=None;
        if failure.is_some() {
            let _=sys::kill_group(pid,Signal::Term);
            term_at=Some(Instant::now());
        }
        let mut killed=false;
        let hard=Instant::now()+Duration::from_secs(5);
        loop {
            poll_pipe(&out_rx,&mut out_result,"动作进程标准输出读取线程异常退出");
            poll_pipe(&err_rx,&mut err_result,"动作进程标准错误读取线程异常退出");
            if status.is_none() {match sys::poll_exit(pid) {Ok(Some(s))=>{status=Some(s);exited=Instant::now();},Ok(None)=>{},Err(_)=>{}}}
            let now=Instant::now();
            if failure.is_none() {
                let late=if self.state.cancelled.load(Ordering::SeqCst) {Some(stale())}
                    else if cancel.is_cancelled() {Some(cancelled())}
                    else if now>=deadline {Some(timed_out())}
                    else {None};
                if let Some(e)=late {
                    failure=Some(e);
                    if term_at.is_none() {let _=sys::kill_group(pid,Signal::Term);term_at=Some(now);}
                }
            }
            let pipes_done=out_result.is_some()&&err_result.is_some();
            let alive=sys::group_alive(pid).unwrap_or(true);
            // Give the group a moment to finish on its own, then stop it. The
            // grace starts at the leader's exit. A group with no signalable
            // member needs nothing — even if a pipe is still open because a
            // descendant left the group, no group signal could reach it.
            if term_at.is_none()&&status.is_some()&&alive&&now.duration_since(exited)>=Duration::from_millis(200) {
                #[cfg(test)]
                self.state.grace_signals.lock().unwrap_or_else(|p|p.into_inner()).push(pid);
                let _=sys::kill_group(pid,Signal::Term);
                term_at=Some(now);
            }
            if let Some(start)=term_at {
                if !killed&&alive&&now.duration_since(start)>=Duration::from_secs(2) {
                    let _=sys::kill_group(pid,Signal::Kill);
                    killed=true;
                }
            }
            if status.is_some()&&pipes_done&&!alive {break;}
            if now>=hard {break;}
            std::thread::sleep(Duration::from_millis(10));
        }
        // Final sweep: only signal a group that can still receive a signal.
        // Sending SIGKILL to an already empty/zombie group would be a needless
        // reference to a pgid we are about to release.
        if sys::group_alive(pid).unwrap_or(true) {let _=sys::kill_group(pid,Signal::Kill);}
        if status.is_none() {
            let deadline=Instant::now()+Duration::from_secs(2);
            loop {
                match sys::poll_exit(pid) {Ok(Some(s))=>{status=Some(s);break;},Ok(None)=>{},Err(_)=>break}
                if Instant::now()>=deadline {break;}
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Reap and deregister while holding the same lock `shutdown` uses to
        // find the child. Doing both under one lock acquisition closes the
        // window where shutdown could still see the entry after the leader's
        // pid (and thus its pgid) was released. If reaping fails the entry is
        // kept so `OpSlot::drop` can retry, and it is still reaped before the
        // entry disappears.
        {
            let mut registry=self.state.child.lock().unwrap_or_else(|p|p.into_inner());
            match sys::reap(pid) {
                Ok(())=>{registry.take();},
                Err(_)=>{},
            };
            #[cfg(test)]
            if let Some(hook)=self.state.after_reap.lock().unwrap_or_else(|p|p.into_inner()).take() {hook();}
        }
        // Join workers that finish before the bound; one still blocked on an
        // escaped descendant is detached rather than hanging this call.
        let join_by=Instant::now()+Duration::from_secs(1);
        join_bounded(Some(out_thread),join_by);
        join_bounded(Some(err_thread),join_by);
        join_bounded(write_thread,join_by);
        let failure=if self.state.cancelled.load(Ordering::SeqCst) {Some(stale())} else {failure.or_else(||match &out_result {Some(Err(e))=>Some(e.clone()),_=>None}).or_else(||match &err_result {Some(Err(e))=>Some(e.clone()),_=>None})};

        if let Some(e)=failure {
            if out_result.as_ref().is_some_and(|r|r.is_err())||err_result.as_ref().is_some_and(|r|r.is_err()) {
                let diagnostic=match &err_result {Some(Err(other)) if other.code!=e.code=>other.message.clone(),_=>String::new()};
                if !diagnostic.is_empty() {return Err(op_error(e.code,&format!("{}：{diagnostic}",e.message)));}
            }
            return Err(e);
        }
        let stdout=out_result.unwrap_or_else(||Err(op_error(ErrorCode::GitFailed,"动作进程标准输出未完成")))?;
        let stderr=err_result.unwrap_or_else(||Err(op_error(ErrorCode::GitFailed,"动作进程标准错误未完成")))?;
        let status=status.ok_or_else(||op_error(ErrorCode::GitFailed,"动作进程状态未知"))?;
        Ok(OpOutput {status:status_code(status),stdout,stderr})
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_common::TestRepo, types::ErrorCode};
    use std::{ffi::OsString, fs, path::Path, process::{Command,Stdio}, time::{Duration,Instant}};

    fn env(t:&TestRepo)->UserEnv {UserEnv::for_test(&t.root,&t.root.join("gitconfig"),Path::new("/usr/bin/git"))}
    fn policy()->OpPolicy {OpPolicy::local()}
    fn sh(script:String)->Vec<OsString> {vec![OsString::from("-c"),OsString::from(script)]}
    fn wait_file(path:&Path)->String {
        let deadline=Instant::now()+Duration::from_secs(5);
        loop {
            if let Ok(bytes)=fs::read(path) {let text=String::from_utf8_lossy(&bytes).trim().to_owned();if !text.is_empty() {return text;}}
            assert!(Instant::now()<deadline,"timed out waiting for {path:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn wait_exists(path:&Path) {
        let deadline=Instant::now()+Duration::from_secs(5);
        while !path.exists() {
            assert!(Instant::now()<deadline,"timed out waiting for {path:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    fn wait_gone(pid:&str) {
        let deadline=Instant::now()+Duration::from_secs(5);
        loop {
            let alive=Command::new("/bin/ps").args(["-p",pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success();
            if !alive {return;}
            assert!(Instant::now()<deadline,"process {pid} survived");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn returns_status_and_output() {
        let t=TestRepo::empty();
        let out=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh("echo out; echo err >&2; exit 3".into()),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,3);
        assert_eq!(out.stdout,b"out\n");
        assert_eq!(out.stderr,b"err\n");
    }

    #[test]
    fn passes_stdin() {
        let t=TestRepo::empty();
        let out=OpRunner::new().run(Path::new("/bin/cat"),&t.root,&[],&env(&t),b"abc",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
        assert_eq!(out.stdout,b"abc");
    }

    #[test]
    fn stdout_over_cap_is_output_limit() {
        let t=TestRepo::empty();
        let mut p=policy();p.stdout_cap=1024;
        let started=Instant::now();
        let error=OpRunner::new().run(Path::new("/usr/bin/yes"),&t.root,&[],&env(&t),b"",p,&CancelToken::new()).unwrap_err();
        assert_eq!(error.code,ErrorCode::OutputLimit);
        assert!(started.elapsed()<Duration::from_secs(5));
    }

    #[test]
    fn stderr_over_cap_is_output_limit() {        let t=TestRepo::empty();
        let mut p=policy();p.stderr_cap=1024;
        let error=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh("exec /usr/bin/yes >&2".into()),&env(&t),b"",p,&CancelToken::new()).unwrap_err();
        assert_eq!(error.code,ErrorCode::OutputLimit);
    }

    #[test]
    fn timeout_kills_group() {
        let t=TestRepo::empty();let pidfile=t.root.join("pid");
        let script=format!("/bin/sleep 30 & echo $! > '{}'; wait",pidfile.display());
        let mut p=policy();p.timeout=Duration::from_millis(500);
        let error=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",p,&CancelToken::new()).unwrap_err();
        assert_eq!(error.code,ErrorCode::Timeout);
        wait_gone(&wait_file(&pidfile));
    }

    #[test]
    fn cancel_kills_group() {
        let t=TestRepo::empty();let pidfile=t.root.join("pid");
        let script=format!("/bin/sleep 30 & echo $! > '{}'; wait",pidfile.display());
        let runner=OpRunner::new();let token=CancelToken::new();
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();let token=token.clone();std::thread::spawn(move||runner.run(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&token))};
        let pid=wait_file(&pidfile);token.cancel();
        assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::Cancelled);
        wait_gone(&pid);
        // The slot must be free again after a cancelled run.
        let out=runner.run(Path::new("/usr/bin/true"),&t.root,&[],&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
    }

    #[test]
    fn signal_status_is_128_plus_signal() {
        let t=TestRepo::empty();
        let out=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh("kill -TERM $$".into()),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,128+15);
    }

    #[test]
    fn ignored_term_escalates_to_kill() {
        let t=TestRepo::empty();let pidfile=t.root.join("pid");
        let script=format!("trap '' TERM; echo $$ > '{}'; exec /bin/sleep 30",pidfile.display());
        let runner=OpRunner::new();let token=CancelToken::new();
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();let token=token.clone();std::thread::spawn(move||runner.run(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&token))};
        let pid=wait_file(&pidfile);let cancelled=Instant::now();token.cancel();
        assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::Cancelled);
        assert!(cancelled.elapsed()>=Duration::from_secs(1),"SIGTERM must be ignored before SIGKILL escalation");
        assert!(cancelled.elapsed()<Duration::from_secs(5),"SIGKILL escalation must finish within 5 s");
        wait_gone(&pid);
    }

    #[test]
    fn concurrent_run_is_busy() {
        let t=TestRepo::empty();let ready=t.root.join("ready");
        let script=format!("touch '{}'; exec /bin/sleep 30",ready.display());
        let runner=OpRunner::new();let token=CancelToken::new();
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();let token=token.clone();std::thread::spawn(move||runner.run(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&token))};
        wait_exists(&ready);
        let busy=runner.run(Path::new("/usr/bin/true"),&t.root,&[],&env(&t),b"",policy(),&CancelToken::new()).unwrap_err();
        assert_eq!(busy.code,ErrorCode::Busy);
        token.cancel();assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::Cancelled);
    }

    #[test]
    fn shutdown_stops_and_rejects() {
        let t=TestRepo::empty();let ready=t.root.join("ready");
        let script=format!("touch '{}'; exec /bin/sleep 30",ready.display());
        let runner=OpRunner::new();
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();std::thread::spawn(move||runner.run(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&CancelToken::new()))};
        wait_exists(&ready);
        runner.shutdown();
        assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::StaleRequest);
        assert_eq!(runner.run(Path::new("/usr/bin/true"),&t.root,&[],&env(&t),b"",policy(),&CancelToken::new()).unwrap_err().code,ErrorCode::StaleRequest);
        runner.shutdown();
    }

    #[test]
    fn tracked_run_reports_a_spawn_even_when_shutdown_interrupts() {
        let t=TestRepo::empty();
        let runner=OpRunner::new();
        let (missing,spawned)=runner.run_tracked(Path::new("/nonexistent/treering-action-process"),&t.root,&[],&env(&t),b"",policy(),&CancelToken::new());
        assert_eq!(missing.unwrap_err().code,ErrorCode::GitUnavailable);
        assert!(!spawned);
        let ready=t.root.join("ready");
        let script=format!("touch '{}'; exec /bin/sleep 30",ready.display());
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();std::thread::spawn(move||runner.run_tracked(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&CancelToken::new()))};
        wait_exists(&ready);
        runner.shutdown();
        let (result,spawned)=worker.join().unwrap();
        assert_eq!(result.unwrap_err().code,ErrorCode::StaleRequest);
        assert!(spawned,"a spawned process interrupted by shutdown must still be tracked as started");
    }

    #[test]
    fn missing_executable_is_git_unavailable() {
        let t=TestRepo::empty();
        let error=OpRunner::new().run(Path::new("/nonexistent/treering-action-process"),&t.root,&[],&env(&t),b"",policy(),&CancelToken::new()).unwrap_err();
        assert_eq!(error.code,ErrorCode::GitUnavailable);
    }

    #[test]
    fn descendant_holding_pipes_is_reaped_after_leader_exit() {
        let t=TestRepo::empty();let pidfile=t.root.join("pid");
        let script=format!("/bin/sleep 30 & echo $! > '{}'; exit 0",pidfile.display());
        let started=Instant::now();
        let out=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
        assert!(started.elapsed()<Duration::from_secs(5),"leader exit must not wait forever for pipe descendants");
        wait_gone(&wait_file(&pidfile));
    }

    #[test]
    fn descendant_ignoring_term_with_pipes_is_killed() {
        let t=TestRepo::empty();let pidfile=t.root.join("pid");
        let script=format!("(trap '' TERM; exec /bin/sleep 30) & echo $! > '{}'; exit 0",pidfile.display());
        let started=Instant::now();
        let out=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
        assert!(started.elapsed()<Duration::from_secs(5),"SIGKILL escalation must bound the wait for pipes held by a TERM-ignoring descendant");
        wait_gone(&wait_file(&pidfile));
    }

    #[test]
    fn executor_type_keeps_the_planned_name() {
        // The spec fixes the public type name; a rename would be a contract
        // change for every later task that names it.
        assert!(std::any::type_name::<OpRunner>().ends_with("::OpRunner"));
    }

    #[test]
    fn clean_exit_without_descendants_does_not_wait_for_a_grace() {
        // The 2 s grace and 200 ms drain must only apply to a group that still
        // has a signalable member; an ordinary command must return at once.
        // A wall-clock bound (150 ms here) is flaky on loaded macOS runners:
        // spawn, pipe readers and scheduling add jitter that can push an
        // innocent run past the limit, so assert the observable property
        // directly instead — the supervisor never entered the post-exit
        // SIGTERM branch.
        let t=TestRepo::empty();
        let runner=OpRunner::new();
        let out=runner.run(Path::new("/bin/sh"),&t.root,&sh("exit 0".into()),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
        assert!(runner.state.grace_signals.lock().unwrap_or_else(|p|p.into_inner()).is_empty(),"a finished group must not be given a termination grace");
    }

    #[test]
    fn descendant_outside_pipes_gets_term_grace_after_leader_exit() {
        // The descendant does not hold the pipes, so pipe EOF is not evidence
        // that the group is finished. It needs 400 ms after SIGTERM to write its
        // cleanup marker; force-killing it on leader exit would lose that.
        let t=TestRepo::empty();
        let script=format!("/bin/sh -c 'trap \": > clean; sleep 0.4; exit 0\" TERM; while :; do sleep 0.05; done' >/dev/null 2>&1 & exit 0");
        let started=Instant::now();
        let out=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",policy(),&CancelToken::new()).unwrap();
        assert_eq!(out.status,0);
        assert!(t.root.join("clean").exists(),"the descendant must receive SIGTERM and finish cleanup before any SIGKILL");
        assert!(started.elapsed()>=Duration::from_millis(400),"the 400 ms cleanup must not be cut short");
        assert!(started.elapsed()<Duration::from_secs(5),"cleanup must stay bounded");
    }

    #[test]
    fn cancel_is_honoured_while_draining_after_leader_exit() {
        // Leader exits immediately; a pipe-holding descendant needs a moment to
        // react to SIGTERM. Cancelling during that drain must still be reported.
        let t=TestRepo::empty();let ready=t.root.join("ready");
        let script=format!("/bin/sh -c 'trap \": > clean; sleep 0.2; exit 0\" TERM; sleep 0.9' & touch '{}'; exit 0",ready.display());
        let runner=OpRunner::new();let token=CancelToken::new();
        let root=t.root.clone();let user_env=env(&t);
        let worker={let runner=runner.clone();let token=token.clone();std::thread::spawn(move||runner.run(Path::new("/bin/sh"),&root,&sh(script),&user_env,b"",policy(),&token))};
        wait_exists(&ready);
        std::thread::sleep(Duration::from_millis(75));token.cancel();
        let cancelled=Instant::now();
        assert_eq!(worker.join().unwrap().unwrap_err().code,ErrorCode::Cancelled);
        assert!(t.root.join("clean").exists(),"cancellation must TERM the group, not just abandon it");
        assert!(cancelled.elapsed()<Duration::from_millis(1500),"cancel must not wait out the natural drain");
    }

    #[test]
    fn timeout_is_honoured_while_draining_after_leader_exit() {
        let t=TestRepo::empty();let ready=t.root.join("ready");
        let script=format!("/bin/sh -c 'trap \": > clean; sleep 0.2; exit 0\" TERM; sleep 0.9' & touch '{}'; exit 0",ready.display());
        let mut p=policy();p.timeout=Duration::from_millis(100);
        let started=Instant::now();
        let error=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",p,&CancelToken::new()).unwrap_err();
        assert_eq!(error.code,ErrorCode::Timeout);
        assert!(t.root.join("clean").exists(),"the deadline must TERM the group, not just return");
        assert!(started.elapsed()<Duration::from_millis(1500),"the deadline must bound the drain phase");
    }

    #[test]
    fn shutdown_cannot_signal_a_reaped_group() {
        // The seam runs after `waitpid` has released the leader's pid but while
        // `run` still holds the registration lock. A concurrent shutdown must
        // block until the entry is gone and then find nothing to signal.
        let t=TestRepo::empty();
        let runner=OpRunner::new();
        let root=t.root.clone();let user_env=env(&t);
        let (entered_tx,entered_rx)=mpsc::channel::<()>();
        let (release_tx,release_rx)=mpsc::channel::<()>();
        {
            let mut hook=runner.state.after_reap.lock().unwrap_or_else(|p|p.into_inner());
            *hook=Some(Box::new(move||{let _=entered_tx.send(());let _=release_rx.recv();}));
        }
        let worker={let runner=runner.clone();std::thread::spawn(move||runner.run(Path::new("/usr/bin/true"),&root,&[],&user_env,b"",OpPolicy::local(),&CancelToken::new()))};
        entered_rx.recv_timeout(Duration::from_secs(5)).expect("run must reach the post-reap window");
        let shutdown_worker={let runner=runner.clone();std::thread::spawn(move||runner.shutdown())};
        // Give shutdown a chance to observe the registry while it is still held.
        std::thread::sleep(Duration::from_millis(75));
        assert!(runner.state.shutdown_signals.lock().unwrap_or_else(|p|p.into_inner()).is_empty(),"shutdown must not signal while the reap is in progress");
        let _=release_tx.send(());
        shutdown_worker.join().unwrap();
        // `shutdown` may legitimately turn the overlapping run into StaleRequest;
        // what must never happen is a signal to the reaped pgid.
        match worker.join().unwrap() {
            Ok(out)=>assert_eq!(out.status,0),
            Err(error)=>assert_eq!(error.code,ErrorCode::StaleRequest),
        }
        assert!(runner.state.shutdown_signals.lock().unwrap_or_else(|p|p.into_inner()).is_empty(),"shutdown must never signal a reaped pgid");
    }

    #[test]
    fn cancelled_before_start_does_not_spawn() {
        let t=TestRepo::empty();let marker=t.root.join("started");
        let token=CancelToken::new();token.cancel();
        let script=format!("touch '{}'",marker.display());
        let error=OpRunner::new().run(Path::new("/bin/sh"),&t.root,&sh(script),&env(&t),b"",policy(),&token).unwrap_err();
        assert_eq!(error.code,ErrorCode::Cancelled);
        assert!(!marker.exists());
    }
}
