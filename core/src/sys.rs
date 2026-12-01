//! Minimal POSIX system-call wrappers shared by the macOS and Linux desktop
//! builds. No crate configuration and no process-environment input: every
//! wrapper validates its arguments and maps errno to `io::Error`. Platform-
//! specific constants and probes live behind explicit target cfgs; all other
//! targets must fail at compile time instead of silently using wrong numbers.
use std::{io,os::{fd::AsRawFd,unix::net::UnixStream}};

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) const O_NOFOLLOW: i32 = libc::O_NOFOLLOW;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("sys O_NOFOLLOW requires target SDK verification");

pub(crate) const SIGTERM: i32 = libc::SIGTERM;
pub(crate) const SIGKILL: i32 = libc::SIGKILL;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signal { Term, Kill }

impl Signal {
    fn number(self) -> i32 { match self { Self::Term => SIGTERM, Self::Kill => SIGKILL } }
}

fn invalid(message: &'static str) -> io::Error { io::Error::new(io::ErrorKind::InvalidInput, message) }

/// Converts and screens a caller-supplied process group id before any signal
/// syscall. Group 0 means "the caller's own group" and group 1 means init; both
/// are dangerous or meaningless for an action group and are rejected. Negative
/// pids cannot be expressed by `u32`, and values above `pid_t::MAX` do not fit.
fn checked_group(pgid: u32) -> io::Result<i32> {
    let pgid = i32::try_from(pgid).map_err(|_| invalid("process group id out of range"))?;
    match pgid {
        0 => Err(invalid("process group 0 targets the caller")),
        1 => Err(invalid("process group 1 targets init")),
        _ => Ok(pgid),
    }
}

/// Sends `sig` to the whole process group. A group that no longer exists is
/// already in the desired state.
pub(crate) fn kill_group(pgid: u32, sig: Signal) -> io::Result<()> {
    let pgid = checked_group(pgid)?;
    // SAFETY: `pgid` and the signal number are plain integers; killpg has no
    // pointer arguments and reports failure through errno only.
    if unsafe { libc::killpg(pgid, sig.number()) } == 0 { return Ok(()); }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) { Ok(()) } else { Err(error) }
}

/// Reports whether the process group still has a member that can receive a
/// signal.
///
/// macOS answers this directly: `killpg(pgid, 0)` succeeds while any member
/// can be signalled, fails with `EPERM` when the only members are zombies
/// (nothing left to terminate), and fails with `ESRCH` once the group is gone.
///
/// Linux signals zombies successfully, so existence alone is not liveness.
/// After a successful `killpg(pgid, 0)`, `/proc` is inspected: any non-zombie
/// member means alive, and a zombie group is only finished when every visible
/// member is single-threaded. A zombie leader may still have live threads, so
/// that state stays on the alive side. If the probe says the group exists but
/// no member is visible (for example a hidepid mount), the probe is repeated
/// and an uncertain state is reported as an error rather than "dead"; callers
/// treat that error as alive. Only `ESRCH` is false.
pub(crate) fn group_alive(pgid: u32) -> io::Result<bool> {
    let pgid = checked_group(pgid)?;
    group_alive_checked(pgid)
}

#[cfg(target_os = "macos")]
fn group_alive_checked(pgid: i32) -> io::Result<bool> {
    // SAFETY: `pgid` is a plain integer and signal 0 only performs the
    // existence/permission check; killpg takes no pointers.
    if unsafe { libc::killpg(pgid, 0) } == 0 { return Ok(true); }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // The caller only asks about a group it spawned and has not reaped, so
        // the id cannot have been recycled: EPERM means zombie-only.
        Some(libc::EPERM) | Some(libc::ESRCH) => Ok(false),
        _ => Err(error),
    }
}

#[cfg(target_os = "linux")]
fn group_alive_checked(pgid: i32) -> io::Result<bool> {
    if !group_exists(pgid)? { return Ok(false); }
    let scan = group_members(pgid)?;
    if scan.visible == 0 {
        // The group can disappear between the probe and the scan (a reaped
        // child), and hidepid mounts can hide every member. Re-probe and make
        // an unexplained existence explicit uncertainty, never a death claim.
        return if group_exists(pgid)? {
            Err(io::Error::other("process group exists but no member is visible in /proc"))
        } else {
            Ok(false)
        };
    }
    Ok(scan.live)
}

