mod common;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use common::{ActionFixture, TestRepo};
use treering_core::{
    avatars::{AvatarJob, AvatarService, AvatarSource, FetchError, FetchResponse, Fetcher},
    codec::{base64, sha256_hex},
    notice::{Notice, Notifier},
    store::Clock,
    types::*,
};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\nfixture-avatar";
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

type Handler = dyn Fn(&str) -> Result<FetchResponse, FetchError> + Send + Sync;

struct FakeFetcher {
    urls: Mutex<Vec<String>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    handler: Box<Handler>,
}

impl FakeFetcher {
    fn new(handler: impl Fn(&str) -> Result<FetchResponse, FetchError> + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self { urls: Mutex::new(Vec::new()), active: AtomicUsize::new(0), max_active: AtomicUsize::new(0), handler: Box::new(handler) })
    }
    fn urls(&self) -> Vec<String> { self.urls.lock().unwrap().clone() }
    fn count(&self) -> usize { self.urls.lock().unwrap().len() }
}

impl Fetcher for FakeFetcher {
    fn get(&self, url: &str) -> Result<FetchResponse, FetchError> {
        self.urls.lock().unwrap().push(url.to_owned());
        let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_active.fetch_max(active, Ordering::SeqCst);
        let result = (self.handler)(url);
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }
}

struct FakeClock { now: Arc<Mutex<SystemTime>> }

impl FakeClock {
    fn new() -> Self { Self { now: Arc::new(Mutex::new(base_time())) } }
    fn clock(&self) -> Clock {
        let now = self.now.clone();
        Arc::new(move || *now.lock().unwrap())
    }
    fn advance(&self, delta: Duration) { *self.now.lock().unwrap() += delta; }
}

fn base_time() -> SystemTime { UNIX_EPOCH + Duration::from_secs(1_700_000_000) }

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let start = Instant::now();
    loop {
        if condition() { return; }
        assert!(start.elapsed() < Duration::from_secs(6), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn notice_sink() -> (Notifier, Arc<Mutex<Vec<Notice>>>) {
    let notices = Arc::new(Mutex::new(Vec::new()));
    let sink = notices.clone();
    (Arc::new(move |notice| sink.lock().unwrap().push(notice)), notices)
}

fn response(status: u16, headers: &[(&str, &str)], body: &[u8]) -> FetchResponse {
    FetchResponse {
        status,
        headers: headers.iter().map(|(name, value)| ((*name).to_ascii_lowercase(), (*value).to_owned())).collect(),
        body: body.to_vec(),
    }
}

fn image_response(content_type: &str, body: &[u8]) -> FetchResponse {
    response(200, &[("content-type", content_type)], body)
}

fn github_json(avatar_url: &str) -> FetchResponse {
    response(200, &[("content-type", "application/json")], format!("{{\"author\":{{\"avatar_url\":\"{avatar_url}\"}}}}").as_bytes())
}

fn gitlab_json(avatar_url: &str) -> FetchResponse {
    response(200, &[("content-type", "application/json")], format!("{{\"avatar_url\":\"{avatar_url}\"}}").as_bytes())
}

fn commit_as(t: &TestRepo, tree: &str, email: &str, parent: Option<&str>, seconds: u64) -> String {
    let mut bytes = format!("tree {tree}\n").into_bytes();
    if let Some(parent) = parent { bytes.extend_from_slice(format!("parent {parent}\n").as_bytes()); }
    bytes.extend_from_slice(format!("author Test <{email}> {seconds} +0000\ncommitter Test <{email}> {seconds} +0000\n\nfixture\n").as_bytes());
    t.plumbing(&["hash-object", "-w", "-t", "commit", "--stdin"], &bytes)
}

fn fixture(emails: &[&str], remote: Option<&str>) -> (TestRepo, ActionFixture, Vec<String>) {
    let t = TestRepo::new(ObjectFormat::Sha1);
    let blob = t.blob(b"fixture\n");
    let tree = t.tree(&[(b"file", "100644", &blob)]);
    let mut parent: Option<String> = None;
    let mut oids = Vec::new();
    for (index, email) in emails.iter().enumerate() {
        let oid = commit_as(&t, &tree, email, parent.as_deref(), 1_700_000_000 + index as u64);
        t.git(&["update-ref", "HEAD", &oid]);
        parent = Some(oid.clone());
        oids.push(oid);
    }
    if let Some(url) = remote { t.git(&["remote", "add", "origin", url]); }
    let f = ActionFixture::open_graph(&t);
    (t, f, oids)
}

fn bind_avatars(f: &ActionFixture, fetcher: Arc<FakeFetcher>, clock: Clock, notifier: Option<Notifier>, enabled: bool) -> TestRepo {
    let data = TestRepo::empty();
    f.service.bind_data_dir(data.root.clone()).unwrap();
    f.service.set_clock(clock.clone());
    if enabled {
        let mut changes = serde_json::Map::new();
        changes.insert("repository.commits.fetchAvatars".into(), serde_json::json!(true));
        f.service.update_settings(UpdateSettingsRequest { request_id: "enable".into(), changes, ui_state: None }).unwrap();
    }
    let fetcher: Arc<dyn Fetcher> = fetcher;
    f.service.set_avatars(AvatarService::new(data.root.join("avatars"), fetcher, clock, notifier));
    data
}

fn avatars_request(f: &ActionFixture, emails: &[&str]) -> AvatarsRequest {
    AvatarsRequest {
        request_id: "avatars".into(),
        repo_id: f.repo.repo_id.clone(),
        query_id: f.graph.as_ref().unwrap().query_id.clone(),
        emails: emails.iter().map(|email| (*email).to_owned()).collect(),
    }
}

fn job(email: &str, source: AvatarSource, commits: &[&str]) -> AvatarJob {
    AvatarJob { email: email.into(), source, commits: commits.iter().map(|value| (*value).to_owned()).collect() }
}

fn wait_avatar(f: &ActionFixture, request: &AvatarsRequest, email: &str) -> AvatarEntry {
    wait_until("cached avatar", || {
        f.service.get_avatars(request.clone()).unwrap().avatars.iter().any(|avatar| avatar.email == email)
    });
    f.service.get_avatars(request.clone()).unwrap().avatars.into_iter().find(|avatar| avatar.email == email).unwrap()
}

fn wait_service_avatar(svc: &AvatarService, jobs: Vec<AvatarJob>, email: &str) -> AvatarEntry {
    wait_until("cached direct avatar", || {
        svc.get(jobs.clone()).0.iter().any(|avatar| avatar.email == email)
    });
    svc.get(jobs).0.into_iter().find(|avatar| avatar.email == email).unwrap()
}

#[test]
fn disabled_means_no_network() {
    let (t, f, _) = fixture(&["alice@example.com"], None);
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|_| Ok(image_response("image/png", PNG)));
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), None, false);
    let request = AvatarsRequest {
        request_id: "avatars".into(),
        repo_id: "not-a-repo".into(), query_id: "not-a-query".into(),
        emails: vec!["alice@example.com".into()],
    };
    let result = f.service.get_avatars(request).unwrap();
    assert!(!result.enabled);
    assert!(result.avatars.is_empty());
    assert_eq!(result.pending, 0);
    assert!(fake.urls().is_empty());
    f.service.shutdown();
    drop(t);
}

