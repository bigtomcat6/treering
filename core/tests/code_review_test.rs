mod common;

use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use common::{git_binary, graph_options, load_graph, TestRepo, TestService};
use treering_core::{
    exec::UserEnv,
    git::{DiscoveryEnv, Runner},
    store::Clock,
    types::*,
};

const BASE_MS: u64 = 1_700_000_000_000;
const HOUR_MS: u64 = 3_600_000;
const DAY_MS: u64 = 24 * HOUR_MS;

struct FakeClock {
    now: Arc<Mutex<SystemTime>>,
}

impl FakeClock {
    fn new() -> Self {
        Self { now: Arc::new(Mutex::new(UNIX_EPOCH + Duration::from_millis(BASE_MS))) }
    }
    fn clock(&self) -> Clock {
        let now = self.now.clone();
        Arc::new(move || *now.lock().unwrap())
    }
    fn advance_ms(&self, ms: u64) { *self.now.lock().unwrap() += Duration::from_millis(ms); }
}

struct Opened {
    service: TestService,
    repo: RepoInfo,
    _home: TestRepo,
}

fn opened(t: &TestRepo, data: &TestRepo, clock: &FakeClock, bind: bool) -> Opened {
    let home = TestRepo::empty();
    let global = home.root.join("gitconfig");
    std::fs::write(&global, b"[user]\n\tname = Fixture\n\temail = fixture@example.invalid\n").unwrap();
    let service = TestService::new(Runner::new(), DiscoveryEnv { path: std::env::var_os("PATH"), excluded: vec![] });
    service.set_user_env(UserEnv::for_test(&home.root, &global, &git_binary()));
    service.set_clock(clock.clock());
    if bind { service.bind_data_dir(data.root.clone()).unwrap(); }
    assert_eq!(service.bootstrap().unwrap().git, GitState::Ready);
    let repo = service.add_and_open(&t.root).unwrap();
    Opened { service, repo, _home: home }
}

fn graph(o: &Opened) -> GraphResult {
    load_graph(&o.service, &o.repo.repo_id, GraphSelection::All, graph_options(), 200)
}

fn details(o: &Opened, query_id: &str, target: ChangeTarget) -> ChangeDetailsResult {
    o.service.get_change_details(ChangeDetailsRequest {
        request_id: "details".into(), repo_id: o.repo.repo_id.clone(), query_id: query_id.into(), target,
    }).unwrap()
}

fn details_paths(details: &ChangeDetailsResult) -> Vec<String> {
    details.files.iter()
        .map(|file| file.to.as_ref().or(file.from.as_ref()).expect("details file has a side").display_path.clone())
        .collect()
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut names = std::fs::read_dir(dir).unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn repo_key_hex(root: &std::path::Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut key = String::new();
    for byte in root.as_os_str().as_bytes() {
        key.push_str(&format!("{byte:02x}"));
    }
    key
}

fn update(o: &Opened, op: CodeReviewOp) -> Result<CodeReviewResult, AppError> {
    o.service.update_code_review(UpdateCodeReviewRequest {
        request_id: "review".into(), repo_id: o.repo.repo_id.clone(), op,
    })
}

fn start(o: &Opened, details: &ChangeDetailsResult) -> Result<CodeReviewResult, AppError> {
    update(o, CodeReviewOp::Start { details_id: details.details_id.clone() })
}

fn list(o: &Opened) -> Result<CodeReviewList, AppError> {
    o.service.list_code_reviews(ListCodeReviewsRequest {
        request_id: "list".into(), repo_id: o.repo.repo_id.clone(),
    })
}

fn commit_target(oid: &str) -> ChangeTarget { ChangeTarget::Commit { oid: oid.into() } }

#[test]
fn start_from_commit_details_and_complete() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    for name in ["a.txt", "b.txt", "c.txt"] { t.write(name.as_bytes(), format!("{name}\n").as_bytes()); }
    let head = t.commit("three files");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    let paths = details_paths(&d);
    assert_eq!(paths.len(), 3);

    let started = start(&o, &d).unwrap().review.expect("review state");
    assert_eq!(started.review_id, head);
    assert_eq!(started.remaining_files, paths);
    for (index, path) in paths.iter().enumerate() {
        let result = update(&o, CodeReviewOp::Mark {
            review_id: head.clone(), paths: vec![path.clone()], reviewed: true,
        }).unwrap();
        if index + 1 == paths.len() {
            assert!(result.review.is_none(), "marking the last file completes the review");
        } else {
            assert_eq!(result.review.expect("remaining review").remaining_files.len(), paths.len() - index - 1);
        }
    }
    assert!(list(&o).unwrap().reviews.is_empty());
}

