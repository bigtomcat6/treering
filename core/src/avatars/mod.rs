#![allow(dead_code)] // SP4 Task 7 building blocks are consumed by Task 8.
mod cache;
mod fetch;
mod source;

pub use fetch::{CurlFetcher, FetchError, FetchResponse, Fetcher};
pub use source::AvatarSource;
#[allow(unused_imports)] // Consumed by the Task 8 avatar service.
pub(crate) use cache::{AvatarCache, CachedAvatar};
#[allow(unused_imports)] // Consumed by the Task 8 avatar service.
pub(crate) use source::{allowed_host, email_key, normalize_email, pick_commits, repo_source, source_from_url};

use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use serde_json::Value;
use crate::{
    notice::{Notice, Notifier},
    store::Clock,
    types::{AppError, AvatarEntry, ErrorCode},
};

const IMAGE_LIMIT: usize = 512 * 1024;
const NOTICE_BATCH: usize = 20;

#[derive(Clone, Debug)]
pub struct AvatarJob {
    pub email: String,
    pub source: AvatarSource,
    pub commits: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PauseKey {
    GitHub { owner: String, repo: String },
    GitLab,
}

impl PauseKey {
    fn of(source: &AvatarSource) -> Option<Self> {
        match source {
            AvatarSource::GitHub { owner, repo } => Some(Self::GitHub { owner: owner.clone(), repo: repo.clone() }),
            AvatarSource::GitLab => Some(Self::GitLab),
            AvatarSource::Gravatar => None,
        }
    }
}

#[derive(Clone)]
struct QueueJob {
    email: String,
    key: String,
    source: AvatarSource,
    commits: Vec<String>,
    generation: u64,
    seq: u64,
}

#[derive(Default)]
struct State {
    cache: Option<AvatarCache>,
    cache_failed: bool,
    queue: VecDeque<QueueJob>,
    queued: HashSet<String>,
    in_flight: HashSet<String>,
    pauses: HashMap<PauseKey, SystemTime>,
    saved_since_notice: usize,
    sequence: u64,
    next_enqueue: u64,
    generation: u64,
    stop: bool,
}

impl State {
    fn pending(&self) -> usize { self.queue.len() + self.in_flight.len() }
}

struct Inner {
    dir: PathBuf,
    fetcher: Arc<dyn Fetcher>,
    clock: Clock,
    notifier: Option<Notifier>,
    state: Mutex<State>,
    cond: Condvar,
}

pub struct AvatarService {
    inner: Arc<Inner>,
}

enum Outcome {
    Image { content_type: String, bytes: Vec<u8>, identicon: bool },
    Pause { key: PauseKey, until: SystemTime },
    Drop,
}

impl AvatarService {
    pub fn new(dir: PathBuf, fetcher: Arc<dyn Fetcher>, clock: Clock, notifier: Option<Notifier>) -> Self {
        let inner = Arc::new(Inner {
            dir, fetcher, clock, notifier,
            state: Mutex::new(State::default()), cond: Condvar::new(),
        });
        let worker = inner.clone();
        if std::thread::Builder::new().name("treering-avatars".into()).spawn(move || worker_loop(worker)).is_err() {
            eprintln!("头像队列启动失败。");
        }
        Self { inner }
    }