#[test]
fn email_variants_share_one_fetch() {
    let (t, f, _) = fixture(&["alice@example.com"], None);
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|_| Ok(image_response("image/png", PNG)));
    let (notifier, notices) = notice_sink();
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), Some(notifier), true);
    let request = avatars_request(&f, &[" Alice@Example.com ", "alice@example.com"]);
    let first = f.service.get_avatars(request.clone()).unwrap();
    assert!(first.avatars.is_empty());
    assert_eq!(first.pending, 1);
    wait_until("variant notice", || notices.lock().unwrap().len() == 1);
    let second = f.service.get_avatars(request).unwrap();
    assert_eq!(second.pending, 0);
    assert_eq!(second.avatars.len(), 2);
    assert_eq!(second.avatars[0].email, " Alice@Example.com ");
    assert_eq!(second.avatars[1].email, "alice@example.com");
    assert_eq!(second.avatars[0].data_url, second.avatars[1].data_url);
    assert_eq!(fake.count(), 1);
    f.service.shutdown();
    drop(t);
}

#[test]
fn gravatar_flow_and_identicon() {
    let (t, f, _) = fixture(&["alice@example.com"], None);
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|url| {
        if url.ends_with("&d=404") {
            Ok(response(404, &[], b""))
        } else if url.ends_with("&d=identicon") {
            Ok(image_response("image/png", PNG))
        } else {
            panic!("unexpected URL {url}")
        }
    });
    let (notifier, notices) = notice_sink();
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), Some(notifier), true);
    let request = avatars_request(&f, &["alice@example.com"]);
    let first = f.service.get_avatars(request.clone()).unwrap();
    assert_eq!(first.pending, 1);
    wait_until("gravatar notice", || notices.lock().unwrap().len() == 1);
    let second = f.service.get_avatars(request).unwrap();
    assert_eq!(second.pending, 0);
    assert_eq!(second.avatars[0].data_url, format!("data:image/png;base64,{}", base64(PNG)));
    let hash = sha256_hex(b"alice@example.com");
    assert_eq!(fake.urls(), vec![
        format!("https://secure.gravatar.com/avatar/{hash}?s=162&d=404"),
        format!("https://secure.gravatar.com/avatar/{hash}?s=162&d=identicon"),
    ]);
    f.service.shutdown();
    drop(t);
}

#[test]
fn identicon_refresh_after_4_days_and_real_after_14() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|url| {
        if url.ends_with("&d=404") { Ok(response(404, &[], b"")) }
        else if url.ends_with("&d=identicon") { Ok(image_response("image/png", PNG)) }
        else { panic!("unexpected URL {url}") }
    });
    let (notifier, notices) = notice_sink();
    let svc = AvatarService::new(data.root.join("identicon"), fake.clone(), clock.clock(), Some(notifier));
    let identicon = job("identicon@example.com", AvatarSource::Gravatar, &[]);
    let first = svc.get(vec![identicon.clone()]);
    assert_eq!(first.1, 1);
    wait_until("identicon stored", || notices.lock().unwrap().len() == 1);
    assert_eq!(svc.get(vec![identicon.clone()]).1, 0);

    clock.advance(Duration::from_millis(4 * DAY_MS + 1));
    let stale = svc.get(vec![identicon.clone()]);
    assert_eq!(stale.0.len(), 1);
    assert_eq!(stale.1, 1);
    wait_until("identicon refreshed", || notices.lock().unwrap().len() == 2);
    assert_eq!(svc.get(vec![identicon]).1, 0);
    svc.shutdown();

    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|_| Ok(image_response("image/jpeg", b"\xff\xd8\xff")));
    let (notifier, notices) = notice_sink();
    let svc = AvatarService::new(data.root.join("real"), fake.clone(), clock.clock(), Some(notifier));
    let real = job("real@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![real.clone()]).1, 1);
    wait_until("real stored", || notices.lock().unwrap().len() == 1);
    let count = fake.count();
    clock.advance(Duration::from_millis(13 * DAY_MS));
    assert_eq!(svc.get(vec![real.clone()]).1, 0);
    assert_eq!(fake.count(), count, "real avatar must not refresh before 14 days");
    clock.advance(Duration::from_millis(DAY_MS + 1));
    let stale = svc.get(vec![real.clone()]);
    assert_eq!(stale.0.len(), 1);
    assert_eq!(stale.1, 1);
    wait_until("real refreshed", || notices.lock().unwrap().len() == 2 && fake.count() > count);
    assert_eq!(svc.get(vec![real]).1, 0);
    svc.shutdown();
}

