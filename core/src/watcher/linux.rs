//! Linux repository notifications backed by a hand-written inotify loop.
//!
//! Watched roots are resolved once from `/` through `O_NOFOLLOW` components and
//! then traversed through held directory descriptors. Descent never uses a
//! user-controlled path, so replacing an ancestor with a symlink cannot move a
//! watch outside the repository. Event names are forwarded as raw bytes.

use crate::types::{AppError, ErrorCode};
use std::{
    collections::HashMap,
    ffi::{c_int, c_void, CStr, CString, OsStr, OsString},
    fs, io,
    mem,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd},
        unix::ffi::{OsStrExt, OsStringExt},
    },
    path::{Path, PathBuf},
    ptr,
    sync::mpsc::Sender,
    thread::{self, JoinHandle},
};

const READ_BUFFER_BYTES: usize = 64 * 1024;
const REBUILD_RETRY_MS: c_int = 250;
const DIR_FLAGS: c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// Directory events that can change the repository snapshot. All watch targets
/// are already verified real directories held by this process; watches are
/// installed through `/proc/self/fd/<fd>` because inotify has no fd-based API.
/// That alias is a magic symlink, so `IN_DONT_FOLLOW` must not be used here.
const WATCH_MASK: u32 = libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MODIFY
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_EXCL_UNLINK;

fn unavailable(message: &str) -> AppError {
    AppError::new("", ErrorCode::RepoUnavailable, message, false)
}

/// Owns one generation of the reader's inotify watches.
struct Inotify {
    fd: c_int,
}

impl Inotify {
    fn new() -> io::Result<Self> {
        // SAFETY: the call takes only flag integers and returns an owned fd or
        // -1 with errno; no pointers are involved.
        let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self { fd })
        }
    }

    fn fd(&self) -> c_int { self.fd }
}

impl Drop for Inotify {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: this is the descriptor created by `inotify_init1` and it
            // is not exposed after this point.
            unsafe { libc::close(self.fd) };
            self.fd = -1;
        }
    }
}

pub(super) struct EventStream {
    wake: c_int,
    thread: Option<JoinHandle<()>>,
}

impl EventStream {
    pub(super) fn start(paths: &[PathBuf], sender: Sender<PathBuf>) -> Result<Self, AppError> {
        if paths.is_empty() {
            return Err(unavailable("没有可监听的仓库路径"));
        }

        let inotify = Inotify::new()
            .map_err(|error| unavailable(&format!("无法创建 inotify 实例：{error}")))?;
        let watches = register_roots(inotify.fd(), paths)
            .map_err(|error| unavailable(&format!("无法监听仓库路径：{error}")))?;
        // SAFETY: `eventfd` takes plain integers and returns an owned fd or -1
        // with errno; no pointers are involved.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if wake < 0 {
            return Err(unavailable(&format!(
                "无法创建监听唤醒句柄：{}",
                io::Error::last_os_error()
            )));
        }

        let roots: Vec<PathBuf> = paths.to_vec();
        let spawned = thread::Builder::new()
            .name("treering-repo-inotify".into())
            .spawn(move || read_events(Some(inotify), wake, roots, watches, sender));
        match spawned {
            Ok(thread) => Ok(Self { wake, thread: Some(thread) }),
            Err(error) => {
                // SAFETY: the reader thread was never started, so this failure
                // path still owns the wake fd.
                unsafe { libc::close(wake) };
                Err(unavailable(&format!("无法启动监听线程：{error}")))
            }
        }
    }

    pub(super) fn stop(&mut self) {
        if self.wake >= 0 {
            // Wake the reader out of `poll`. The reader owns the native
            // inotify fd, so an overflow rebuild can swap it without touching
            // this stop path; joining still guarantees no fd is closed under a
            // running reader.
            let one = 1_u64;
            // SAFETY: `wake` is the live eventfd owned by `self` and `one` is
            // an aligned initialized `u64`; the writer only signals the fd.
            unsafe {
                libc::write(
                    self.wake,
                    ptr::addr_of!(one).cast::<c_void>(),
                    mem::size_of::<u64>(),
                )
            };
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        if self.wake >= 0 {
            // SAFETY: the reader thread has been joined, so nothing can use
            // this fd after it is closed.
            unsafe { libc::close(self.wake) };
            self.wake = -1;
        }
    }
}

impl Drop for EventStream {
    fn drop(&mut self) { self.stop(); }
}