    /// Returns cached (possibly stale) avatars and the number of still-pending
    /// unique e-mail keys. Missing or stale keys are queued once.
    pub fn get(&self, jobs: Vec<AvatarJob>) -> (Vec<AvatarEntry>, usize) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.stop { return (Vec::new(), 0); }
        if !ensure_cache(&self.inner, &mut state) { return (Vec::new(), 0); }
        let now = (self.inner.clock)();
        let mut avatars = Vec::new();
        for job in jobs {
            let key = email_key(&job.email);
            let cached = state.cache.as_ref().and_then(|cache| cache.get(&key, now));
            if let Some(cached) = cached {
                avatars.push(AvatarEntry { email: job.email.clone(), data_url: cached.data_url });
                if !cached.stale { continue; }
            }
            if !state.queued.contains(&key) && !state.in_flight.contains(&key) {
                let generation = state.generation;
                let seq = state.next_enqueue;
                state.next_enqueue = state.next_enqueue.wrapping_add(1);
                state.queue.push_back(QueueJob {
                    email: job.email,
                    key: key.clone(),
                    source: job.source,
                    commits: job.commits,
                    generation,
                    seq,
                });
                state.queued.insert(key);
            }
        }
        let pending = state.pending();
        drop(state);
        self.inner.cond.notify_all();
        (avatars, pending)
    }

    pub fn clear(&self) -> Result<u64, AppError> {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.generation = state.generation.wrapping_add(1);
        state.queue.clear();
        state.queued.clear();
        state.in_flight.clear();
        state.saved_since_notice = 0;
        if !ensure_cache(&self.inner, &mut state) {
            return Err(AppError::new("", ErrorCode::StorageFailed, "头像缓存不可用。", true));
        }
        let removed = state.cache.as_mut().expect("cache opened").clear()?;
        drop(state);
        self.inner.cond.notify_all();
        Ok(removed)
    }

    /// Stops scheduling immediately and never joins a download in progress.
    pub fn shutdown(&self) {
        let mut state = self.inner.state.lock().unwrap_or_else(|p| p.into_inner());
        state.stop = true;
        state.queue.clear();
        state.queued.clear();
        drop(state);
        self.inner.cond.notify_all();
    }
}

fn ensure_cache(inner: &Inner, state: &mut State) -> bool {
    if state.cache.is_some() { return true; }
    if state.cache_failed { return false; }
    match AvatarCache::open(&inner.dir) {
        Ok((cache, warnings)) => {
            for warning in warnings { eprintln!("头像缓存：{}", warning.message); }
            state.cache = Some(cache);
            true
        }
        Err(error) => {
            eprintln!("头像缓存打开失败：{}", error.message);
            state.cache_failed = true;
            false
        }
    }
}

fn now(inner: &Inner) -> SystemTime { (inner.clock)() }

fn paused_until(pauses: &HashMap<PauseKey, SystemTime>, source: &AvatarSource, now: SystemTime) -> Option<SystemTime> {
    let key = PauseKey::of(source)?;
    pauses.get(&key).copied().filter(|until| *until > now)
}

fn next_wait(state: &State, now: SystemTime) -> Duration {
    let mut earliest: Option<SystemTime> = None;
    for job in &state.queue {
        if let Some(until) = paused_until(&state.pauses, &job.source, now) {
            earliest = Some(earliest.map_or(until, |current| current.min(until)));
        }
    }
    earliest
        .map(|until| until.duration_since(now).unwrap_or(Duration::ZERO))
        .unwrap_or(Duration::from_secs(60))
        .min(Duration::from_secs(60))
}