#[test]
fn github_commit_selection_and_422() {
    let email = "dev@example.com";
    let (t, f, oids) = fixture(&[email; 9], Some("https://github.com/o/r.git"));
    let clock = FakeClock::new();
    let newest = oids[8].clone();
    let second = oids[6].clone();
    let api_newest = format!("https://api.github.com/repos/o/r/commits/{newest}");
    let api_second = format!("https://api.github.com/repos/o/r/commits/{second}");
    let download = "https://avatars.githubusercontent.com/u/1?v=4&s=162".to_owned();
    let download_match = download.clone();
    let fake = FakeFetcher::new(move |url| {
        if url == api_newest { Ok(response(422, &[], b"")) }
        else if url == api_second { Ok(github_json("https://avatars.githubusercontent.com/u/1?v=4")) }
        else if url == download_match { Ok(image_response("image/png", PNG)) }
        else { panic!("unexpected URL {url}") }
    });
    let (notifier, notices) = notice_sink();
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), Some(notifier), true);
    let request = avatars_request(&f, &[email]);
    assert_eq!(f.service.get_avatars(request.clone()).unwrap().pending, 1);
    wait_until("github notice", || notices.lock().unwrap().len() == 1);
    assert_eq!(f.service.get_avatars(request).unwrap().pending, 0);
    let urls = fake.urls();
    assert_eq!(urls.len(), 3, "{urls:?}");
    assert_eq!(urls[0], format!("https://api.github.com/repos/o/r/commits/{newest}"));
    assert_eq!(urls[1], format!("https://api.github.com/repos/o/r/commits/{second}"));
    assert_eq!(urls[2], download);
    f.service.shutdown();
    drop(t);
}

#[test]
fn github_rate_limit_pause_and_resume() {
    let (t, f, oids) = fixture(&["a@example.com"], Some("https://github.com/o/r.git"));
    let clock = FakeClock::new();
    let reset = base_time().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600;
    let api = format!("https://api.github.com/repos/o/r/commits/{}", oids[0]);
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url == api {
                if first.swap(false, Ordering::SeqCst) {
                    Ok(response(403, &[("x-ratelimit-reset", &reset.to_string())], b""))
                } else {
                    Ok(github_json("https://avatars.githubusercontent.com/u/a"))
                }
            } else if url.starts_with("https://avatars.githubusercontent.com/") {
                Ok(image_response("image/png", PNG))
            } else {
                panic!("unexpected URL {url}")
            }
        })
    };
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), None, true);
    let request = avatars_request(&f, &["a@example.com"]);
    assert_eq!(f.service.get_avatars(request.clone()).unwrap().pending, 1);
    wait_until("github request", || fake.count() >= 1);
    assert!(fake.urls().iter().all(|url| url.contains("api.github.com")), "{:?}", fake.urls());
    clock.advance(Duration::from_secs(601));
    let _ = f.service.get_avatars(request.clone()).unwrap();
    let avatar = wait_avatar(&f, &request, "a@example.com");
    assert!(avatar.data_url.starts_with("data:image/png"));
    assert_eq!(f.service.get_avatars(request).unwrap().pending, 0);
    f.service.shutdown();
    drop(t);

    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let reset = base_time().duration_since(UNIX_EPOCH).unwrap().as_secs() + 1200;
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url == "https://api.github.com/repos/other/r/commits/bbb" {
                if first.swap(false, Ordering::SeqCst) {
                    Ok(response(200, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &reset.to_string())], b""))
                } else {
                    Ok(github_json("https://avatars.githubusercontent.com/u/b"))
                }
            } else if url == "https://avatars.githubusercontent.com/u/b?s=162" {
                Ok(image_response("image/png", PNG))
            } else {
                panic!("unexpected URL {url}")
            }
        })
    };
    let svc = AvatarService::new(data.root.join("remaining"), fake.clone(), clock.clock(), None);
    let limited = job("remaining@example.com", AvatarSource::GitHub { owner: "other".into(), repo: "r".into() }, &["bbb"]);
    assert_eq!(svc.get(vec![limited.clone()]).1, 1);
    wait_until("remaining-zero request", || fake.count() == 1);
    clock.advance(Duration::from_secs(1199));
    assert_eq!(svc.get(vec![limited.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "remaining zero must pause until the reset header");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![limited.clone()]);
    wait_service_avatar(&svc, vec![limited], "remaining@example.com");
    svc.shutdown();
}

