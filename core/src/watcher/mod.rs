use crate::notice::{Notice, Notifier};
use crate::types::{AppError, ErrorCode};
use std::{
    path::{Path, PathBuf},
    sync::{mpsc::{self, Receiver, RecvTimeoutError}, Arc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
mod ffi;
#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "macos")]
use ffi::EventStream;
#[cfg(target_os = "linux")]
use linux::EventStream;

const DEBOUNCE_DELAY: Duration = Duration::from_millis(750);

#[derive(Clone, Debug)]
pub struct WatchPaths { pub root: PathBuf, pub git_dir: PathBuf, pub common_dir: PathBuf }

pub fn relevant(paths: &WatchPaths, changed: &Path) -> bool {
    if changed == paths.git_dir.join("HEAD") || changed == paths.git_dir.join("index") {
        return true;
    }
    if changed.starts_with(&paths.common_dir) {
        return common_relevant(&paths.common_dir, changed);
    }
    if changed.starts_with(&paths.git_dir) {
        return false;
    }
    changed.starts_with(&paths.root)
}

fn common_relevant(common_dir: &Path, changed: &Path) -> bool {
    if changed == common_dir.join("config")
        || changed == common_dir.join("packed-refs")
        || changed == common_dir.join("refs/stash")
        || changed == common_dir.join("logs/refs/stash")
    {
        return true;
    }
    ["refs/heads", "refs/remotes", "refs/tags"].iter().any(|prefix| changed.starts_with(common_dir.join(prefix)))
}

pub struct Debouncer { delay: Duration, deadline: Option<Instant> }
impl Debouncer {
    pub fn new(delay: Duration) -> Self { Self { delay, deadline: None } }
    pub fn event(&mut self, now: Instant) { self.deadline = Some(now.checked_add(self.delay).unwrap_or(now)); }
    pub fn due(&mut self, now: Instant) -> bool {
        match self.deadline {
            Some(deadline) if now >= deadline => { self.deadline = None; true }
            _ => false,
        }
    }
    fn deadline(&self) -> Option<Instant> { self.deadline }
}

pub struct WatchGate {
    notifier: Option<Notifier>,
    active_repo: Option<String>,
    revision: u64,
    muted: bool,
    muted_until: Option<Instant>,
}
impl WatchGate {
    pub fn new() -> Self {
        Self { notifier: None, active_repo: None, revision: 0, muted: false, muted_until: None }
    }
    pub fn set_notifier(&mut self, notifier: Notifier) { self.notifier = Some(notifier); }
    pub fn activate(&mut self, repo_id: Option<String>) { self.active_repo = repo_id; }
    pub fn mute(&mut self) { self.muted = true; self.muted_until = None; }
    pub fn unmute_after(&mut self, now: Instant, quiet: Duration) {
        self.muted = false;
        self.muted_until = Some(now.checked_add(quiet).unwrap_or(now));
    }
    pub fn fire(&mut self, repo_id: &str, now: Instant) -> Option<(Notifier, Notice)> {
        let notifier = self.notifier.clone()?;
        if self.active_repo.as_deref() != Some(repo_id) || self.muted {
            return None;
        }
        if self.muted_until.is_some_and(|until| now < until) {
            return None;
        }
        self.muted_until = None;
        self.revision = self.revision.saturating_add(1);
        // Both identities are known here: the caller supplied the active
        // repository binding and this gate owns the monotonic revision.
        Some((
            notifier,
            Notice::RepoChanged {
                repo_id: repo_id.to_string(),
                revision: self.revision,
            },
        ))
    }
}

pub struct RepoWatcher {
    stream: EventStream,
    thread: Option<JoinHandle<()>>,
}
impl RepoWatcher {
    pub fn start(paths: WatchPaths, fire: Arc<dyn Fn() + Send + Sync>) -> Result<Self, AppError> {
        let paths = WatchPaths {
            root: canonical(&paths.root)?,
            git_dir: canonical(&paths.git_dir)?,
            common_dir: canonical(&paths.common_dir)?,
        };
        let watch_roots = watch_roots(&paths);
        let (sender, receiver) = mpsc::channel();
        let stream = EventStream::start(&watch_roots, sender)?;
        let thread_paths = paths;
        let thread = match thread::Builder::new().name("treering-repo-watcher".into()).spawn(move || debounce(receiver, thread_paths, fire)) {
            Ok(thread) => thread,
            Err(error) => {
                drop(stream);
                return Err(AppError::new("", ErrorCode::RepoUnavailable, &format!("无法启动监听线程：{error}"), false));
            }
        };
        Ok(Self { stream, thread: Some(thread) })
    }

    pub fn stop(mut self) { self.shutdown(); }

    fn shutdown(&mut self) {
        self.stream.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
impl Drop for RepoWatcher {
    fn drop(&mut self) { self.shutdown(); }
}

fn canonical(path: &Path) -> Result<PathBuf, AppError> {
    std::fs::canonicalize(path)
        .map_err(|error| AppError::new("", ErrorCode::RepoUnavailable, &format!("监听路径不可用：{error}"), false))
}

fn watch_roots(paths: &WatchPaths) -> Vec<PathBuf> {
    let mut roots = vec![paths.root.clone()];
    if !paths.common_dir.starts_with(&paths.root) {
        roots.push(paths.common_dir.clone());
    }
    roots
}

fn debounce(receiver: Receiver<PathBuf>, paths: WatchPaths, fire: Arc<dyn Fn() + Send + Sync>) {
    let mut debouncer = Debouncer::new(DEBOUNCE_DELAY);
    loop {
        let wait = debouncer.deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(60));
        match receiver.recv_timeout(wait) {
            Ok(path) => {
                if relevant(&paths, &path) {
                    debouncer.event(Instant::now());
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if debouncer.due(Instant::now()) {
            fire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn watch_paths(root: &str, git_dir: &str, common_dir: &str) -> WatchPaths {
        WatchPaths { root: root.into(), git_dir: git_dir.into(), common_dir: common_dir.into() }
    }

    #[test]
    fn relevant_path_table() {
        let ordinary = watch_paths("/repo", "/repo/.git", "/repo/.git");
        for path in [
            "/repo/src/a.rs",
            "/repo/.git/HEAD",
            "/repo/.git/index",
            "/repo/.git/config",
            "/repo/.git/packed-refs",
            "/repo/.git/refs/heads/x",
            "/repo/.git/refs/remotes/o/x",
            "/repo/.git/refs/tags/t",
            "/repo/.git/refs/stash",
            "/repo/.git/logs/refs/stash",
        ] {
            assert!(relevant(&ordinary, Path::new(path)), "{path} must be relevant");
        }
        for path in [
            "/repo/.git/objects/ab/cd",
            "/repo/.git/logs/HEAD",
            "/repo/.git/FETCH_HEAD",
            "/elsewhere/file",
        ] {
            assert!(!relevant(&ordinary, Path::new(path)), "{path} must be irrelevant");
        }

        let linked = watch_paths("/tmp/wt", "/repo/.git/worktrees/w", "/repo/.git");
        for path in [
            "/tmp/wt/src/a.rs",
            "/repo/.git/worktrees/w/HEAD",
            "/repo/.git/worktrees/w/index",
            "/repo/.git/refs/heads/x",
            "/repo/.git/logs/refs/stash",
        ] {
            assert!(relevant(&linked, Path::new(path)), "{path} must be relevant for a linked worktree");
        }
        assert!(!relevant(&linked, Path::new("/repo/.git/HEAD")));
    }

    #[test]
    fn debouncer_trailing_750ms() {
        let t0 = Instant::now();
        let mut debouncer = Debouncer::new(Duration::from_millis(750));
        debouncer.event(t0);
        assert!(!debouncer.due(t0 + Duration::from_millis(749)));
        assert!(debouncer.due(t0 + Duration::from_millis(750)));
        assert!(!debouncer.due(t0 + Duration::from_millis(751)));

        debouncer.event(t0);
        debouncer.event(t0 + Duration::from_millis(500));
        assert!(!debouncer.due(t0 + Duration::from_millis(1249)));
        assert!(debouncer.due(t0 + Duration::from_millis(1250)));
    }

    #[test]
    fn watch_gate_rules() {
        let t0 = Instant::now();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut gate = WatchGate::new();
        assert!(gate.fire("repo", t0).is_none());
        gate.set_notifier(Arc::new(move |notice| sink.lock().unwrap().push(notice)));
        gate.activate(Some("repo".into()));
        assert!(gate.fire("other", t0).is_none());
        gate.mute();
        assert!(gate.fire("repo", t0).is_none());
        gate.unmute_after(t0, Duration::from_millis(1500));
        assert!(gate.fire("repo", t0 + Duration::from_millis(1400)).is_none());
        let (notifier, notice) = gate.fire("repo", t0 + Duration::from_millis(1600)).expect("fire after quiet period");
        assert_eq!(notice, Notice::RepoChanged { repo_id: "repo".into(), revision: 1 });
        notifier(notice);
        let (notifier, notice) = gate.fire("repo", t0 + Duration::from_millis(1700)).expect("second fire");
        assert_eq!(notice, Notice::RepoChanged { repo_id: "repo".into(), revision: 2 });
        notifier(notice);
        gate.activate(None);
        assert!(gate.fire("repo", t0 + Duration::from_millis(1800)).is_none());
        assert_eq!(
            *seen.lock().unwrap(),
            vec![
                Notice::RepoChanged { repo_id: "repo".into(), revision: 1 },
                Notice::RepoChanged { repo_id: "repo".into(), revision: 2 },
            ]
        );
    }
}