fn worker_loop(inner: Arc<Inner>) {
    loop {
        let job = {
            let mut state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
            loop {
                if state.stop { return; }
                if !ensure_cache(&inner, &mut state) {
                    state = inner.cond.wait_timeout(state, Duration::from_secs(60)).unwrap_or_else(|p|p.into_inner()).0;
                    continue;
                }
                let now = now(&inner);
                let position = state.queue.iter()
                    .enumerate()
                    .filter(|(_, job)| paused_until(&state.pauses, &job.source, now).is_none())
                    .min_by_key(|(_, job)| job.seq)
                    .map(|(position, _)| position);
                if let Some(position) = position {
                    let job = state.queue.remove(position).expect("queue position");
                    state.queued.remove(&job.key);
                    state.in_flight.insert(job.key.clone());
                    break job;
                }
                if state.queue.is_empty() {
                    state = inner.cond.wait_timeout(state, Duration::from_secs(60)).unwrap_or_else(|p|p.into_inner()).0;
                } else {
                    let wait = next_wait(&state, now);
                    state = inner.cond.wait_timeout(state, wait).unwrap_or_else(|p|p.into_inner()).0;
                }
            }
        };
        let outcome = fetch_job(&inner, &job);
        let mut notice = None;
        {
            let mut state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
            state.in_flight.remove(&job.key);
            if state.stop { return; }
            if state.generation == job.generation {
                match outcome {
                    Outcome::Image { content_type, bytes, identicon } => {
                        let now = now(&inner);
                        if let Some(cache) = state.cache.as_mut() {
                            if cache.put(&job.key, &content_type, &bytes, identicon, now).is_ok() {
                                state.saved_since_notice += 1;
                                if state.saved_since_notice >= NOTICE_BATCH {
                                    state.sequence = state.sequence.wrapping_add(1);
                                    state.saved_since_notice = 0;
                                    notice = Some(state.sequence);
                                }
                            }
                        }
                    }
                    Outcome::Pause { key, until } => {
                        let key_for_queue = job.key.clone();
                        state.pauses.insert(key, until);
                        state.queue.push_back(job);
                        state.queued.insert(key_for_queue);
                    }
                    Outcome::Drop => {}
                }
                if state.queue.is_empty() && state.saved_since_notice > 0 {
                    state.sequence = state.sequence.wrapping_add(1);
                    state.saved_since_notice = 0;
                    notice = Some(state.sequence);
                }
            }
        }
        if let Some(sequence) = notice {
            if let Some(notifier) = &inner.notifier { notifier(Notice::AvatarsReady(sequence)); }
        }
    }
}

fn aborted(inner: &Inner, job: &QueueJob) -> bool {
    let state = inner.state.lock().unwrap_or_else(|p| p.into_inner());
    state.stop || state.generation != job.generation
}

/// Arena for every network call: no request starts or continues once the
/// service is stopping or the cache generation changed.
fn fetch(inner: &Inner, job: &QueueJob, url: &str) -> Option<Result<FetchResponse, FetchError>> {
    if aborted(inner, job) { return None; }
    let response = inner.fetcher.get(url);
    if aborted(inner, job) { return None; }
    Some(response)
}

fn fetch_job(inner: &Inner, job: &QueueJob) -> Outcome {
    match &job.source {
        AvatarSource::GitHub { owner, repo } => fetch_github(inner, job, owner, repo),
        AvatarSource::GitLab => fetch_gitlab(inner, job),
        AvatarSource::Gravatar => fetch_gravatar(inner, job),
    }
}

fn fetch_github(inner: &Inner, job: &QueueJob, owner: &str, repo: &str) -> Outcome {
    let commits = pick_commits(&job.commits);
    if commits.is_empty() { return fetch_gravatar(inner, job); }
    let key = || PauseKey::GitHub { owner: owner.to_owned(), repo: repo.to_owned() };
    for sha in commits {
        let url = format!("https://api.github.com/repos/{owner}/{repo}/commits/{sha}");
        let response = match fetch(inner, job, &url) {
            None => return Outcome::Drop,
            Some(Ok(response)) => response,
            Some(Err(FetchError::Network(_))) => return Outcome::Pause { key: key(), until: now(inner) + Duration::from_secs(300) },
            Some(Err(_)) => return fetch_gravatar(inner, job),
        };
        if response.status == 403 || response.status == 429 || response.header("x-ratelimit-remaining").map(str::trim) == Some("0") {
            return Outcome::Pause { key: key(), until: rate_limit_until(inner, &response) };
        }
        if response.status == 422 { continue; }
        if response.status >= 500 {
            return Outcome::Pause { key: key(), until: now(inner) + Duration::from_secs(600) };
        }
        if response.status != 200 { return fetch_gravatar(inner, job); }
        let Some(avatar_url) = json_avatar(&response.body, "author") else { return fetch_gravatar(inner, job); };
        if !allowed_host(&avatar_url) { return fetch_gravatar(inner, job); }
        return primary_image(inner, job, &with_size(&avatar_url));
    }
    fetch_gravatar(inner, job)
}