#[test]
fn github_server_and_network_errors() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url == "https://api.github.com/repos/o/r/commits/aaa" {
                if first.swap(false, Ordering::SeqCst) { Ok(response(500, &[], b"")) }
                else { Ok(github_json("https://avatars.githubusercontent.com/u/a")) }
            } else if url == "https://avatars.githubusercontent.com/u/a?s=162" {
                Ok(image_response("image/png", PNG))
            } else { panic!("unexpected URL {url}") }
        })
    };
    let svc = AvatarService::new(data.root.join("server"), fake.clone(), clock.clock(), None);
    let server = job("server@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["aaa"]);
    assert_eq!(svc.get(vec![server.clone()]).1, 1);
    wait_until("server error", || fake.count() == 1);
    clock.advance(Duration::from_secs(599));
    assert_eq!(svc.get(vec![server.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "500 must pause for 10 minutes");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![server.clone()]);
    wait_service_avatar(&svc, vec![server], "server@example.com");
    svc.shutdown();

    let clock = FakeClock::new();
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url == "https://api.github.com/repos/o/r/commits/bbb" {
                if first.swap(false, Ordering::SeqCst) { Err(FetchError::Network("offline".into())) }
                else { Ok(github_json("https://avatars.githubusercontent.com/u/b")) }
            } else if url == "https://avatars.githubusercontent.com/u/b?s=162" {
                Ok(image_response("image/png", PNG))
            } else { panic!("unexpected URL {url}") }
        })
    };
    let svc = AvatarService::new(data.root.join("network"), fake.clone(), clock.clock(), None);
    let network = job("network@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["bbb"]);
    assert_eq!(svc.get(vec![network.clone()]).1, 1);
    wait_until("network error", || fake.count() == 1);
    clock.advance(Duration::from_secs(299));
    assert_eq!(svc.get(vec![network.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "network errors must pause for 5 minutes");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![network.clone()]);
    wait_service_avatar(&svc, vec![network], "network@example.com");
    svc.shutdown();
}

#[test]
fn github_other_failure_falls_back() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|url| {
        if url == "https://api.github.com/repos/o/r/commits/ccc" { Ok(response(404, &[], b"")) }
        else if url.starts_with("https://secure.gravatar.com/avatar/") { Ok(image_response("image/png", PNG)) }
        else { panic!("unexpected URL {url}") }
    });
    let svc = AvatarService::new(data.root.join("fallback"), fake.clone(), clock.clock(), None);
    let job = job("fallback@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["ccc"]);
    let first = svc.get(vec![job.clone()]);
    assert_eq!(first.1, 1);
    let avatar = wait_service_avatar(&svc, vec![job], "fallback@example.com");
    assert!(avatar.data_url.starts_with("data:image/png"));
    let urls = fake.urls();
    assert_eq!(urls.len(), 2, "{urls:?}");
    assert_eq!(urls[0], "https://api.github.com/repos/o/r/commits/ccc");
    assert!(urls[1].starts_with("https://secure.gravatar.com/avatar/"));
    svc.shutdown();
}

#[test]
fn gitlab_flow_and_fallback() {
    let email = "a+b@x.com";
    let (t, f, _) = fixture(&[email, "b@x.com"], Some("git@gitlab.com:o/r.git"));
    let clock = FakeClock::new();
    let encoded = "https://gitlab.com/api/v4/avatar?email=a%2Bb%40x.com&size=162";
    let second = "https://gitlab.com/api/v4/avatar?email=b%40x.com&size=162";
    let fake = FakeFetcher::new(move |url| {
        if url == encoded { Ok(gitlab_json("https://gitlab.com/u/a.png")) }
        else if url == second { Ok(response(404, &[], b"")) }
        else if url == "https://gitlab.com/u/a.png" { Ok(image_response("image/png", PNG)) }
        else if url.starts_with("https://secure.gravatar.com/avatar/") { Ok(image_response("image/png", PNG)) }
        else { panic!("unexpected URL {url}") }
    });
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), None, true);
    let request = avatars_request(&f, &[email, "b@x.com"]);
    assert_eq!(f.service.get_avatars(request.clone()).unwrap().pending, 2);
    let first = wait_avatar(&f, &request, email);
    let fallback = wait_avatar(&f, &request, "b@x.com");
    assert!(first.data_url.starts_with("data:image/png"));
    assert!(fallback.data_url.starts_with("data:image/png"));
    let urls = fake.urls();
    assert!(urls.contains(&encoded.to_owned()), "{urls:?}");
    assert!(urls.contains(&"https://gitlab.com/u/a.png".to_owned()), "{urls:?}");
    assert!(urls.iter().any(|url| url.starts_with("https://secure.gravatar.com/avatar/")), "{urls:?}");
    assert_eq!(f.service.get_avatars(request).unwrap().pending, 0);
    f.service.shutdown();
    drop(t);
}

#[test]
fn gitlab_rate_limit_and_server_errors() {
    let data = TestRepo::empty();

    let clock = FakeClock::new();
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url.starts_with("https://gitlab.com/api/v4/avatar") {
                if first.swap(false, Ordering::SeqCst) { Ok(response(429, &[], b"")) }
                else { Ok(gitlab_json("https://gitlab.com/u/rate.png")) }
            } else if url == "https://gitlab.com/u/rate.png" { Ok(image_response("image/png", PNG)) }
            else { panic!("unexpected URL {url}") }
        })
    };
    let svc = AvatarService::new(data.root.join("gitlab429"), fake.clone(), clock.clock(), None);
    let limited = job("rate@example.com", AvatarSource::GitLab, &[]);
    assert_eq!(svc.get(vec![limited.clone()]).1, 1);
    wait_until("gitlab 429", || fake.count() == 1);
    clock.advance(Duration::from_secs(3599));
    assert_eq!(svc.get(vec![limited.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "429 must pause for one hour");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![limited.clone()]);
    wait_service_avatar(&svc, vec![limited], "rate@example.com");
    svc.shutdown();

    let clock = FakeClock::new();
    let first = Arc::new(AtomicBool::new(true));
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url.starts_with("https://gitlab.com/api/v4/avatar") {
                if first.swap(false, Ordering::SeqCst) { Ok(response(500, &[], b"")) }
                else { Ok(gitlab_json("https://gitlab.com/u/server.png")) }
            } else if url == "https://gitlab.com/u/server.png" { Ok(image_response("image/png", PNG)) }
            else { panic!("unexpected URL {url}") }
        })
    };
    let svc = AvatarService::new(data.root.join("gitlab500"), fake.clone(), clock.clock(), None);
    let server = job("server@example.com", AvatarSource::GitLab, &[]);
    assert_eq!(svc.get(vec![server.clone()]).1, 1);
    wait_until("gitlab 500", || fake.count() == 1);
    clock.advance(Duration::from_secs(599));
    assert_eq!(svc.get(vec![server.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "500 must pause for ten minutes");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![server.clone()]);
    wait_service_avatar(&svc, vec![server], "server@example.com");
    svc.shutdown();
}