fn read_events(
    mut reader: Option<Inotify>,
    wake: c_int,
    roots: Vec<PathBuf>,
    mut watches: HashMap<c_int, PathBuf>,
    sender: Sender<PathBuf>,
) {
    let mut ignored = HashMap::new();
    let mut buffer = vec![0_u8; READ_BUFFER_BYTES];
    let mut fds = [
        libc::pollfd { fd: -1, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: wake, events: libc::POLLIN, revents: 0 },
    ];
    loop {
        // With no valid watch generation, poll only the stop fd between retries.
        let fd = reader.as_ref().map_or(-1, Inotify::fd);
        let timeout = if fd < 0 { REBUILD_RETRY_MS } else { -1 };
        fds[0].fd = fd;
        fds[0].revents = 0;
        fds[1].revents = 0;
        // SAFETY: `fds` points at two initialized `pollfd` values and the
        // count matches the slice.
        let ready = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return;
        }
        if fds[1].revents != 0 {
            return;
        }
        if fd < 0 {
            let Ok(fresh) = Inotify::new() else { continue; };
            let Ok(fresh_watches) = register_roots(fresh.fd(), &roots) else { continue; };
            reader = Some(fresh);
            watches = fresh_watches;
            // Changes made during the retry gap may not have produced events.
            send_roots(&roots, &sender);
            continue;
        }
        if fds[0].revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
            return;
        }
        if fds[0].revents & libc::POLLIN == 0 {
            continue;
        }

        // The fd is non-blocking; one read per poll keeps the wake fd
        // responsive even while the repository emits a long burst of events.
        // SAFETY: the buffer is writable for its full length and the inotify
        // fd is live for the duration of this call.
        let count = unsafe {
            libc::read(fd, buffer.as_mut_ptr().cast::<c_void>(), buffer.len())
        };
        if count < 0 {
            let error = io::Error::last_os_error();
            match error.kind() {
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock => continue,
                _ => return,
            }
        }
        if count == 0 {
            continue;
        }
        let bytes = &buffer[..count as usize];
        process_events(&mut reader, bytes, &roots, &mut watches, &mut ignored, &sender);
    }
}

fn process_events(
    reader: &mut Option<Inotify>,
    bytes: &[u8],
    roots: &[PathBuf],
    watches: &mut HashMap<c_int, PathBuf>,
    ignored: &mut HashMap<c_int, u32>,
    sender: &Sender<PathBuf>,
) {
    let Some(inotify) = reader.as_ref().map(Inotify::fd) else { return; };
    let header = mem::size_of::<libc::inotify_event>();
    let mut offset = 0;
    while offset + header <= bytes.len() {
        // SAFETY: `offset + header` is within the read buffer; the kernel
        // writes `inotify_event` headers at naturally aligned offsets and
        // `read_unaligned` also tolerates the byte slice's alignment.
        let event = unsafe {
            ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<libc::inotify_event>())
        };
        let name_len = event.len as usize;
        let Some(end) = offset.checked_add(header).and_then(|start| start.checked_add(name_len)) else {
            return;
        };
        if end > bytes.len() {
            return;
        }
        if event.mask & libc::IN_Q_OVERFLOW != 0 {
            // Lost events may leave watches on moved-out inodes. Drop the old
            // fd and free its quota before any replacement attempt, even if it fails.
            drop(reader.take());
            watches.clear();
            ignored.clear();
            send_roots(roots, sender);
            return;
        }
        let name = &bytes[offset + header..end];
        handle_event(inotify, &event, name, roots, watches, ignored, sender);
        offset = end;
    }
}

fn send_roots(roots: &[PathBuf], sender: &Sender<PathBuf>) {
    for root in roots {
        let _ = sender.send(root.clone());
    }
}