#[test]
fn compare_review_id() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let from = t.commit("first");
    t.write(b"a.txt", b"two\n");
    let to = t.commit("second");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, ChangeTarget::Compare {
        from: CompareEnd::Commit { oid: from.clone() }, to: CompareEnd::Commit { oid: to.clone() },
    });
    assert!(matches!(d.target, ResolvedChangeTarget::Compare { .. }));
    assert!(!d.files.is_empty());
    let state = start(&o, &d).unwrap().review.expect("compare review");
    assert_eq!(state.review_id, format!("{from}-{to}"));
}

#[test]
fn details_carry_code_review_without_refresh() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    t.write(b"b.txt", b"one\n");
    let head = t.commit("two files");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    let started = start(&o, &d).unwrap().review.expect("review state");
    assert_eq!(started.last_active, BASE_MS);

    clock.advance_ms(HOUR_MS);
    let again = details(&o, &g.query_id, commit_target(&head));
    let carried = again.code_review.expect("details carry the review");
    assert_eq!(carried.review_id, head);
    assert_eq!(carried.last_active, BASE_MS, "details must not refresh lastActive");
    assert_eq!(carried.remaining_files, started.remaining_files);
}

#[test]
fn stash_and_uncommitted_cannot_start() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"tracked.txt", b"one\n");
    t.write(b"other.txt", b"one\n");
    let base = t.commit("base");
    t.write(b"tracked.txt", b"two\n");
    t.git(&["stash", "push", "-m", "fixture stash"]);
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let stash_id = g.commits.iter().find_map(|commit| commit.stash.as_ref().map(|stash| stash.stash_id.clone()))
        .expect("stash node in graph");

    let stash = details(&o, &g.query_id, ChangeTarget::Stash { stash_id });
    assert!(matches!(stash.target, ResolvedChangeTarget::Stash { .. }));
    assert_eq!(start(&o, &stash).unwrap_err().code, ErrorCode::InvalidRequest);

    let uncommitted = details(&o, &g.query_id, ChangeTarget::Uncommitted);
    assert!(matches!(uncommitted.target, ResolvedChangeTarget::Uncommitted { .. }));
    assert_eq!(start(&o, &uncommitted).unwrap_err().code, ErrorCode::InvalidRequest);

    let compare = details(&o, &g.query_id, ChangeTarget::Compare {
        from: CompareEnd::Commit { oid: base }, to: CompareEnd::Uncommitted,
    });
    assert!(matches!(compare.target, ResolvedChangeTarget::Compare { .. }));
    assert_eq!(start(&o, &compare).unwrap_err().code, ErrorCode::InvalidRequest);
}

#[test]
fn persisted_across_service_restart() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let first = opened(&t, &data, &clock, true);
    let g = graph(&first);
    let d = details(&first, &g.query_id, commit_target(&head));
    let state = start(&first, &d).unwrap().review.expect("review state");
    drop(first);

    let second = opened(&t, &data, &clock, true);
    let g = graph(&second);
    let reviews = list(&second).unwrap().reviews;
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].review_id, head);
    assert_eq!(reviews[0].last_active, state.last_active);
    assert_eq!(reviews[0].remaining, state.remaining_files.len() as u64);
    assert!(!g.query_id.is_empty());
}

#[test]
fn expired_after_90_days() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    start(&o, &d).unwrap();

    clock.advance_ms(90 * DAY_MS + 1);
    let again = details(&o, &g.query_id, commit_target(&head));
    assert!(again.code_review.is_none());
    let reviews = list(&o).unwrap().reviews;
    assert!(reviews.is_empty());
}

#[test]
fn details_do_not_create_review_store() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let before = names(&data.root);
    assert!(!before.iter().any(|name| name.starts_with("code-reviews.json")), "{before:?}");

    let d = details(&o, &g.query_id, commit_target(&head));
    assert!(d.code_review.is_none());
    assert_eq!(names(&data.root), before, "details must not create Code Review files");
}