#[test]
fn non_allowlisted_host_rejected() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|url| {
        if url == "https://api.github.com/repos/o/r/commits/ddd" {
            Ok(github_json("https://evil.example/a.png"))
        } else if url == "https://evil.example/a.png" {
            panic!("non-allowlisted avatar host was requested")
        } else if url.starts_with("https://secure.gravatar.com/avatar/") {
            Ok(image_response("image/png", PNG))
        } else {
            panic!("unexpected URL {url}")
        }
    });
    let svc = AvatarService::new(data.root.join("hosts"), fake.clone(), clock.clock(), None);
    let job = job("hosts@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["ddd"]);
    assert_eq!(svc.get(vec![job.clone()]).1, 1);
    let avatar = wait_service_avatar(&svc, vec![job], "hosts@example.com");
    assert!(avatar.data_url.starts_with("data:image/png"));
    assert!(!fake.urls().iter().any(|url| url.contains("evil.example")), "{:?}", fake.urls());
    assert!(fake.urls().iter().any(|url| url.starts_with("https://secure.gravatar.com/avatar/")));
    svc.shutdown();
}

fn assert_content_not_cached(data: &TestRepo, clock: &FakeClock, fake: Arc<FakeFetcher>, name: &str, job: AvatarJob) {
    let svc = AvatarService::new(data.root.join(name), fake.clone(), clock.clock(), None);
    assert_eq!(svc.get(vec![job.clone()]).1, 1, "{name}");
    wait_until("first rejected download", || fake.count() >= 1);
    let start = Instant::now();
    loop {
        let _ = svc.get(vec![job.clone()]);
        if fake.count() >= 2 { break; }
        assert!(start.elapsed() < Duration::from_secs(6), "rejected image was cached for {name}");
        std::thread::sleep(Duration::from_millis(10));
    }
    svc.shutdown();
}

#[test]
fn content_type_and_size_limits() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let text = FakeFetcher::new(|_| Ok(response(200, &[("content-type", "text/html")], PNG)));
    assert_content_not_cached(&data, &clock, text, "text", job("text@example.com", AvatarSource::Gravatar, &[]));

    let big_body = vec![0xAB; 512 * 1024 + 1];
    let big = FakeFetcher::new(move |_| Ok(image_response("image/png", &big_body)));
    assert_content_not_cached(&data, &clock, big, "big", job("big@example.com", AvatarSource::Gravatar, &[]));

    let too_large = FakeFetcher::new(|_| Err(FetchError::TooLarge));
    assert_content_not_cached(&data, &clock, too_large, "toolarge", job("toolarge@example.com", AvatarSource::Gravatar, &[]));
}

#[test]
fn clear_cache_removes_files_and_discards_inflight() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let blocked_hash = sha256_hex(b"block@example.com");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let entered = Arc::new(Mutex::new(entered_tx));
    let finished = Arc::new(Mutex::new(finished_tx));
    let fake = {
        let release = release.clone();
        let entered = entered.clone();
        let finished = finished.clone();
        let blocked_hash = blocked_hash.clone();
        FakeFetcher::new(move |url| {
            if url.contains(&blocked_hash) {
                entered.lock().unwrap().send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
                finished.lock().unwrap().send(()).unwrap();
            }
            Ok(image_response("image/png", PNG))
        })
    };
    let (notifier, _notices) = notice_sink();
    let svc = AvatarService::new(data.root.join("clear"), fake.clone(), clock.clock(), Some(notifier));
    let one = job("one@example.com", AvatarSource::Gravatar, &[]);
    let two = job("two@example.com", AvatarSource::Gravatar, &[]);
    let blocked = job("block@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![one.clone(), two.clone(), blocked.clone()]).1, 3);
    wait_until("two avatars stored", || {
        let available = svc.get(vec![one.clone(), two.clone()]).0;
        available.len() == 2
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let removed = svc.clear().unwrap();
    assert_eq!(removed, 2);
    release_tx.send(()).unwrap();
    finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    loop {
        let _ = svc.get(vec![blocked.clone()]);
        if fake.count() >= 4 { break; }
        assert!(start.elapsed() < Duration::from_secs(6), "cleared in-flight avatar was stored again");
        std::thread::sleep(Duration::from_millis(10));
    }
    svc.shutdown();
}

#[test]
fn shutdown_does_not_wait_for_slow_fetch() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let finished = Arc::new(Mutex::new(finished_tx));
    let fake = {
        let release = release.clone();
        let finished = finished.clone();
        FakeFetcher::new(move |_| {
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv().unwrap();
            finished.lock().unwrap().send(()).unwrap();
            Ok(image_response("image/png", PNG))
        })
    };
    let svc = AvatarService::new(data.root.join("shutdown"), fake.clone(), clock.clock(), None);
    let slow = job("slow@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![slow.clone()]).1, 1);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    svc.shutdown();
    assert!(start.elapsed() < Duration::from_secs(1), "shutdown waited for the download");
    assert_eq!(svc.get(vec![slow]).1, 0);
    assert_eq!(fake.count(), 1);
    release_tx.send(()).unwrap();
    finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!data.root.join("shutdown").join("index.json").exists(), "stopped worker stored an avatar");
}

#[test]
fn service_shutdown_stops_avatar_queue() {
    let (t, f, _) = fixture(&["slow@example.com"], None);
    let clock = FakeClock::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let finished = Arc::new(Mutex::new(finished_tx));
    let fake = {
        let release = release.clone();
        let finished = finished.clone();
        FakeFetcher::new(move |_| {
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv().unwrap();
            finished.lock().unwrap().send(()).unwrap();
            Ok(image_response("image/png", PNG))
        })
    };
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), None, true);
    let request = avatars_request(&f, &["slow@example.com"]);
    assert_eq!(f.service.get_avatars(request).unwrap().pending, 1);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let start = Instant::now();
    f.service.shutdown();
    assert!(start.elapsed() < Duration::from_secs(1), "Service::shutdown waited for the avatar download");
    release_tx.send(()).unwrap();
    finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(t);
}

