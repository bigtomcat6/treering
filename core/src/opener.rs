use std::ffi::{OsStr,OsString};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Child,Command,ExitStatus,Stdio};
use std::sync::{mpsc,Mutex};
use std::time::{Duration,Instant};

use crate::exec::{CancelToken,OpPolicy,OpRunner,UserEnv};
use crate::session::error;
use crate::types::{AppError,ErrorCode};

const OPEN:&str="/usr/bin/open";
const XDG_OPEN:&str="/usr/bin/xdg-open";
const TIMEOUT:Duration=Duration::from_secs(10);
const OUTPUT_CAP:usize=64*1024;
const DIAGNOSTIC_CAP:usize=4096;
const LINUX_OPENS_MAX:usize=16;
const LINUX_PROMPT:Duration=Duration::from_millis(200);
const LINUX_POLL:Duration=Duration::from_millis(10);

/// Desktop-session variables `xdg-open` may need. Everything else, including
/// `BROWSER`, `LD_PRELOAD` and every `GIT_*` variable, is absent.
const LINUX_SESSION_VARS:&[&str]=&[
    "DISPLAY","XAUTHORITY","WAYLAND_DISPLAY","XDG_RUNTIME_DIR","DBUS_SESSION_BUS_ADDRESS",
    "XDG_CURRENT_DESKTOP","XDG_SESSION_TYPE","HOME","XDG_CONFIG_HOME","XDG_CONFIG_DIRS",
];

pub trait Opener: Send + Sync {
    fn open_path(&self,path:&Path,app:Option<&str>)->Result<(),AppError>;
    fn open_url(&self,url:&str)->Result<(),AppError>;
}

pub struct SystemOpener;

pub(crate) fn open_args(target:&OsStr,app:Option<&str>)->Vec<OsString> {
    match app {
        Some(app)=>vec![OsString::from("-a"),OsString::from(app),target.to_owned()],
        None=>vec![target.to_owned()],
    }
}

fn open_env()->UserEnv {
    let mut vars=vec![(OsString::from("PATH"),OsString::from("/usr/bin:/bin"))];
    if let Some(home)=std::env::var_os("HOME") {vars.push((OsString::from("HOME"),home));}
    UserEnv::exact(vars)
}

/// Exact Linux opener environment: a fixed `PATH` plus the desktop-session
/// variables above. It never reads `BROWSER` or a broad user/Git environment.
fn linux_env_from(source:impl IntoIterator<Item=(OsString,OsString)>)->UserEnv {
    let mut vars=vec![(OsString::from("PATH"),OsString::from("/usr/bin:/bin"))];
    for (name,value) in source {
        if value.is_empty() {continue;}
        if !LINUX_SESSION_VARS.iter().any(|allowed|name.as_bytes()==allowed.as_bytes()) {continue;}
        if vars.iter().any(|(seen,_)|seen.as_os_str()==name.as_os_str()) {continue;}
        vars.push((name,value));
    }
    UserEnv::exact(vars)
}

fn linux_open_env()->UserEnv {linux_env_from(std::env::vars_os())}

fn linux_path_arg(path:&Path,app:Option<&str>)->Result<OsString,AppError> {
    if app.is_some() {
        return Err(error(ErrorCode::NotConfigured,"Linux 暂不支持在指定应用中打开文件"));
    }
    if !path.is_absolute() {
        return Err(error(ErrorCode::InvalidRequest,"打开目标必须是绝对路径"));
    }
    Ok(path.as_os_str().to_owned())
}

fn linux_url_arg(url:&str)->Result<OsString,AppError> {
    crate::integrations::url::validate_url(url)?;
    Ok(OsString::from(url))
}

fn diagnostic(bytes:&[u8])->String {
    let mut text=String::from_utf8_lossy(&bytes[..bytes.len().min(DIAGNOSTIC_CAP)]).into_owned();
    if text.len()>DIAGNOSTIC_CAP {
        let mut end=DIAGNOSTIC_CAP;
        while !text.is_char_boundary(end) {end-=1;}
        text.truncate(end);
    }
    text
}