#[test]
fn details_leave_existing_reviews_byte_identical() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let base = t.commit("one");
    t.write(b"b.txt", b"two\n");
    let head = t.commit("two");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    let paths = details_paths(&d);

    let file = data.root.join("code-reviews.json");
    let key = repo_key_hex(&std::fs::canonicalize(&t.root).unwrap());
    let mut records = serde_json::Map::new();
    records.insert(head.clone(), serde_json::json!({
        "lastActive": BASE_MS,
        "lastViewedFile": paths.first().cloned(),
        "files": paths.clone(),
        "remainingFiles": paths.clone(),
    }));
    records.insert(base.clone(), serde_json::json!({
        "lastActive": BASE_MS - 91 * DAY_MS,
        "lastViewedFile": null,
        "files": ["a.txt"],
        "remainingFiles": ["a.txt"],
    }));
    let mut repos = serde_json::Map::new();
    repos.insert(key.clone(), serde_json::Value::Object(records));
    repos.insert("2f61".into(), serde_json::json!({
        "0123456789abcdef0123456789abcdef01234567": {
            "lastActive": 0,
            "lastViewedFile": null,
            "files": ["gone.txt"],
            "remainingFiles": ["gone.txt"],
        },
    }));
    let seeded = serde_json::to_vec(&serde_json::json!({"version":1,"repos":repos})).unwrap();
    std::fs::write(&file, &seeded).unwrap();
    let before_modified = std::fs::metadata(&file).unwrap().modified().unwrap();
    let before_names = names(&data.root);

    clock.advance_ms(HOUR_MS);
    let carried = details(&o, &g.query_id, commit_target(&head)).code_review.expect("existing review is carried");
    assert_eq!(carried.review_id, head);
    assert_eq!(carried.last_active, BASE_MS, "details must not refresh lastActive");
    assert_eq!(carried.last_viewed_file.as_deref(), paths.first().map(String::as_str));
    assert_eq!(carried.remaining_files, paths);
    assert!(details(&o, &g.query_id, commit_target(&base)).code_review.is_none(), "expired records are hidden from details");

    assert_eq!(std::fs::read(&file).unwrap(), seeded, "details must not create, overwrite, or prune code-reviews.json");
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), before_modified, "details must not replace the store file");
    assert_eq!(names(&data.root), before_names, "details must not add temporary or quarantine files");

    // Registered review operations still own retention pruning and writes.
    let reviews = list(&o).unwrap().reviews;
    assert_eq!(reviews.iter().map(|review| review.review_id.clone()).collect::<Vec<_>>(), vec![head.clone()]);
    assert_eq!(reviews[0].last_active, BASE_MS);
    let pruned = std::fs::read(&file).unwrap();
    assert!(!pruned.windows(base.len()).any(|window| window == base.as_bytes()), "list must prune expired records");
    assert!(pruned.windows(head.len()).any(|window| window == head.as_bytes()), "list must keep active records");

    let updated = update(&o, CodeReviewOp::SetLastViewed { review_id: head.clone(), path: Some("b.txt".into()) }).unwrap();
    assert_eq!(updated.review.expect("review remains").last_active, BASE_MS + HOUR_MS);
    let written: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(written["repos"][key.as_str()][head.as_str()]["lastActive"], BASE_MS + HOUR_MS);
}

#[test]
fn end_specific_and_end_all() {
    let a = TestRepo::new(ObjectFormat::Sha1);
    a.write(b"a.txt", b"one\n");
    let a1 = a.commit("a1");
    a.write(b"b.txt", b"two\n");
    let a2 = a.commit("a2");
    let b = TestRepo::new(ObjectFormat::Sha1);
    b.write(b"b.txt", b"one\n");
    let b1 = b.commit("b1");
    let data = TestRepo::empty();
    let clock = FakeClock::new();

    let service_a = opened(&a, &data, &clock, true);
    let ga = graph(&service_a);
    let d1 = details(&service_a, &ga.query_id, commit_target(&a1));
    let start1 = start(&service_a, &d1).unwrap().review.expect("first review");
    clock.advance_ms(1);
    let d2 = details(&service_a, &ga.query_id, commit_target(&a2));
    let start2 = start(&service_a, &d2).unwrap().review.expect("second review");
    let listed_a = list(&service_a).unwrap().reviews;
    assert_eq!(listed_a.iter().map(|review| review.review_id.clone()).collect::<Vec<_>>(), vec![start2.review_id.clone(), start1.review_id.clone()]);

    let service_b = opened(&b, &data, &clock, true);
    let gb = graph(&service_b);
    let db = details(&service_b, &gb.query_id, commit_target(&b1));
    let start_b = start(&service_b, &db).unwrap().review.expect("other repo review");

    let ended = update(&service_a, CodeReviewOp::End { review_id: start1.review_id.clone() }).unwrap();
    assert!(ended.review.is_none());
    let reviews = list(&service_a).unwrap().reviews;
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0].review_id, start2.review_id);

    let all = update(&service_a, CodeReviewOp::EndAll {}).unwrap();
    assert!(all.review.is_none());
    assert!(list(&service_a).unwrap().reviews.is_empty());
    let other = list(&service_b).unwrap().reviews;
    assert_eq!(other.len(), 1);
    assert_eq!(other[0].review_id, start_b.review_id);
    assert_eq!(other[0].remaining, start_b.remaining_files.len() as u64);
}