#[cfg(target_os = "linux")]
fn group_exists(pgid: i32) -> io::Result<bool> {
    // SAFETY: signal 0 only performs the existence/permission check; killpg
    // takes no pointers.
    if unsafe { libc::killpg(pgid, 0) } == 0 { return Ok(true); }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) { Ok(false) } else { Err(error) }
}

#[cfg(target_os = "linux")]
struct GroupScan { visible: usize, live: bool }

#[cfg(target_os = "linux")]
fn group_members(pgid: i32) -> io::Result<GroupScan> {
    let mut scan = GroupScan { visible: 0, live: false };
    for entry in std::fs::read_dir("/proc")? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
            Err(error) => return Err(error),
        };
        if !entry.file_name().as_encoded_bytes().iter().all(u8::is_ascii_digit) { continue; }
        let directory = entry.path();
        let stat = match std::fs::read(directory.join("stat")) {
            Ok(stat) => stat,
            Err(error) if gone_or_hidden(&error) => continue,
            Err(error) => return Err(error),
        };
        let Some((state, pgrp)) = stat_group(&stat) else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "malformed /proc stat field"));
        };
        if pgrp != pgid { continue; }
        scan.visible += 1;
        if state != b'Z' { scan.live = true; return Ok(scan); }
        // A zombie leader can leave running threads behind (state Z while the
        // thread group is not empty). Only a single-threaded zombie group is
        // finished; an unreadable thread count stays on the alive side because
        // a dead verdict licenses a later SIGKILL.
        match thread_count(&directory) {
            Ok(threads) if threads > 1 => scan.live = true,
            Ok(_) => {}
            Err(_) => scan.live = true,
        }
    }
    Ok(scan)
}

/// Whether reading `/proc/<pid>/stat` failed because that process is not ours
/// to inspect: hidden (hidepid) or already gone. A process listed by
/// `read_dir` can exit and be reaped before its `stat` is read; the open then
/// fails with `ENOENT`, or the read of an already open file with `ESRCH`.
/// A vanished process is not a live member of any group, so the scan skips it
/// instead of turning the whole probe into an uncertain error.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gone_or_hidden(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied)
        || error.raw_os_error() == Some(libc::ESRCH)
}

/// Parses `/proc/<pid>/stat` after the last `)`: the comm field can contain
/// spaces and parentheses, so only the fields after that terminator are stable.
/// Returns `(state, pgrp)`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn stat_group(stat: &[u8]) -> Option<(u8, i32)> {
    let close = stat.iter().rposition(|byte| *byte == b')')?;
    let mut fields = stat[close + 1..].split(|byte| byte.is_ascii_whitespace()).filter(|field| !field.is_empty());
    let state = *fields.next()?.first()?;
    fields.next()?; // ppid
    let pgrp = std::str::from_utf8(fields.next()?).ok()?.parse().ok()?;
    Some((state, pgrp))
}

#[cfg(target_os = "linux")]
fn thread_count(directory: &std::path::Path) -> io::Result<usize> {
    let status = std::fs::read(directory.join("status"))?;
    threads_field(&status).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed /proc status Threads field"))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn threads_field(status: &[u8]) -> Option<usize> {
    status.split(|byte| *byte == b'\n')
        .find_map(|line| line.strip_prefix(b"Threads:"))
        .and_then(|value| std::str::from_utf8(value).ok())
        .and_then(|value| value.trim().parse().ok())
}

/// Effective user id of the process on the other end of a connected socket.
#[cfg(target_os = "macos")]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    let mut uid = 0u32;
    let mut gid = 0u32;
    // SAFETY: both out-pointers reference live, writable `u32` locals for the
    // duration of the call; the fd stays open through the borrowed stream.
    if unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } == 0 { Ok(uid) } else { Err(io::Error::last_os_error()) }
}