fn run_opener(exec:&Path,args:&[OsString],env:&UserEnv,failure:&str)->Result<(),AppError> {
    let policy=OpPolicy {timeout:TIMEOUT,stdout_cap:OUTPUT_CAP,stderr_cap:OUTPUT_CAP};
    let output=OpRunner::new().run(exec,Path::new("/"),args,env,b"",policy,&CancelToken::new())?;
    if output.status==0 {return Ok(());}
    Err(AppError::new("",ErrorCode::GitFailed,&format!("{failure}：{}",diagnostic(&output.stderr)),true))
}

fn run_open(args:Vec<OsString>)->Result<(),AppError> {
    run_opener(Path::new(OPEN),&args,&open_env(),"无法打开文件")
}

/// Process-wide bound on Linux open requests whose viewer may still be running.
/// A request holds a slot until its direct child exits, so a burst of launches
/// cannot leave an unbounded number of waiters behind.
static LINUX_OPEN_SLOTS:Mutex<usize>=Mutex::new(0);

#[derive(Debug)]
struct LinuxOpenSlot;

impl LinuxOpenSlot {
    fn try_acquire()->Result<Self,AppError> {
        let mut live=LINUX_OPEN_SLOTS.lock().unwrap_or_else(|p|p.into_inner());
        if *live>=LINUX_OPENS_MAX {
            return Err(AppError::new("",ErrorCode::Busy,&format!("打开请求已达上限（{LINUX_OPENS_MAX}）"),true));
        }
        *live+=1;
        Ok(Self)
    }
}

impl Drop for LinuxOpenSlot {
    fn drop(&mut self) {
        let mut live=LINUX_OPEN_SLOTS.lock().unwrap_or_else(|p|p.into_inner());
        *live=live.saturating_sub(1);
    }
}

fn linux_open_error(code:ErrorCode,message:String)->AppError {AppError::new("",code,&message,true)}

fn linux_exit_error(failure:&str,status:ExitStatus)->AppError {
    let detail=match (status.code(),status.signal()) {
        (Some(code),_)=>format!("打开程序退出码 {code}"),
        (None,Some(signal))=>format!("打开程序被信号 {signal} 终止"),
        (None,None)=>String::from("打开程序未正常退出"),
    };
    linux_open_error(ErrorCode::GitFailed,format!("{failure}：{detail}"))
}

/// Linux opener path: unlike `OpRunner`, it never puts the child in a process
/// group and never signals it. `xdg-open` may hand the target to a foreground
/// viewer that outlives the launcher, so killing the launcher's group would
/// close the viewer the user just asked for. A worker waits for and reaps only
/// the direct child after a short prompt window.
fn run_linux_open(exec:&Path,arg:&OsStr,env:&UserEnv,failure:&str)->Result<(),AppError> {
    let slot=LinuxOpenSlot::try_acquire()?;
    // The reaper exists before the child so a successfully spawned launcher is
    // always owned by something. Null stdio avoids pipes that a detached viewer
    // could hold open past the launcher's exit.
    let (tx,rx)=mpsc::channel::<(Child,LinuxOpenSlot)>();
    let worker=std::thread::Builder::new().name("treering-linux-open".into()).spawn(move||{
        if let Ok((mut child,slot))=rx.recv() {
            let _=child.wait();
            drop(slot);
        }
    }).map_err(|error|linux_open_error(ErrorCode::GitUnavailable,format!("{failure}：无法启动打开等待线程：{error}")))?;
    let mut command=Command::new(exec);
    command.current_dir("/").arg(arg);
    env.apply(&mut command);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child=match command.spawn() {
        Ok(child)=>child,
        Err(error)=>{
            drop(tx);
            let _=worker.join();
            return Err(linux_open_error(ErrorCode::GitUnavailable,format!("{failure}：无法启动打开程序：{error}")));
        }
    };
    let deadline=Instant::now()+LINUX_PROMPT;
    loop {
        match child.try_wait() {
            Ok(Some(status))=>{
                drop(tx);
                let _=worker.join();
                return if status.success() {Ok(())} else {Err(linux_exit_error(failure,status))};
            },
            Ok(None)=>{},
            Err(error)=>{
                let failure=linux_open_error(ErrorCode::GitFailed,format!("{failure}：无法获取打开程序状态：{error}"));
                // The launcher may already have opened the target; keep the
                // child alive and let the worker observe its eventual exit.
                let _=tx.send((child,slot));
                return Err(failure);
            },
        }
        let remaining=deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {break;}
        std::thread::sleep(remaining.min(LINUX_POLL));
    }
    match tx.send((child,slot)) {
        Ok(())=>Ok(()),
        Err(mpsc::SendError((child,slot)))=>{
            // Only reachable if the worker ended early (it has no panic path).
            // Never signal a launcher that may own the user's viewer. Dropping
            // a Child neither kills nor reaps it: the launcher keeps running
            // detached and the slot is released here.
            drop((child,slot));
            Ok(())
        }
    }
}