#[test]
fn unbound_data_dir() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, false);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    assert!(d.code_review.is_none());
    assert_eq!(d.warnings.len(), 0);

    assert_eq!(start(&o, &d).unwrap_err().code, ErrorCode::NotConfigured);
    assert_eq!(list(&o).unwrap_err().code, ErrorCode::NotConfigured);
}

#[test]
fn non_utf8_path_review_roundtrip() {
    // macOS filesystems reject raw non-UTF-8 names, so build the tree and
    // commit with Git plumbing (`git_bytes`), as the plan requires.
    let t = TestRepo::new(ObjectFormat::Sha1);
    let blob = t.blob(b"latin-1 name\n");
    let tree = t.tree(&[(b"caf\xe9.txt", "100644", &blob)]);
    let head = t.commit_object(&tree, &[]);
    t.git(&["update-ref", "HEAD", &head]);
    let escaped = "caf\\xE9.txt".to_string();
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);
    let d = details(&o, &g.query_id, commit_target(&head));
    assert_eq!(details_paths(&d), vec![escaped.clone()]);

    let state = start(&o, &d).unwrap().review.expect("review state");
    assert_eq!(state.remaining_files, vec![escaped.clone()]);
    let done = update(&o, CodeReviewOp::Mark {
        review_id: head, paths: vec![escaped], reviewed: true,
    }).unwrap();
    assert!(done.review.is_none());
    assert!(list(&o).unwrap().reviews.is_empty());
}

#[test]
fn details_leave_invalid_review_files_for_explicit_quarantine() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let clock = FakeClock::new();
    let mut oversized = br#"{"version":1,"repos":{}}"#.to_vec();
    oversized.resize(8 * 1024 * 1024 + 1, b' ');
    for (case, bytes) in [
        ("malformed", b"{".as_slice()),
        ("unsupported version", br#"{"version":2,"repos":{}}"#.as_slice()),
        ("oversized", oversized.as_slice()),
    ] {
        let data = TestRepo::empty();
        let o = opened(&t, &data, &clock, true);
        let g = graph(&o);
        let file = data.root.join("code-reviews.json");
        std::fs::write(&file, bytes).unwrap();
        let before = names(&data.root);
        let modified = std::fs::metadata(&file).unwrap().modified().unwrap();

        let d = details(&o, &g.query_id, commit_target(&head));
        assert_eq!(names(&data.root), before, "details changed directory entries for {case}");
        assert!(std::fs::read(&file).unwrap() == bytes, "details changed bytes for {case}");
        assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), modified, "details rewrote {case}");
        assert!(d.code_review.is_none(), "{case}");
        assert!(d.warnings.iter().any(|w| w.code == "codeReviewUnavailable"), "{case}: {:?}", d.warnings);
        assert!(!d.warnings.iter().any(|w| w.code == "storeQuarantined"), "{case}: {:?}", d.warnings);

        assert!(list(&o).unwrap().reviews.is_empty(), "{case}");
        let quarantine = names(&data.root).into_iter()
            .find(|name| name.starts_with("code-reviews.json.corrupt-"))
            .expect("explicit review list still quarantines invalid files");
        assert!(std::fs::read(data.root.join(quarantine)).unwrap() == bytes, "quarantine changed bytes for {case}");
    }
}

#[test]
fn unreadable_review_file_does_not_break_details() {
    let t = TestRepo::new(ObjectFormat::Sha1);
    t.write(b"a.txt", b"one\n");
    let head = t.commit("one");
    let data = TestRepo::empty();
    let clock = FakeClock::new();
    let o = opened(&t, &data, &clock, true);
    let g = graph(&o);

    let d = details(&o, &g.query_id, commit_target(&head));
    start(&o, &d).unwrap();

    // Make the valid store unreadable without deleting its bytes: a directory at
    // the same path makes the JSON read fail, so details must succeed with a
    // warning and a null codeReview, then recover once the file is back.
    let file = data.root.join("code-reviews.json");
    let saved = data.root.join("code-reviews.saved");
    std::fs::rename(&file, &saved).unwrap();
    std::fs::create_dir(&file).unwrap();
    let failed = details(&o, &g.query_id, commit_target(&head));
    std::fs::remove_dir(&file).unwrap();
    std::fs::rename(&saved, &file).unwrap();
    assert!(failed.code_review.is_none());
    assert!(failed.warnings.iter().any(|warning| warning.code == "codeReviewUnavailable"), "{:?}", failed.warnings);

    let again = details(&o, &g.query_id, commit_target(&head));
    assert!(again.code_review.is_some());
}