/// Effective user id of the process on the other end of a connected socket.
/// Linux reports the peer credentials through `SO_PEERCRED`; the local
/// `ucred` matches the kernel ABI on the targets this crate is allowed to build
/// for (`pid_t`, `uid_t`, `gid_t`).
#[cfg(target_os = "linux")]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    #[repr(C)]
    struct PeerCredential { pid: libc::pid_t, uid: libc::uid_t, gid: libc::gid_t }
    let mut credential = PeerCredential { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<PeerCredential>() as libc::socklen_t;
    // SAFETY: `credential` and `length` are live locals of the expected size;
    // the socket fd stays open through the borrowed stream.
    let result = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut credential as *mut PeerCredential as *mut libc::c_void,
            &mut length,
        )
    };
    if result == 0 { Ok(credential.uid) } else { Err(io::Error::last_os_error()) }
}

pub(crate) fn current_uid() -> u32 {
    // SAFETY: getuid has no arguments and no side effects.
    unsafe { libc::getuid() }
}

/// Reads fresh kernel randomness and returns it as lowercase hex. Each byte
/// becomes two characters, so `n` bytes produce `2n` characters.
pub(crate) fn random_hex(n: usize) -> io::Result<String> {
    use std::io::Read;
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut bytes = vec![0u8; n];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let mut out = String::with_capacity(n.saturating_mul(2));
    for byte in bytes {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }
    Ok(out)
}

/// Observes a child's exit without reaping it. Keeping the leader waitable
/// keeps its pid, and therefore its process group id, reserved so later group
/// signals cannot reach an unrelated group that reused the number.
pub(crate) fn poll_exit(pid: u32) -> io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;
    let pid = i32::try_from(pid).map_err(|_| invalid("pid out of range"))?;
    // SAFETY: siginfo_t is a plain C struct with no Rust-only invariants and
    // zero is its documented empty state; waitid overwrites it on success.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a live, writable struct with the platform's siginfo_t
    // layout; the pid comes from a child spawned by this process.
    let result = unsafe { libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
    if result != 0 {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ECHILD) { Ok(None) } else { Err(error) };
    }
    // WNOHANG reports "no state change yet" as success with si_pid == 0.
    // SAFETY: the accessors only read fields of the struct filled by waitid.
    let observed_pid = unsafe { info.si_pid() };
    if observed_pid == 0 { return Ok(None); }
    // SAFETY: the accessors only read fields of the struct filled by waitid.
    let (code, status) = unsafe { (info.si_code, info.si_status()) };
    let raw = if code == libc::CLD_EXITED { status << 8 } else { status };
    Ok(Some(std::process::ExitStatus::from_raw(raw)))
}