#[test]
fn notice_batches_at_twenty_and_empty_queue_only_with_new_saves() {
    let emails = (0..21).map(|index| format!("user{index}@example.com")).collect::<Vec<_>>();
    let email_refs = emails.iter().map(String::as_str).collect::<Vec<_>>();
    let (t, f, _) = fixture(&["fixture@example.com"], None);
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|_| Ok(image_response("image/png", PNG)));
    let (notifier, notices) = notice_sink();
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), Some(notifier), true);
    let request = avatars_request(&f, &email_refs);
    assert_eq!(f.service.get_avatars(request.clone()).unwrap().pending, 21);
    wait_until("two avatar notices", || notices.lock().unwrap().len() == 2);
    assert_eq!(*notices.lock().unwrap(), vec![Notice::AvatarsReady(1), Notice::AvatarsReady(2)]);
    let result = f.service.get_avatars(request).unwrap();
    assert_eq!(result.avatars.len(), 21);
    assert_eq!(result.pending, 0);
    assert_eq!(fake.count(), 21);
    assert_eq!(*notices.lock().unwrap(), vec![Notice::AvatarsReady(1), Notice::AvatarsReady(2)]);
    f.service.shutdown();
    drop(t);
}

#[test]
fn fifo_and_single_worker() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let calls = Arc::new(AtomicUsize::new(0));
    let fake = {
        let release = release.clone();
        let calls = calls.clone();
        FakeFetcher::new(move |_| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                entered_tx.send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
            }
            Ok(image_response("image/png", PNG))
        })
    };
    let svc = AvatarService::new(data.root.join("fifo"), fake.clone(), clock.clock(), None);
    let one = job("one@example.com", AvatarSource::Gravatar, &[]);
    let two = job("two@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![one.clone(), two.clone()]).1, 2);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(fake.urls().len(), 1, "second job started before the first completed");
    assert_eq!(fake.max_active.load(Ordering::SeqCst), 1);
    release_tx.send(()).unwrap();
    wait_until("second job", || fake.count() == 2);
    let urls = fake.urls();
    assert!(urls[0].contains(&sha256_hex(b"one@example.com")));
    assert!(urls[1].contains(&sha256_hex(b"two@example.com")));
    assert_eq!(fake.max_active.load(Ordering::SeqCst), 1);
    wait_until("fifo cached", || svc.get(vec![one.clone(), two.clone()]).1 == 0);
    svc.shutdown();
}

#[test]
fn stale_query_rejected() {
    let (t, mut f, _) = fixture(&["alice@example.com"], None);
    let clock = FakeClock::new();
    let fake = FakeFetcher::new(|_| Ok(image_response("image/png", PNG)));
    let _data = bind_avatars(&f, fake.clone(), clock.clock(), None, true);
    let old = avatars_request(&f, &["alice@example.com"]);
    f.refresh_graph();
    let error = f.service.get_avatars(old).unwrap_err();
    assert_eq!(error.code, ErrorCode::StaleSession);
    assert!(fake.urls().is_empty());
    f.service.shutdown();
    drop(t);
}

const FALLBACK_GIF: &[u8] = b"\x89PNG\r\n\x1a\nfallback-avatar";