fn handle_event(
    inotify: c_int,
    event: &libc::inotify_event,
    name: &[u8],
    roots: &[PathBuf],
    watches: &mut HashMap<c_int, PathBuf>,
    ignored: &mut HashMap<c_int, u32>,
    sender: &Sender<PathBuf>,
) {
    if event.mask & libc::IN_IGNORED != 0 {
        // A watch descriptor freed by an explicit removal can be reused by a
        // newer watch before its queued IN_IGNORED is read. Consume the
        // expected notification without touching the live mapping. An
        // unexpected IN_IGNORED (for example after an unmount) is stale.
        if let Some(pending) = ignored.get_mut(&event.wd) {
            *pending = pending.saturating_sub(1);
            if *pending == 0 {
                ignored.remove(&event.wd);
            }
        } else {
            watches.remove(&event.wd);
        }
        return;
    }
    let Some(base) = watches.get(&event.wd).cloned() else {
        return;
    };
    let name_len = name.iter().position(|byte| *byte == 0).unwrap_or(name.len());
    let path = if name_len == 0 {
        base
    } else {
        base.join(OsStr::from_bytes(&name[..name_len]))
    };
    let is_dir = event.mask & libc::IN_ISDIR != 0;

    if is_dir && event.mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
        // A moved-out directory keeps its inode watches in this namespace, so
        // stop them explicitly before they can report the old path.
        remove_tree(inotify, watches, ignored, &path);
    }
    if is_dir && event.mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
        // New and moved-in subtrees may already contain descendants, so add
        // the whole subtree rather than only the reported directory.
        add_tree(inotify, &path, watches);
    }
    if event.mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_UNMOUNT) != 0 {
        // For a child directory the parent's DELETE/MOVED_FROM event already
        // removed the watch. `MOVE_SELF` follows parent rename events and may
        // carry a descriptor that has already been reused for the new path, so
        // only drop a watch that is a root or whose mapped path is gone.
        let watched_root = roots.iter().any(|root| root == &path);
        if watched_root || !is_real_dir(&path) {
            forget_watch(inotify, event.wd, watches, ignored);
        }
    }

    let _ = sender.send(path);
}

fn register_roots(inotify: c_int, roots: &[PathBuf]) -> io::Result<HashMap<c_int, PathBuf>> {
    let mut watches = HashMap::new();
    let mut dirs = Vec::with_capacity(roots.len());
    // Reserve watches for all required roots before optional descendants use quota.
    for root in roots {
        let (dir, logical) = open_root(root)?;
        add_dir_watch(inotify, dir.as_fd(), &logical, &mut watches)?;
        dirs.push((dir, logical));
    }
    for (dir, logical) in dirs {
        scan_tree(inotify, dir, &logical, &mut watches);
    }
    Ok(watches)
}

fn add_tree(inotify: c_int, root: &Path, watches: &mut HashMap<c_int, PathBuf>) {
    if let Ok((dir, logical)) = open_root(root) {
        if add_dir_watch(inotify, dir.as_fd(), &logical, watches).is_ok() {
            scan_tree(inotify, dir, &logical, watches);
        }
    }
}

/// Best-effort recursive watch installation. Root failures are handled by
/// `register_roots`; nested failures are tolerated so one unreadable or limited
/// subtree does not discard the watches already installed.
struct ScanFrame {
    dir: OwnedFd,
    logical: PathBuf,
    names: Vec<OsString>,
    next: usize,
}

fn scan_tree(
    inotify: c_int,
    root: OwnedFd,
    root_path: &Path,
    watches: &mut HashMap<c_int, PathBuf>,
) {
    let Ok(names) = read_entries(root.as_fd()) else {
        return;
    };
    let mut pending = vec![ScanFrame { dir: root, logical: root_path.to_path_buf(), names, next: 0 }];
    while !pending.is_empty() {
        let (child, child_path) = {
            let Some(frame) = pending.last_mut() else {
                break;
            };
            if frame.next >= frame.names.len() {
                pending.pop();
                continue;
            }
            let name = frame.names[frame.next].clone();
            frame.next += 1;
            let Ok(child) = open_child(frame.dir.as_fd(), &name) else {
                // Not a real directory (symlink, file, deleted entry, or a
                // directory that lost its race); never descend through it.
                continue;
            };
            (child, frame.logical.join(&name))
        };
        match add_dir_watch(inotify, child.as_fd(), &child_path, watches) {
            Ok(()) => {
                if let Ok(names) = read_entries(child.as_fd()) {
                    pending.push(ScanFrame { dir: child, logical: child_path, names, next: 0 });
                }
            }
            Err(error) if resource_limit(&error) => return,
            Err(_) => {}
        }
    }
}