fn run_xdg_open(arg:OsString)->Result<(),AppError> {
    run_linux_open(Path::new(XDG_OPEN),&arg,&linux_open_env(),"无法打开目标")
}

impl Opener for SystemOpener {
    fn open_path(&self,path:&Path,app:Option<&str>)->Result<(),AppError> {
        if cfg!(target_os="linux") {
            return run_xdg_open(linux_path_arg(path,app)?);
        }
        run_open(open_args(path.as_os_str(),app))
    }
    fn open_url(&self,url:&str)->Result<(),AppError> {
        if cfg!(target_os="linux") {
            return run_xdg_open(linux_url_arg(url)?);
        }
        run_open(open_args(OsStr::new(url),None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;
    use std::ffi::{OsStr,OsString};
    use std::sync::MutexGuard;

    /// Serializes tests that inspect the process-wide slot count. Every
    /// production path releases its slot before returning, except one whose
    /// worker is still waiting, so these tests must not overlap each other.
    static SLOT_TEST_LOCK:Mutex<()>=Mutex::new(());

    fn slot_test_lock()->MutexGuard<'static,()> {SLOT_TEST_LOCK.lock().unwrap_or_else(|p|p.into_inner())}

    fn linux_test_env(t:&TestRepo)->UserEnv {
        UserEnv::exact(vec![
            (OsString::from("PATH"),OsString::from("/usr/bin:/bin")),
            (OsString::from("HOME"),t.root.as_os_str().to_owned()),
        ])
    }

    fn slots()->usize {*LINUX_OPEN_SLOTS.lock().unwrap_or_else(|p|p.into_inner())}

    fn process_alive(pid:&str)->bool {
        Command::new("/bin/ps").args(["-p",pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
    }

    fn wait_gone(pid:&str) {
        let deadline=Instant::now()+Duration::from_secs(5);
        while process_alive(pid) {
            assert!(Instant::now()<deadline,"process {pid} was not waited for and reaped");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_slots(want:usize) {
        let deadline=Instant::now()+Duration::from_secs(5);
        while slots()!=want {
            assert!(Instant::now()<deadline,"slot count never became {want}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn wait_text(path:&Path)->String {
        let deadline=Instant::now()+Duration::from_secs(5);
        loop {
            if let Ok(bytes)=std::fs::read(path) {
                let text=String::from_utf8_lossy(&bytes).trim().to_owned();
                if !text.is_empty() {return text;}
            }
            assert!(Instant::now()<deadline,"timed out waiting for {path:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn linux_open_prompt_nonzero_is_git_failed() {
        let _serial=slot_test_lock();
        let t=TestRepo::empty();
        let helper=t.executable(b"failing-open",b"#!/bin/sh\nexit 3\n");
        let error=run_linux_open(&helper,OsStr::new("/tmp/target"),&linux_test_env(&t),"无法打开目标").unwrap_err();
        assert_eq!(error.code,ErrorCode::GitFailed);
        assert!(error.retryable);
        assert_eq!(error.message,"无法打开目标：打开程序退出码 3");
        assert_eq!(slots(),0,"a quick nonzero exit must release its slot");
    }

    #[test]
    fn linux_open_spawn_failure_is_git_unavailable() {
        let _serial=slot_test_lock();
        let t=TestRepo::empty();
        let missing=t.root.join("missing-open-helper");
        let error=run_linux_open(&missing,OsStr::new("/tmp/target"),&linux_test_env(&t),"无法打开目标").unwrap_err();
        assert_eq!(error.code,ErrorCode::GitUnavailable);
        assert!(error.retryable);
        assert!(error.message.starts_with("无法打开目标：无法启动打开程序："),"{}",error.message);
        assert_eq!(slots(),0,"a spawn failure must release its slot");
    }

    #[test]
    fn linux_open_running_child_gets_prompt_success_then_reaped() {
        let _serial=slot_test_lock();
        let t=TestRepo::empty();
        let helper=t.executable(b"running-open",b"#!/bin/sh\necho $$ > \"$1.launcher\"\n/bin/sleep 0.6\nexit 0\n");
        let marker=t.root.join("running");
        let started=Instant::now();
        let result=run_linux_open(&helper,marker.as_os_str(),&linux_test_env(&t),"无法打开目标");
        let elapsed=started.elapsed();
        assert!(result.is_ok(),"a still-running launcher is a successful open");
        assert!(elapsed>=Duration::from_millis(150),"the prompt window must be observed (got {elapsed:?})");
        assert!(elapsed<Duration::from_secs(2),"the caller must not wait for the whole child lifetime (got {elapsed:?})");
        let pid=wait_text(Path::new(&format!("{}.launcher",marker.display())));
        assert!(process_alive(&pid),"the launcher must survive the prompt window, not be killed");
        assert_eq!(slots(),1,"the worker holds the slot while the launcher runs");
        wait_gone(&pid);
        wait_slots(0);
    }

    #[test]
    fn linux_open_foreground_viewer_survives_grace_and_launcher_is_reaped() {
        let _serial=slot_test_lock();
        let t=TestRepo::empty();
        let helper=t.executable(b"viewer-open",b"#!/bin/sh\necho $$ > \"$1.launcher\"\n/bin/sleep 1.5 & echo $! > \"$1.viewer\"\nexit 0\n");
        let marker=t.root.join("viewer");
        let result=run_linux_open(&helper,marker.as_os_str(),&linux_test_env(&t),"无法打开目标");
        assert!(result.is_ok());
        let launcher=wait_text(Path::new(&format!("{}.launcher",marker.display())));
        let viewer=wait_text(Path::new(&format!("{}.viewer",marker.display())));
        wait_gone(&launcher);
        wait_slots(0);
        assert!(process_alive(&viewer),"the foreground viewer must not be killed with the launcher");
        // The old executor signalled the launcher's group 200 ms after its exit.
        // A viewer started by the launcher must still be alive after that grace.
        std::thread::sleep(Duration::from_millis(300));
        assert!(process_alive(&viewer),"the foreground viewer must survive the post-exit grace");
    }

    #[test]
    fn linux_open_slots_are_bounded_at_16_and_released() {
        let _serial=slot_test_lock();
        assert_eq!(slots(),0,"serialized tests must not leave slots behind");
        let mut held=Vec::new();
        for _ in 0..LINUX_OPENS_MAX {held.push(LinuxOpenSlot::try_acquire().unwrap());}
        let busy=LinuxOpenSlot::try_acquire().unwrap_err();
        assert_eq!(busy.code,ErrorCode::Busy);
        assert!(busy.retryable);
        assert!(busy.message.contains(&LINUX_OPENS_MAX.to_string()),"{}",busy.message);
        let _=held.pop();
        let reacquired=LinuxOpenSlot::try_acquire().unwrap();
        drop(reacquired);
        drop(held);
        assert_eq!(slots(),0,"every released slot must be reusable");
        let again=LinuxOpenSlot::try_acquire().unwrap();
        drop(again);
        assert_eq!(slots(),0);
    }

    #[test]
    fn open_args_never_start_with_dash() {
        assert_eq!(open_args(OsStr::new("/r/-x y.txt"),None),vec![OsString::from("/r/-x y.txt")]);
        assert_eq!(open_args(OsStr::new("/r/a"),Some("TextEdit")),vec![OsString::from("-a"),OsString::from("TextEdit"),OsString::from("/r/a")]);
    }

    #[test]
    fn system_open_env_is_exact() {
        let env=open_env();
        assert_eq!(env.var("PATH"),Some(OsStr::new("/usr/bin:/bin")));
        let home=std::env::var_os("HOME");
        assert_eq!(env.var("HOME"),home.as_deref());
        assert_eq!(env.vars().len(),1+usize::from(home.is_some()));
    }

    #[test]
    fn linux_named_app_is_not_configured() {
        let err=linux_path_arg(Path::new("/r/a.txt"),Some("TextEdit")).unwrap_err();
        assert_eq!(err.code,ErrorCode::NotConfigured);
        assert_eq!(err.message,"Linux 暂不支持在指定应用中打开文件");
        assert!(!err.retryable);
    }

    #[test]
    fn linux_path_is_one_absolute_argument() {
        assert_eq!(linux_path_arg(Path::new("/r/-x y.txt"),None).unwrap(),OsString::from("/r/-x y.txt"));
        let err=linux_path_arg(Path::new("relative"),None).unwrap_err();
        assert_eq!(err.code,ErrorCode::InvalidRequest);
        assert_eq!(err.message,"打开目标必须是绝对路径");
        assert_eq!(linux_path_arg(Path::new(""),None).unwrap_err().code,ErrorCode::InvalidRequest);
    }

    #[test]
    fn linux_url_is_validated_and_one_argument() {
        let url="https://h/x?a=1&b=%23";
        assert_eq!(linux_url_arg(url).unwrap(),OsString::from(url));
        for bad in ["javascript:alert(1)","https:///x","file:///etc/passwd","https://h/a b",""] {
            assert_eq!(linux_url_arg(bad).unwrap_err().code,ErrorCode::InvalidRequest,"invalid URL accepted: {bad:?}");
        }
    }

    #[test]
    fn linux_open_env_is_narrow() {
        let env=linux_env_from(vec![
            (OsString::from("PATH"),OsString::from("/evil")),
            (OsString::from("BROWSER"),OsString::from("/evil/browser")),
            (OsString::from("LD_PRELOAD"),OsString::from("/evil/lib.so")),
            (OsString::from("GIT_DIR"),OsString::from("/evil")),
            (OsString::from("SSH_AUTH_SOCK"),OsString::from("/evil/sock")),
            (OsString::from("XDG_DATA_HOME"),OsString::from("/evil/data")),
            (OsString::from("DISPLAY"),OsString::from(":1")),
            (OsString::from("XAUTHORITY"),OsString::from("/home/u/.Xauthority")),
            (OsString::from("WAYLAND_DISPLAY"),OsString::from("wayland-0")),
            (OsString::from("XDG_RUNTIME_DIR"),OsString::from("/run/user/1000")),
            (OsString::from("DBUS_SESSION_BUS_ADDRESS"),OsString::from("unix:path=/run/user/1000/bus")),
            (OsString::from("XDG_CURRENT_DESKTOP"),OsString::from("GNOME")),
            (OsString::from("XDG_SESSION_TYPE"),OsString::from("wayland")),
            (OsString::from("HOME"),OsString::from("/home/u")),
            (OsString::from("XDG_CONFIG_HOME"),OsString::from("/home/u/.config")),
            (OsString::from("XDG_CONFIG_DIRS"),OsString::from("/etc/xdg")),
            (OsString::from("EMPTY"),OsString::new()),
        ]);
        let want=vec![
            (OsString::from("PATH"),OsString::from("/usr/bin:/bin")),
            (OsString::from("DISPLAY"),OsString::from(":1")),
            (OsString::from("XAUTHORITY"),OsString::from("/home/u/.Xauthority")),
            (OsString::from("WAYLAND_DISPLAY"),OsString::from("wayland-0")),
            (OsString::from("XDG_RUNTIME_DIR"),OsString::from("/run/user/1000")),
            (OsString::from("DBUS_SESSION_BUS_ADDRESS"),OsString::from("unix:path=/run/user/1000/bus")),
            (OsString::from("XDG_CURRENT_DESKTOP"),OsString::from("GNOME")),
            (OsString::from("XDG_SESSION_TYPE"),OsString::from("wayland")),
            (OsString::from("HOME"),OsString::from("/home/u")),
            (OsString::from("XDG_CONFIG_HOME"),OsString::from("/home/u/.config")),
            (OsString::from("XDG_CONFIG_DIRS"),OsString::from("/etc/xdg")),
        ];
        assert_eq!(env.vars(),want.as_slice());
        for absent in ["BROWSER","LD_PRELOAD","GIT_DIR","SSH_AUTH_SOCK","XDG_DATA_HOME","EMPTY"] {
            assert_eq!(env.var(absent),None,"{absent} must not be inherited");
        }
    }

    #[test]
    fn linux_opener_uses_fixed_xdg_open() {
        assert_eq!(XDG_OPEN,"/usr/bin/xdg-open");
    }

    #[test]
    fn failure_diagnostic_is_at_most_4096_bytes() {
        let bytes=vec![0xff_u8;DIAGNOSTIC_CAP+100];
        let text=diagnostic(&bytes);
        assert!(text.len()<=DIAGNOSTIC_CAP);
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());
    }
}