fn encoded_email(email: &str) -> String {
    let mut encoded = String::new();
    for byte in email.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(*byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn primary_failure_case(data: &TestRepo, clock: &FakeClock, source: AvatarSource, email: &str, label: &str, mode: &'static str) {
    let (api_url, avatar_url, download_url, github) = match &source {
        AvatarSource::GitHub { owner, repo } => {
            let api = format!("https://api.github.com/repos/{owner}/{repo}/commits/aaa");
            let avatar = format!("https://avatars.githubusercontent.com/u/{owner}?v=4");
            let download = format!("{avatar}&s=162");
            (api, avatar, download, true)
        }
        AvatarSource::GitLab => {
            let api = format!("https://gitlab.com/api/v4/avatar?email={}&size=162", encoded_email(email.trim()));
            let avatar = format!("https://gitlab.com/u/{label}.png");
            (api, avatar.clone(), avatar, false)
        }
        AvatarSource::Gravatar => panic!("primary source only"),
    };
    let api_expected = api_url.clone();
    let download_expected = download_url.clone();
    let big_body = vec![0xAB; 512 * 1024 + 1];
    let fake = FakeFetcher::new(move |url| {
        if url == api_url {
            return Ok(if github { github_json(&avatar_url) } else { gitlab_json(&avatar_url) });
        }
        if url == download_url {
            return match mode {
                "status" => Ok(response(500, &[], b"")),
                "mime" => Ok(image_response("text/html", b"<html>")),
                "big" => Ok(image_response("image/png", &big_body)),
                "network" => Err(FetchError::Network("offline".into())),
                "too_large" => Err(FetchError::TooLarge),
                _ => panic!("unknown mode {mode}"),
            };
        }
        if url.starts_with("https://secure.gravatar.com/avatar/") {
            return Ok(image_response("image/gif", FALLBACK_GIF));
        }
        panic!("unexpected URL {url}")
    });
    let svc = AvatarService::new(data.root.join(format!("primary-{label}-{mode}")), fake.clone(), clock.clock(), None);
    let requested = job(email, source, &["aaa"]);
    assert_eq!(svc.get(vec![requested.clone()]).1, 1, "{label}/{mode}");
    let avatar = wait_service_avatar(&svc, vec![requested], email);
    assert_eq!(avatar.data_url, format!("data:image/gif;base64,{}", base64(FALLBACK_GIF)), "{label}/{mode}");
    let urls = fake.urls();
    assert!(urls.iter().any(|url| url == &api_expected), "{label}/{mode}: {urls:?}");
    assert!(urls.iter().any(|url| url == &download_expected), "{label}/{mode}: {urls:?}");
    assert!(urls.iter().any(|url| url.starts_with("https://secure.gravatar.com/avatar/")), "{label}/{mode}: {urls:?}");
    svc.shutdown();
}

#[test]
fn primary_image_failures_fall_back_to_gravatar() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    for mode in ["status", "mime", "big", "network", "too_large"] {
        for gitlab in [false, true] {
            let label = format!("{}{}", if gitlab { "gitlab" } else { "github" }, mode);
            let email = format!("{label}@example.com");
            let source = if gitlab {
                AvatarSource::GitLab
            } else {
                AvatarSource::GitHub { owner: label.clone(), repo: "r".into() }
            };
            primary_failure_case(&data, &clock, source, &email, &label, mode);
        }
    }
}

#[test]
fn notice_is_sent_when_the_queue_ends_after_a_drop() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let good = sha256_hex(b"good@example.com");
    let bad = sha256_hex(b"bad@example.com");
    let fake = FakeFetcher::new(move |url| {
        if url.contains(&good) {
            Ok(image_response("image/png", PNG))
        } else if url.contains(&bad) {
            Ok(response(500, &[], b""))
        } else {
            panic!("unexpected URL {url}")
        }
    });
    let (notifier, notices) = notice_sink();
    let svc = AvatarService::new(data.root.join("notice-drop"), fake.clone(), clock.clock(), Some(notifier));
    let first = job("good@example.com", AvatarSource::Gravatar, &[]);
    let second = job("bad@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![first.clone(), second]).1, 2);
    wait_until("batch-end notice", || notices.lock().unwrap().len() == 1);
    assert_eq!(*notices.lock().unwrap(), vec![Notice::AvatarsReady(1)]);
    let cached = svc.get(vec![first]);
    assert_eq!(cached.0.len(), 1);
    assert_eq!(cached.1, 0);
    assert_eq!(*notices.lock().unwrap(), vec![Notice::AvatarsReady(1)], "empty queue re-sent a notice");
    svc.shutdown();
}

#[test]
fn shutdown_stops_gravatar_follow_up_request() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (follow_tx, follow_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let entered = Arc::new(Mutex::new(entered_tx));
    let follow = Arc::new(Mutex::new(follow_tx));
    let fake = {
        let release = release.clone();
        let entered = entered.clone();
        let follow = follow.clone();
        FakeFetcher::new(move |url| {
            if url.ends_with("&d=404") {
                entered.lock().unwrap().send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
                return Ok(response(404, &[], b""));
            }
            follow.lock().unwrap().send(url.to_owned()).ok();
            Ok(image_response("image/png", PNG))
        })
    };
    let svc = AvatarService::new(data.root.join("stop-gravatar"), fake.clone(), clock.clock(), None);
    let requested = job("stop-gravatar@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![requested]).1, 1);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    svc.shutdown();
    release_tx.send(()).unwrap();
    assert!(follow_rx.recv_timeout(Duration::from_secs(5)).is_err(), "Gravatar identicon requested after shutdown");
    assert_eq!(fake.count(), 1);
}

#[test]
fn shutdown_stops_github_follow_up_request() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let api = "https://api.github.com/repos/o/r/commits/aaa";
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (follow_tx, follow_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let entered = Arc::new(Mutex::new(entered_tx));
    let follow = Arc::new(Mutex::new(follow_tx));
    let fake = {
        let release = release.clone();
        let entered = entered.clone();
        let follow = follow.clone();
        FakeFetcher::new(move |url| {
            if url == api {
                entered.lock().unwrap().send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
                return Ok(github_json("https://avatars.githubusercontent.com/u/1?v=4"));
            }
            follow.lock().unwrap().send(url.to_owned()).ok();
            Ok(image_response("image/png", PNG))
        })
    };
    let svc = AvatarService::new(data.root.join("stop-github"), fake.clone(), clock.clock(), None);
    let requested = job("stop-github@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["aaa"]);
    assert_eq!(svc.get(vec![requested]).1, 1);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    svc.shutdown();
    release_tx.send(()).unwrap();
    assert!(follow_rx.recv_timeout(Duration::from_secs(5)).is_err(), "avatar downloaded after shutdown");
    assert_eq!(fake.count(), 1);
}

#[test]
fn clear_stops_follow_up_request() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (follow_tx, follow_rx) = mpsc::channel();
    let release = Arc::new(Mutex::new(release_rx));
    let entered = Arc::new(Mutex::new(entered_tx));
    let follow = Arc::new(Mutex::new(follow_tx));
    let fake = {
        let release = release.clone();
        let entered = entered.clone();
        let follow = follow.clone();
        FakeFetcher::new(move |url| {
            if url.ends_with("&d=404") {
                entered.lock().unwrap().send(()).unwrap();
                release.lock().unwrap().recv().unwrap();
                return Ok(response(404, &[], b""));
            }
            follow.lock().unwrap().send(url.to_owned()).ok();
            Ok(image_response("image/png", PNG))
        })
    };
    let svc = AvatarService::new(data.root.join("clear-follow"), fake.clone(), clock.clock(), None);
    let requested = job("clear-follow@example.com", AvatarSource::Gravatar, &[]);
    assert_eq!(svc.get(vec![requested]).1, 1);
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(svc.clear().unwrap(), 0);
    release_tx.send(()).unwrap();
    assert!(follow_rx.recv_timeout(Duration::from_secs(5)).is_err(), "identicon requested after clear");
    assert_eq!(fake.count(), 1);
    svc.shutdown();
}

#[test]
fn github_422_with_zero_remaining_pauses_before_next_commit() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let reset = base_time().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600;
    let reset_header = reset.to_string();
    let first = Arc::new(AtomicBool::new(true));
    let api = "https://api.github.com/repos/o/r/commits/aaa";
    let next = "https://api.github.com/repos/o/r/commits/bbb";
    let download = "https://avatars.githubusercontent.com/u/422?v=4&s=162";
    let fake = {
        let first = first.clone();
        FakeFetcher::new(move |url| {
            if url == api {
                if first.swap(false, Ordering::SeqCst) {
                    Ok(response(422, &[("x-ratelimit-remaining", "0"), ("x-ratelimit-reset", &reset_header)], b""))
                } else {
                    Ok(github_json("https://avatars.githubusercontent.com/u/422?v=4"))
                }
            } else if url == next {
                Ok(github_json("https://avatars.githubusercontent.com/u/422?v=4"))
            } else if url == download {
                Ok(image_response("image/png", PNG))
            } else {
                panic!("unexpected URL {url}")
            }
        })
    };
    let svc = AvatarService::new(data.root.join("rate422"), fake.clone(), clock.clock(), None);
    let requested = job("rate422@example.com", AvatarSource::GitHub { owner: "o".into(), repo: "r".into() }, &["aaa", "bbb"]);
    assert_eq!(svc.get(vec![requested.clone()]).1, 1);
    wait_until("422 request", || fake.count() >= 1);
    clock.advance(Duration::from_secs(599));
    assert_eq!(svc.get(vec![requested.clone()]).1, 1);
    assert_eq!(fake.count(), 1, "zero remaining must pause until the reset, before following the 422");
    clock.advance(Duration::from_secs(2));
    let _ = svc.get(vec![requested.clone()]);
    let avatar = wait_service_avatar(&svc, vec![requested], "rate422@example.com");
    assert!(avatar.data_url.starts_with("data:image/png"));
    let urls = fake.urls();
    assert!(!urls.iter().any(|url| url.as_str() == next), "422 skipped the pause and requested the next commit: {urls:?}");
    assert_eq!(urls.iter().filter(|url| url.as_str() == api).count(), 2, "{urls:?}");
    assert_eq!(urls.iter().filter(|url| url.as_str() == download).count(), 1, "{urls:?}");
    svc.shutdown();
}

#[test]
fn paused_jobs_resume_in_enqueue_order() {
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let reset = base_time().duration_since(UNIX_EPOCH).unwrap().as_secs() + 600;
    let reset_header = reset.to_string();
    let a_api = "https://api.github.com/repos/a/r/commits/aaa";
    let b_api = "https://api.github.com/repos/b/r/commits/bbb";
    let a_download = "https://avatars.githubusercontent.com/u/a?v=4&s=162";
    let b_download = "https://avatars.githubusercontent.com/u/b?v=4&s=162";
    let a_first = Arc::new(AtomicBool::new(true));
    let b_first = Arc::new(AtomicBool::new(true));
    let fake = {
        let a_first = a_first.clone();
        let b_first = b_first.clone();
        FakeFetcher::new(move |url| {
            if url == a_api {
                if a_first.swap(false, Ordering::SeqCst) {
                    Ok(response(403, &[("x-ratelimit-reset", &reset_header)], b""))
                } else {
                    Ok(github_json("https://avatars.githubusercontent.com/u/a?v=4"))
                }
            } else if url == b_api {
                if b_first.swap(false, Ordering::SeqCst) {
                    Ok(response(403, &[("x-ratelimit-reset", &reset_header)], b""))
                } else {
                    Ok(github_json("https://avatars.githubusercontent.com/u/b?v=4"))
                }
            } else if url == a_download || url == b_download {
                Ok(image_response("image/png", PNG))
            } else {
                panic!("unexpected URL {url}")
            }
        })
    };
    let svc = AvatarService::new(data.root.join("pause-order"), fake.clone(), clock.clock(), None);
    let a = job("a@example.com", AvatarSource::GitHub { owner: "a".into(), repo: "r".into() }, &["aaa"]);
    let b = job("b@example.com", AvatarSource::GitHub { owner: "b".into(), repo: "r".into() }, &["bbb"]);
    assert_eq!(svc.get(vec![a.clone(), b.clone()]).1, 2);
    wait_until("both rate limited", || fake.count() == 2);
    let variant = job(" A@Example.com ", AvatarSource::GitHub { owner: "a".into(), repo: "r".into() }, &["aaa"]);
    assert_eq!(svc.get(vec![variant]).1, 2, "paused job must stay deduplicated by normalized email");
    clock.advance(Duration::from_secs(601));
    let _ = svc.get(vec![a.clone(), b.clone()]);
    wait_until("paused jobs cached", || svc.get(vec![a.clone(), b.clone()]).0.len() == 2);
    let urls = fake.urls();
    let api_order = urls.iter()
        .filter(|url| url.as_str() == a_api || url.as_str() == b_api)
        .map(String::as_str)
        .collect::<Vec<_>>();
    assert_eq!(api_order, vec![a_api, b_api, a_api, b_api], "paused jobs resumed out of enqueue order: {urls:?}");
    assert_eq!(fake.max_active.load(Ordering::SeqCst), 1);
    svc.shutdown();
}

#[test]
fn clear_requires_configuration() {
    let t = TestRepo::empty();
    let service = treering_core::service::Service::new(
        treering_core::git::Runner::new(),
        treering_core::git::DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] },
    );
    let error = service.clear_avatar_cache(ClearAvatarCacheRequest { request_id: "clear".into() }).unwrap_err();
    assert_eq!(error.code, ErrorCode::NotConfigured);
    drop(t);
}