fn fetch_gitlab(inner: &Inner, job: &QueueJob) -> Outcome {
    let url = format!("https://gitlab.com/api/v4/avatar?email={}&size=162", percent_encode(job.email.trim()));
    let response = match fetch(inner, job, &url) {
        None => return Outcome::Drop,
        Some(Ok(response)) => response,
        Some(Err(_)) => return fetch_gravatar(inner, job),
    };
    if response.status == 429 {
        return Outcome::Pause { key: PauseKey::GitLab, until: now(inner) + Duration::from_secs(3600) };
    }
    if response.status >= 500 {
        return Outcome::Pause { key: PauseKey::GitLab, until: now(inner) + Duration::from_secs(600) };
    }
    if response.status != 200 { return fetch_gravatar(inner, job); }
    let Some(avatar_url) = json_avatar(&response.body, "root") else { return fetch_gravatar(inner, job); };
    if !allowed_host(&avatar_url) { return fetch_gravatar(inner, job); }
    primary_image(inner, job, &avatar_url)
}

fn primary_image(inner: &Inner, job: &QueueJob, url: &str) -> Outcome {
    match download_image(inner, job, url, false) {
        Outcome::Drop if !aborted(inner, job) => fetch_gravatar(inner, job),
        outcome => outcome,
    }
}

fn fetch_gravatar(inner: &Inner, job: &QueueJob) -> Outcome {
    let hash = email_key(&job.email);
    let first = format!("https://secure.gravatar.com/avatar/{hash}?s=162&d=404");
    match fetch(inner, job, &first) {
        None => return Outcome::Drop,
        Some(Ok(response)) if response.status == 200 => return save_image(response, false),
        Some(Ok(response)) if response.status == 404 => {}
        _ => return Outcome::Drop,
    }
    let second = format!("https://secure.gravatar.com/avatar/{hash}?s=162&d=identicon");
    match fetch(inner, job, &second) {
        None => Outcome::Drop,
        Some(Ok(response)) if response.status == 200 => save_image(response, true),
        _ => Outcome::Drop,
    }
}

fn download_image(inner: &Inner, job: &QueueJob, url: &str, identicon: bool) -> Outcome {
    match fetch(inner, job, url) {
        None => Outcome::Drop,
        Some(Ok(response)) => save_image(response, identicon),
        Some(Err(_)) => Outcome::Drop,
    }
}

fn save_image(response: FetchResponse, identicon: bool) -> Outcome {
    if response.status != 200 { return Outcome::Drop; }
    let Some(content_type) = response.header("content-type") else { return Outcome::Drop; };
    if !image_type(content_type) || response.body.len() > IMAGE_LIMIT { return Outcome::Drop; }
    Outcome::Image { content_type: content_type.to_owned(), bytes: response.body, identicon }
}

fn image_type(content_type: &str) -> bool {
    matches!(content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase().as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp")
}

fn rate_limit_until(inner: &Inner, response: &FetchResponse) -> SystemTime {
    response.header("x-ratelimit-reset")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .and_then(|seconds| UNIX_EPOCH.checked_add(Duration::from_secs(seconds)))
        .unwrap_or_else(|| now(inner) + Duration::from_secs(3600))
}

fn json_avatar(body: &[u8], wrapper: &str) -> Option<String> {
    let value: Value = serde_json::from_slice(body).ok()?;
    if wrapper == "author" {
        value.get("author")?.get("avatar_url")?.as_str().map(str::to_owned)
    } else {
        value.get("avatar_url")?.as_str().map(str::to_owned)
    }
}

fn with_size(url: &str) -> String {
    if url.contains('?') { format!("{url}&s=162") } else { format!("{url}?s=162") }
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}