/// Resolve an already-canonical absolute root from `/` one component at a
/// time. `O_PATH` needs only search permission to traverse ancestors, and
/// `O_NOFOLLOW | O_DIRECTORY` rejects symlinks and non-directories.
fn open_root(root: &Path) -> io::Result<(OwnedFd, PathBuf)> {
    if !root.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch root must be absolute",
        ));
    }
    let bytes = root.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "watch root contains NUL",
        ));
    }
    let mut dir = open_dir_at(libc::AT_FDCWD, c"/", libc::O_PATH)?;
    for component in bytes.split(|byte| *byte == b'/') {
        if component.is_empty() || component == b"." {
            continue;
        }
        if component == b".." {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "watch root contains a parent component",
            ));
        }
        let name = CString::new(component).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "watch root contains NUL")
        })?;
        dir = open_dir_at(dir.as_raw_fd(), &name, libc::O_PATH)?;
    }
    Ok((dir, root.to_path_buf()))
}

fn open_dir_at(dir: c_int, name: &CStr, access: c_int) -> io::Result<OwnedFd> {
    // SAFETY: `name` is a live NUL-terminated string and `dir` is either a
    // live directory fd or AT_FDCWD; the returned fd is owned on success.
    let fd = unsafe { libc::openat(dir, name.as_ptr(), DIR_FLAGS | access) };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: `fd` is a freshly opened owned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }
}

fn open_child(dir: BorrowedFd<'_>, name: &OsStr) -> io::Result<OwnedFd> {
    let name = CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "entry name contains NUL"))?;
    open_dir_at(dir.as_raw_fd(), &name, libc::O_PATH)
}

fn read_entries(dir: BorrowedFd<'_>) -> io::Result<Vec<OsString>> {
    let duplicate = open_dir_at(dir.as_raw_fd(), c".", libc::O_RDONLY)?;
    // SAFETY: `duplicate` is a live directory fd and `fdopendir` either takes
    // ownership of it on success or leaves it with the caller on failure.
    let stream = unsafe { libc::fdopendir(duplicate.as_raw_fd()) };
    if stream.is_null() {
        return Err(io::Error::last_os_error());
    }
    // `stream` owns the descriptor now; `closedir` will close it.
    let _ = duplicate.into_raw_fd();
    let mut entries = Vec::new();
    loop {
        // SAFETY: `stream` is the live DIR created above; errno is thread-local.
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            let error = unsafe { *libc::__errno_location() };
            // SAFETY: `stream` is still owned here and is not used afterwards.
            unsafe { libc::closedir(stream) };
            return if error == 0 {
                Ok(entries)
            } else {
                Err(io::Error::from_raw_os_error(error))
            };
        }
        // SAFETY: `readdir` returned a live entry whose `d_name` is a
        // NUL-terminated name valid until the next call on this stream.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        let bytes = name.to_bytes();
        if bytes == b"." || bytes == b".." {
            continue;
        }
        entries.push(OsString::from_vec(bytes.to_vec()));
    }
}