/// Reaps a child previously observed with `poll_exit`. An already reaped child
/// reports success. Bounded so a surprise (e.g. a failed group signal) cannot
/// hang the caller forever.
pub(crate) fn reap(pid: u32) -> io::Result<()> {
    let pid = i32::try_from(pid).map_err(|_| invalid("pid out of range"))?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut status = 0i32;
    loop {
        // SAFETY: `status` is a live, writable i32 and the pid is a child of
        // this process; WNOHANG never blocks.
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid { return Ok(()); }
        if result < 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ECHILD) { Ok(()) } else { Err(error) };
        }
        if std::time::Instant::now() >= deadline { return Err(io::Error::new(io::ErrorKind::TimedOut, "child did not exit")); }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs::OpenOptions, io::{BufRead,BufReader}, os::unix::{fs::symlink,fs::OpenOptionsExt,process::{CommandExt,ExitStatusExt}}, process::{Command,Stdio}, time::{Duration,Instant}};
    use crate::test_common::TestRepo;

    fn wait_gone(pid: &str) -> bool {
        !Command::new("/bin/ps").args(["-p",pid]).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
    }

    #[test]
    fn proc_stat_uses_fields_after_the_last_comment_paren() {
        let stat=b"123 (a b) c) S 1 456 456 0 -1 4194560 100 0 0 0 1 0 0 0 20 0 1 0 99 12345 100 18446744073709551615";
        assert_eq!(stat_group(stat),Some((b'S',456)));
        assert_eq!(stat_group(b"7 (sleep) Z 1 7 7 0 -1"),Some((b'Z',7)));
        for malformed in [b"7 (unterminated".as_slice(),b"7 (ok)".as_slice(),b"7 (ok) S 1 not-a-pgrp".as_slice()] {
            assert_eq!(stat_group(malformed),None,"accepted {malformed:?}");
        }
    }

    #[test]
    fn proc_scan_skips_processes_that_vanish_or_are_hidden() {
        // ESRCH is what reading /proc/<pid>/stat returns once that process was
        // reaped after the open; it must not fail the whole group probe.
        for errno in [libc::ESRCH,libc::ENOENT,libc::EACCES] {
            assert!(gone_or_hidden(&io::Error::from_raw_os_error(errno)),"errno {errno}");
        }
        for errno in [libc::EIO,libc::EINVAL,libc::ENOMEM] {
            assert!(!gone_or_hidden(&io::Error::from_raw_os_error(errno)),"errno {errno}");
        }
    }

    #[test]
    fn proc_threads_field_reads_only_its_own_line() {
        assert_eq!(threads_field(b"Name:\tsh\nState:\tZ (zombie)\nThreads:\t3\n"),Some(3));
        assert_eq!(threads_field(b"Threads:\t1\n"),Some(1));
        assert_eq!(threads_field(b"Threads:\tnot-a-number\n"),None);
        assert_eq!(threads_field(b"Name:\tsh\n"),None);
    }

    #[test]
    fn kill_group_terminates_whole_group() {
        let mut child=Command::new("/bin/sh").args(["-c","/bin/sleep 30 & echo $!; wait"]).process_group(0).stdout(Stdio::piped()).spawn().unwrap();
        let mut line=String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let grandchild=line.trim().to_owned();
        assert!(grandchild.parse::<u32>().is_ok(),"grandchild pid: {grandchild:?}");
        kill_group(child.id(),Signal::Term).unwrap();
        let deadline=Instant::now()+Duration::from_secs(5);
        loop {
            if let Some(status)=child.try_wait().unwrap() {
                assert_eq!(status.signal(),Some(SIGTERM),"group leader must die of SIGTERM, not exit {status:?}");
                break;
            }
            if Instant::now()>=deadline {let _=kill_group(child.id(),Signal::Kill);let _=child.wait();panic!("process group survived SIGTERM");}
            std::thread::sleep(Duration::from_millis(10));
        }
        while !wait_gone(&grandchild) {
            if Instant::now()>=deadline {let _=Command::new("/bin/kill").args(["-9",&grandchild]).status();panic!("grandchild {grandchild} survived group SIGTERM");}
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn kill_group_missing_group_is_ok() {
        let mut child=Command::new("/usr/bin/true").process_group(0).spawn().unwrap();
        let pid=child.id();
        child.wait().unwrap();
        assert!(kill_group(pid,Signal::Term).is_ok());
    }

    #[test]
    fn kill_group_zero_is_invalid() {
        let error=kill_group(0,Signal::Term).unwrap_err();
        assert_eq!(error.kind(),std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn kill_group_one_is_invalid() {
        let error=kill_group(1,Signal::Term).unwrap_err();
        assert_eq!(error.kind(),std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn kill_group_above_i32_is_invalid() {
        let error=kill_group(i32::MAX as u32+1,Signal::Term).unwrap_err();
        assert_eq!(error.kind(),std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn peer_uid_matches_current_uid() {
        let (a,_b)=UnixStream::pair().unwrap();
        assert_eq!(peer_uid(&a).unwrap(),current_uid());
    }

    #[test]
    fn current_uid_matches_id_command() {
        let out=Command::new("/usr/bin/id").arg("-u").output().unwrap();
        assert!(out.status.success());
        let uid:u32=String::from_utf8(out.stdout).unwrap().trim().parse().unwrap();
        assert_eq!(current_uid(),uid);
    }

    #[test]
    fn random_hex_shape() {
        let a=random_hex(32).unwrap();
        let b=random_hex(32).unwrap();
        assert_eq!(a.len(),64);
        assert!(a.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b)));
        assert_ne!(a,b,"two draws must differ");
        assert_eq!(random_hex(8).unwrap().len(),16);
    }

    #[test]
    fn poll_exit_observes_without_reaping_and_reap_finishes() {
        let mut child=Command::new("/bin/sh").args(["-c","exit 7"]).process_group(0).spawn().unwrap();
        let pid=child.id();
        let deadline=Instant::now()+Duration::from_secs(5);
        let status=loop {
            if let Some(status)=poll_exit(pid).unwrap() {break status;}
            assert!(Instant::now()<deadline,"child never exited");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(),Some(7));
        // A second observation still sees the unreaped child, proving WNOWAIT.
        assert_eq!(poll_exit(pid).unwrap().and_then(|s|s.code()),Some(7));
        reap(pid).unwrap();
        assert!(poll_exit(pid).unwrap().is_none(),"reaped child must not report an exit again");
        assert!(reap(pid).is_ok(),"reaping twice is not an error");
        let _=child.wait();
    }

    #[test]
    fn group_alive_sees_live_members_but_not_a_zombie_leader() {
        let mut live=Command::new("/bin/sh").args(["-c","/bin/sleep 30"]).process_group(0).spawn().unwrap();
        let live_pid=live.id();
        assert!(group_alive(live_pid).unwrap(),"a group with a running leader is alive");

        let mut child=Command::new("/usr/bin/true").process_group(0).spawn().unwrap();
        let pid=child.id();
        let deadline=Instant::now()+Duration::from_secs(5);
        while poll_exit(pid).unwrap().is_none() {
            assert!(Instant::now()<deadline,"child never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        // macOS answers EPERM for a group whose only member is a zombie, while
        // Linux signals zombies successfully and must inspect /proc: no member
        // can receive a meaningful signal, so the group is finished even though
        // the unreaped leader still reserves the id.
        assert!(!group_alive(pid).unwrap(),"a zombie-only group cannot receive signals");
        reap(pid).unwrap();
        assert!(!group_alive(pid).unwrap(),"a reaped group is gone");
        let _=child.wait();

        kill_group(live_pid,Signal::Kill).unwrap();
        let _=live.wait();
        // dash (Ubuntu's /bin/sh) forks `sleep` instead of exec'ing it, so the
        // group keeps a member after the shell is reaped until that member has
        // processed SIGKILL; under CPU load that takes a while. Poll the way the
        // exec supervisor does instead of sampling once: an error is the
        // documented "uncertain" answer, which callers treat as alive.
        let deadline=Instant::now()+Duration::from_secs(5);
        loop {
            let state=group_alive(live_pid);
            if matches!(state,Ok(false)) {break;}
            assert!(Instant::now()<deadline,"a SIGKILLed group must stop being signalable, last probe: {state:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn group_alive_reports_a_live_descendant_after_leader_exit() {
        let mut child=Command::new("/bin/sh").args(["-c","/bin/sleep 30 & echo $!; exit 0"]).process_group(0).stdout(Stdio::piped()).spawn().unwrap();
        let pid=child.id();
        let mut line=String::new();
        BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
        let grandchild=line.trim().to_owned();
        let deadline=Instant::now()+Duration::from_secs(5);
        while poll_exit(pid).unwrap().is_none() {
            assert!(Instant::now()<deadline,"leader never exited");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(group_alive(pid).unwrap(),"a live descendant keeps the group signalable");
        kill_group(pid,Signal::Kill).unwrap();
        reap(pid).unwrap();
        while !wait_gone(&grandchild) {
            assert!(Instant::now()<deadline,"descendant survived SIGKILL");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!group_alive(pid).unwrap());
    }

    #[test]
    fn group_alive_zero_is_invalid() {
        assert_eq!(group_alive(0).unwrap_err().kind(),std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn group_alive_one_is_invalid() {
        assert_eq!(group_alive(1).unwrap_err().kind(),std::io::ErrorKind::InvalidInput);
    }

    #[test]
    fn o_nofollow_refuses_symlink() {
        let t=TestRepo::empty();
        std::fs::write(t.root.join("target"),b"content").unwrap();
        symlink("target",t.root.join("link")).unwrap();
        let error=OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(t.root.join("link")).unwrap_err();
        assert_eq!(error.raw_os_error(),Some(libc::ELOOP));
    }
}