fn add_dir_watch(
    inotify: c_int,
    dir: BorrowedFd<'_>,
    logical: &Path,
    watches: &mut HashMap<c_int, PathBuf>,
) -> io::Result<()> {
    let alias = CString::new(format!("/proc/self/fd/{}", dir.as_raw_fd()))
        .expect("fd alias has no NUL");
    // SAFETY: the alias resolves to the verified directory descriptor held by
    // the caller. Following this intentional magic link is the only way to
    // install an inode watch without reopening a user-controlled path.
    let wd = unsafe { libc::inotify_add_watch(inotify, alias.as_ptr(), WATCH_MASK) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    watches.insert(wd, logical.to_path_buf());
    Ok(())
}

fn remove_tree(
    inotify: c_int,
    watches: &mut HashMap<c_int, PathBuf>,
    ignored: &mut HashMap<c_int, u32>,
    base: &Path,
) {
    let doomed: Vec<c_int> = watches
        .iter()
        .filter(|(_, path)| path.as_path() == base || path.starts_with(base))
        .map(|(wd, _)| *wd)
        .collect();
    for wd in doomed {
        forget_watch(inotify, wd, watches, ignored);
    }
}

/// Drop a watch and remember that one IN_IGNORED notification belongs to this
/// removal. The count prevents a later `IN_IGNORED` for a reused watch
/// descriptor from deleting the mapping of the newer watch.
fn forget_watch(
    inotify: c_int,
    wd: c_int,
    watches: &mut HashMap<c_int, PathBuf>,
    ignored: &mut HashMap<c_int, u32>,
) {
    watches.remove(&wd);
    remember_ignored(ignored, wd);
    // SAFETY: the wd was returned by `inotify_add_watch` on this live fd.
    // Removal can race with automatic removal (for example a deleted
    // directory); EINVAL is harmless because the watch is already gone and
    // the kernel has already queued the matching IN_IGNORED.
    unsafe { libc::inotify_rm_watch(inotify, wd) };
}

fn remember_ignored(ignored: &mut HashMap<c_int, u32>, wd: c_int) {
    let pending = ignored.entry(wd).or_insert(0);
    *pending = pending.saturating_add(1);
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

fn resource_limit(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOSPC | libc::EMFILE | libc::ENFILE | libc::ENOMEM)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            atomic::{AtomicU64, Ordering},
            mpsc,
        },
        time::Duration,
    };

    static NEXT: AtomicU64 = AtomicU64::new(0);

    struct Temp { root: PathBuf }

    impl Temp {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "treering-linux-watcher-{}-{}-{tag}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { root: fs::canonicalize(path).unwrap() }
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    fn overflow_event() -> Vec<u8> {
        let mut bytes = vec![0_u8; mem::size_of::<libc::inotify_event>()];
        // SAFETY: the vector is writable for at least the inotify header, and
        // the offsets come from the libc struct layout.
        unsafe {
            ptr::write_unaligned(bytes.as_mut_ptr().cast::<i32>(), -1);
            ptr::write_unaligned(
                bytes
                    .as_mut_ptr()
                    .add(mem::offset_of!(libc::inotify_event, mask))
                    .cast::<u32>(),
                libc::IN_Q_OVERFLOW,
            );
        }
        bytes
    }

    fn read_event(fd: c_int, wait: Duration) -> Option<(c_int, u32)> {
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let millis = wait.as_millis().min(i32::MAX as u128) as c_int;
        // SAFETY: `poll` points at one initialized descriptor.
        if unsafe { libc::poll(&mut poll, 1, millis) } <= 0 {
            return None;
        }
        let mut buffer = [0_u8; 4096];
        // SAFETY: the buffer is writable and the fd is alive.
        let count = unsafe { libc::read(fd, buffer.as_mut_ptr().cast::<c_void>(), buffer.len()) };
        if count < mem::size_of::<libc::inotify_event>() as isize {
            return None;
        }
        // SAFETY: the kernel wrote at least one complete header into `buffer`.
        let event = unsafe { ptr::read_unaligned(buffer.as_ptr().cast::<libc::inotify_event>()) };
        Some((event.wd, event.mask))
    }

    fn drain(fd: c_int) {
        while read_event(fd, Duration::from_millis(30)).is_some() {}
    }

    #[test]
    fn overflow_discards_moved_out_inode_and_retries_missing_root() {
        let temp = Temp::new("overflow");
        let root = temp.root.join("root");
        let metadata = temp.root.join("metadata");
        let outside = temp.root.join("outside");
        fs::create_dir_all(root.join("old/deep")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir(&metadata).unwrap();

        let roots = vec![root.clone(), metadata.clone()];
        let reader = Inotify::new().unwrap();
        let mut watches = register_roots(reader.fd(), &roots).unwrap();
        let mut reader = Some(reader);

        // The old inode moves outside while the old path is occupied by a new
        // directory. A retained watch would keep reporting the old inode under
        // the new path, and would keep watching outside the repository.
        fs::rename(root.join("old"), outside.join("old")).unwrap();
        let replacement = root.join("old");
        fs::create_dir(&replacement).unwrap();
        fs::remove_dir(&metadata).unwrap();

        let mut ignored = HashMap::from([(1, 1)]);
        let (sender, receiver) = mpsc::channel();
        process_events(
            &mut reader,
            &overflow_event(),
            &roots,
            &mut watches,
            &mut ignored,
            &sender,
        );
        assert!(reader.is_none(), "discard the old fd before attempting recovery");
        assert!(watches.is_empty() && ignored.is_empty());
        assert_eq!(receiver.try_recv().unwrap(), root);
        assert_eq!(receiver.try_recv().unwrap(), metadata);

        let _stream = spawn_retrying_reader(roots, sender);
        let wait = Duration::from_secs(2);
        assert_eq!(
            receiver.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "no replacement is active while a required root is missing"
        );
        fs::create_dir(&metadata).unwrap();
        assert_eq!(receiver.recv_timeout(wait).unwrap(), root);
        assert_eq!(receiver.recv_timeout(wait).unwrap(), metadata);

        let file = replacement.join("direct");
        fs::write(&file, b"new\n").unwrap();
        assert_eq!(receiver.recv_timeout(wait).unwrap(), file);

        // Stop leftover events from the positive assertion from hiding an
        // event emitted by the moved-out inode.
        while receiver.recv_timeout(Duration::from_millis(30)).is_ok() {}
        fs::write(outside.join("old/direct"), b"outside\n").unwrap();
        assert_eq!(
            receiver.recv_timeout(Duration::from_millis(300)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "the moved-out inode must no longer be watched"
        );
        let file = metadata.join("direct");
        fs::write(&file, b"metadata\n").unwrap();
        assert_eq!(receiver.recv_timeout(wait).unwrap(), file);
    }

    fn spawn_retrying_reader(roots: Vec<PathBuf>, sender: Sender<PathBuf>) -> EventStream {
        // SAFETY: `eventfd` takes integer flags and returns an owned fd or -1.
        let wake = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        assert!(wake >= 0);
        let thread = thread::spawn(move || read_events(None, wake, roots, HashMap::new(), sender));
        EventStream { wake, thread: Some(thread) }
    }

    #[test]
    fn stop_joins_reader_while_recovery_is_retrying() {
        let temp = Temp::new("stop-retry");
        let (sender, receiver) = mpsc::channel();
        let mut stream = spawn_retrying_reader(vec![temp.root.join("missing")], sender);
        assert_eq!(
            receiver.recv_timeout(Duration::from_millis(500)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        let (done, joined) = mpsc::channel();
        thread::spawn(move || {
            stream.stop();
            done.send(()).unwrap();
        });
        joined.recv_timeout(Duration::from_secs(2)).expect("stop must interrupt the retry loop");
    }

    #[test]
    fn watches_nested_directory_below_search_only_ancestor() {
        use std::os::unix::fs::PermissionsExt;

        let temp = Temp::new("search-only");
        let ancestor = temp.root.join("ancestor");
        let root = ancestor.join("root");
        let nested = root.join("nested");
        fs::create_dir_all(&nested).unwrap();
        let reader = Inotify::new().unwrap();
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o100)).unwrap();
        let lookup = open_root(&root);
        let watches = register_roots(reader.fd(), &[root]);
        fs::set_permissions(&ancestor, fs::Permissions::from_mode(0o700)).unwrap();

        let (dir, _) = lookup.expect("lookup requires search, not read permission on ancestors");
        // Root can bypass read permissions, so also check the lookup flag.
        // SAFETY: `dir` is live; F_GETFL needs no argument after the command.
        let flags = unsafe { libc::fcntl(dir.as_raw_fd(), libc::F_GETFL) };
        assert!(flags >= 0 && flags & libc::O_PATH != 0);
        let watches = watches.expect("register watches below a search-only ancestor");
        fs::write(nested.join("file"), b"change\n").unwrap();
        let (wd, _) = read_event(reader.fd(), Duration::from_secs(2)).expect("nested event");
        assert_eq!(watches.get(&wd), Some(&nested));
    }

    #[test]
    fn replaced_ancestor_symlink_is_not_followed() {
        let temp = Temp::new("symlink");
        let root = temp.root.join("root");
        let outside = temp.root.join("outside");
        fs::create_dir_all(root.join("parent/child")).unwrap();
        fs::create_dir_all(outside.join("parent/evil")).unwrap();

        let reader = Inotify::new().unwrap();
        let mut watches = register_roots(reader.fd(), std::slice::from_ref(&root)).unwrap();

        fs::rename(root.join("parent"), outside.join("moved")).unwrap();
        std::os::unix::fs::symlink(outside.join("parent"), root.join("parent")).unwrap();

        let before = watches.len();
        add_tree(reader.fd(), &root.join("parent/evil"), &mut watches);
        assert_eq!(watches.len(), before, "symlinked ancestors must not add watches");
        assert!(!watches.values().any(|path| path.ends_with("evil")));
        assert!(open_root(&root.join("parent/evil")).is_err());

        drain(reader.fd());
        fs::write(outside.join("parent/evil/file"), b"escape\n").unwrap();
        assert!(
            read_event(reader.fd(), Duration::from_millis(300)).is_none(),
            "no watch may be installed outside the repository"
        );
    }
}
