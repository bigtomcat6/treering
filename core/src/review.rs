use crate::{
    session::error,
    store::JsonStore,
    types::{AppError, CodeReviewState, CodeReviewSummary, CompareEnd, ErrorCode, ResolvedChangeTarget, Warning, MAX_SAFE_INTEGER},
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashSet},
    os::unix::ffi::OsStrExt,
    path::Path,
};

const FILE_MAX: usize = 8 * 1024 * 1024;
const RETENTION_MS: u64 = 90 * 24 * 3600 * 1000;
const MAX_PATHS: usize = 10_000;
const MAX_REVIEWS: usize = 1_000;

pub(crate) struct ReviewStore {
    store: JsonStore,
}

struct Record {
    last_active: u64,
    last_viewed_file: Option<String>,
    files: Vec<String>,
    remaining_files: Vec<String>,
}

impl Record {
    fn state(&self, id: &str) -> CodeReviewState {
        CodeReviewState {
            review_id: id.into(),
            last_active: self.last_active,
            last_viewed_file: self.last_viewed_file.clone(),
            remaining_files: self.remaining_files.clone(),
        }
    }
}

fn narrow(files: &[String], remaining: &[String]) -> (Vec<String>, Vec<String>) {
    let mut seen: HashSet<String> = HashSet::new();
    let files = files.iter().filter(|path| seen.insert((*path).clone())).cloned().collect::<Vec<String>>();
    let present: HashSet<&str> = remaining.iter().map(String::as_str).collect();
    let remaining = files.iter().filter(|path| present.contains(path.as_str())).cloned().collect();
    (files, remaining)
}

fn valid_review_id(value: &str) -> bool {
    fn oid(part: &str) -> bool {
        matches!(part.len(), 40 | 64) && part.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
    match value.split_once('-') {
        Some((from, to)) => oid(from) && oid(to) && from.len() == to.len(),
        None => oid(value),
    }
}

fn text_array(value: &Value, max: usize) -> Option<Vec<String>> {
    let array = value.as_array()?;
    if array.len() > max { return None; }
    array.iter().map(|item| item.as_str().map(str::to_owned)).collect()
}

fn parse_record(value: &Value) -> Option<Record> {
    let object = value.as_object()?;
    let last_active = object.get("lastActive")?.as_u64()?;
    if last_active as i128 > MAX_SAFE_INTEGER { return None; }
    let last_viewed_file = match object.get("lastViewedFile")? {
        Value::Null => None,
        Value::String(path) => Some(path.clone()),
        _ => return None,
    };
    let files = text_array(object.get("files")?, MAX_PATHS)?;
    let remaining_files = text_array(object.get("remainingFiles")?, MAX_PATHS)?;
    let (files, remaining_files) = narrow(&files, &remaining_files);
    Some(Record { last_active, last_viewed_file, files, remaining_files })
}

fn parse(value: Option<Value>) -> BTreeMap<String, BTreeMap<String, Record>> {
    let mut repos = BTreeMap::new();
    let Some(value) = value else { return repos };
    let Some(repos_value) = value.get("repos").and_then(Value::as_object) else { return repos };
    for (repo, records) in repos_value {
        let Some(records) = records.as_object() else { continue };
        let mut parsed = BTreeMap::new();
        for (id, record) in records {
            if valid_review_id(id) {
                if let Some(record) = parse_record(record) { parsed.insert(id.clone(), record); }
            }
        }
        if !parsed.is_empty() { repos.insert(repo.clone(), parsed); }
    }
    repos
}

fn to_value(repos: &BTreeMap<String, BTreeMap<String, Record>>) -> Value {
    let mut all = Map::new();
    for (repo, records) in repos {
        let mut record_map = Map::new();
        for (id, record) in records {
            let mut item = Map::new();
            item.insert("lastActive".into(), Value::from(record.last_active));
            item.insert("lastViewedFile".into(), record.last_viewed_file.clone().map(Value::String).unwrap_or(Value::Null));
            item.insert("files".into(), Value::Array(record.files.iter().cloned().map(Value::String).collect()));
            item.insert("remainingFiles".into(), Value::Array(record.remaining_files.iter().cloned().map(Value::String).collect()));
            record_map.insert(id.clone(), Value::Object(item));
        }
        all.insert(repo.clone(), Value::Object(record_map));
    }
    let mut root = Map::new();
    root.insert("version".into(), Value::from(1));
    root.insert("repos".into(), Value::Object(all));
    Value::Object(root)
}

/// Drop records whose `lastActive` is earlier than 90 days before `now`.
/// Returns whether anything was removed so a read can persist the deletion.
fn prune(repos: &mut BTreeMap<String, BTreeMap<String, Record>>, now: u64) -> bool {
    let cutoff = now.saturating_sub(RETENTION_MS);
    let mut removed = false;
    for records in repos.values_mut() {
        let before = records.len();
        records.retain(|_, record| record.last_active >= cutoff);
        removed |= records.len() != before;
    }
    let before = repos.len();
    repos.retain(|_, records| !records.is_empty());
    removed |= repos.len() != before;
    removed
}

fn missing() -> AppError {
    error(ErrorCode::InvalidRequest, "没有进行中的 Code Review")
}

impl ReviewStore {
    pub(crate) fn open(dir: &Path) -> Self {
        Self { store: JsonStore::new(dir.join("code-reviews.json"), FILE_MAX) }
    }

    fn load_pruned(&self, now: u64) -> Result<(BTreeMap<String, BTreeMap<String, Record>>, Vec<Warning>, bool), AppError> {
        let loaded = self.store.load()?;
        let mut repos = parse(loaded.value);
        let pruned = prune(&mut repos, now);
        Ok((repos, loaded.warnings, pruned))
    }

    fn save(&self, repos: &BTreeMap<String, BTreeMap<String, Record>>) -> Result<(), AppError> {
        self.store.save(&to_value(repos))
    }

    pub(crate) fn start(&self, repo: &str, id: &str, files: Vec<String>, now: u64) -> Result<(CodeReviewState, Vec<Warning>), AppError> {
        if !valid_review_id(id) { return Err(error(ErrorCode::InvalidRequest, "Code Review 标识无效")); }
        let (mut repos, warnings, _) = self.load_pruned(now)?;
        let (files, remaining_files) = narrow(&files, &files);
        if files.len() > MAX_PATHS { return Err(error(ErrorCode::OutputLimit, "Code Review 文件超过上限")); }
        let record = Record { last_active: now, last_viewed_file: None, files, remaining_files };
        let state = record.state(id);
        repos.entry(repo.to_owned()).or_default().insert(id.to_owned(), record);
        self.save(&repos)?;
        Ok((state, warnings))
    }

    pub(crate) fn mark(&self, repo: &str, id: &str, paths: &[String], reviewed: bool, now: u64) -> Result<(Option<CodeReviewState>, Vec<Warning>), AppError> {
        let (mut repos, warnings, pruned) = self.load_pruned(now)?;
        let Some(record) = repos.get_mut(repo).and_then(|records| records.get_mut(id)) else {
            if pruned { self.save(&repos)?; }
            return Err(missing());
        };
        let requested: HashSet<&str> = paths.iter().map(String::as_str).collect();
        if reviewed {
            record.remaining_files.retain(|path| !requested.contains(path.as_str()));
        } else {
            let mut keep: HashSet<String> = record.remaining_files.iter().cloned().collect();
            keep.extend(record.files.iter().filter(|path| requested.contains(path.as_str())).cloned());
            record.remaining_files = record.files.iter().filter(|path| keep.contains(path.as_str())).cloned().collect();
        }
        record.last_active = now;
        let state = if record.remaining_files.is_empty() { None } else { Some(record.state(id)) };
        if state.is_none() {
            if let Some(records) = repos.get_mut(repo) { records.remove(id); }
        }
        repos.retain(|_, records| !records.is_empty());
        self.save(&repos)?;
        Ok((state, warnings))
    }

    pub(crate) fn set_last_viewed(&self, repo: &str, id: &str, path: Option<String>, now: u64) -> Result<(CodeReviewState, Vec<Warning>), AppError> {
        let (mut repos, warnings, pruned) = self.load_pruned(now)?;
        let Some(record) = repos.get_mut(repo).and_then(|records| records.get_mut(id)) else {
            if pruned { self.save(&repos)?; }
            return Err(missing());
        };
        record.last_viewed_file = path;
        record.last_active = now;
        let state = record.state(id);
        self.save(&repos)?;
        Ok((state, warnings))
    }

    /// Plan Task 4's `end`/`end_all` carry no clock, so Task 5 calls this with
    /// the Service clock value before those two clockless removals, keeping the
    /// "expired records are removed on every read" rule inside this store.
    pub(crate) fn expire(&self, now: u64) -> Result<Vec<Warning>, AppError> {
        let (repos, warnings, pruned) = self.load_pruned(now)?;
        if pruned { self.save(&repos)?; }
        Ok(warnings)
    }

    pub(crate) fn end(&self, repo: &str, id: &str) -> Result<Vec<Warning>, AppError> {
        let loaded = self.store.load()?;
        let mut repos = parse(loaded.value);
        let Some(records) = repos.get_mut(repo) else { return Err(missing()); };
        if records.remove(id).is_none() { return Err(missing()); }
        repos.retain(|_, records| !records.is_empty());
        self.save(&repos)?;
        Ok(loaded.warnings)
    }

    pub(crate) fn end_all(&self, repo: &str) -> Result<Vec<Warning>, AppError> {
        let loaded = self.store.load()?;
        let mut repos = parse(loaded.value);
        repos.remove(repo);
        self.save(&repos)?;
        Ok(loaded.warnings)
    }

    /// Read-only details lookup. Expired records are hidden at read time but
    /// nothing is created, refreshed, pruned, or quarantined on disk.
    pub(crate) fn lookup(&self, repo: &str, id: &str, now: u64) -> Result<Option<CodeReviewState>, AppError> {
        let repos = parse(self.store.load_read_only()?);
        let cutoff = now.saturating_sub(RETENTION_MS);
        Ok(repos.get(repo).and_then(|records| records.get(id))
            .filter(|record| record.last_active >= cutoff)
            .map(|record| record.state(id)))
    }

    #[allow(dead_code)] // retained for the registered future details refresh (SP5 §3.2); details currently reads without writing
    pub(crate) fn touch(&self, repo: &str, id: &str, now: u64) -> Result<(Option<CodeReviewState>, Vec<Warning>), AppError> {
        let (mut repos, warnings, _) = self.load_pruned(now)?;
        let state = repos.get_mut(repo).and_then(|records| records.get_mut(id)).map(|record| {
            record.last_active = now;
            record.state(id)
        });
        self.save(&repos)?;
        Ok((state, warnings))
    }

    pub(crate) fn list(&self, repo: &str, now: u64) -> Result<(Vec<CodeReviewSummary>, Vec<Warning>), AppError> {
        let (repos, warnings, _) = self.load_pruned(now)?;
        let mut reviews = repos.get(repo).map(|records| records.iter().map(|(id, record)| CodeReviewSummary {
            review_id: id.clone(),
            last_active: record.last_active,
            remaining: record.remaining_files.len() as u64,
        }).collect::<Vec<_>>()).unwrap_or_default();
        reviews.sort_by(|a, b| b.last_active.cmp(&a.last_active));
        reviews.truncate(MAX_REVIEWS);
        self.save(&repos)?;
        Ok((reviews, warnings))
    }
}

pub(crate) fn repo_key(root: &Path) -> String {
    let bytes = root.as_os_str().as_bytes();
    const HEX: [u8; 16] = *b"0123456789abcdef";
    let mut key = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        key.push(HEX[(byte >> 4) as usize] as char);
        key.push(HEX[(byte & 0x0f) as usize] as char);
    }
    key
}

/// The record identity for a details target: one commit's full OID, or
/// `<from>-<to>` for a two-commit comparison. Everything else (stash,
/// uncommitted, comparison to uncommitted) cannot carry a review.
pub(crate) fn review_id(target: &ResolvedChangeTarget) -> Option<String> {
    match target {
        ResolvedChangeTarget::Commit { oid } => Some(oid.clone()),
        ResolvedChangeTarget::Compare { from: CompareEnd::Commit { oid: from }, to: CompareEnd::Commit { oid: to } } => Some(format!("{from}-{to}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{repo_key, ReviewStore};
    use crate::test_common::TestRepo;
    use crate::types::ErrorCode;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    const ID: &str = "0123456789abcdef0123456789abcdef01234567";
    const ID2: &str = "89abcdef0123456789abcdef0123456789abcdef";

    fn fixture() -> (TestRepo, ReviewStore) {
        let dir = TestRepo::empty();
        let store = ReviewStore::open(&dir.root);
        (dir, store)
    }

    fn paths(items: &[&str]) -> Vec<String> { items.iter().map(|item| (*item).to_owned()).collect() }

    #[test]
    fn start_mark_complete() {
        let (_dir, store) = fixture();
        let (state, warnings) = store.start("repo", ID, paths(&["a", "b"]), 10).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(state.review_id, ID);
        assert_eq!(state.last_active, 10);
        assert_eq!(state.last_viewed_file, None);
        assert_eq!(state.remaining_files, paths(&["a", "b"]));

        let (state, warnings) = store.mark("repo", ID, &paths(&["a"]), true, 20).unwrap();
        assert!(warnings.is_empty());
        let state = state.expect("review remains");
        assert_eq!(state.remaining_files, paths(&["b"]));
        assert_eq!(state.last_active, 20);

        let (state, _) = store.mark("repo", ID, &paths(&["b"]), true, 30).unwrap();
        assert!(state.is_none());
        assert!(store.touch("repo", ID, 40).unwrap().0.is_none());
    }

    #[test]
    fn unmark_restores_order_and_ignores_unknown() {
        let (_dir, store) = fixture();
        store.start("repo", ID, paths(&["a", "b", "c"]), 10).unwrap();
        store.mark("repo", ID, &paths(&["a"]), true, 20).unwrap();
        store.mark("repo", ID, &paths(&["b"]), true, 30).unwrap();
        let (state, _) = store.mark("repo", ID, &paths(&["b", "z"]), false, 40).unwrap();
        assert_eq!(state.unwrap().remaining_files, paths(&["b", "c"]));
    }

    #[test]
    fn last_viewed_and_end() {
        let (_dir, store) = fixture();
        store.start("repo", ID, paths(&["a", "b"]), 10).unwrap();
        let (state, _) = store.set_last_viewed("repo", ID, Some("b".into()), 20).unwrap();
        assert_eq!(state.last_viewed_file, Some("b".into()));
        assert_eq!(state.last_active, 20);

        store.end("repo", ID).unwrap();
        assert!(store.touch("repo", ID, 30).unwrap().0.is_none());
        for error in [
            store.mark("repo", ID, &paths(&["a"]), true, 40).unwrap_err(),
            store.set_last_viewed("repo", ID, None, 40).unwrap_err(),
            store.end("repo", ID).unwrap_err(),
        ] {
            assert_eq!(error.code, ErrorCode::InvalidRequest);
        }
    }

    #[test]
    fn expiry_90_days() {
        const DAY: u64 = 24 * 3600 * 1000;
        const LIMIT: u64 = 90 * DAY;
        let (_dir, store) = fixture();
        store.start("repo", ID, paths(&["a"]), 0).unwrap();

        let (state, _) = store.touch("repo", ID, LIMIT - 1).unwrap();
        assert_eq!(state.unwrap().last_active, LIMIT - 1);
        let (reviews, _) = store.list("repo", LIMIT).unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].last_active, LIMIT - 1);

        let (reviews, _) = store.list("repo", LIMIT - 1 + LIMIT).unwrap();
        assert_eq!(reviews.len(), 1, "exactly 90 days old is not earlier than the boundary");
        let expired = LIMIT - 1 + LIMIT + 1;
        let (reviews, _) = store.list("repo", expired).unwrap();
        assert!(reviews.is_empty());
        assert!(store.touch("repo", ID, expired).unwrap().0.is_none());
    }

    #[test]
    fn lookup_is_read_only_and_list_still_prunes() {
        const DAY: u64 = 24 * 3600 * 1000;
        const LIMIT: u64 = 90 * DAY;
        let t = TestRepo::empty();
        let store = ReviewStore::open(&t.root);
        let file = t.root.join("code-reviews.json");

        // A details read must not create the store when it is absent.
        assert!(store.lookup("repo", ID, 10).unwrap().is_none());
        assert!(!file.exists());

        let mut records = serde_json::Map::new();
        records.insert(ID.into(), serde_json::json!({"lastActive": 1_000, "lastViewedFile": "a", "files": ["a"], "remainingFiles": ["a"]}));
        records.insert(ID2.into(), serde_json::json!({"lastActive": 0, "lastViewedFile": null, "files": ["b"], "remainingFiles": ["b"]}));
        let mut repos = serde_json::Map::new();
        repos.insert("repo".into(), serde_json::Value::Object(records));
        let bytes = serde_json::to_vec(&serde_json::json!({"version":1,"repos":repos})).unwrap();
        std::fs::write(&file, &bytes).unwrap();

        let now = LIMIT + 1_000;
        let state = store.lookup("repo", ID, now).unwrap();
        assert_eq!(state.expect("active record").last_active, 1_000, "lookup must not refresh lastActive");
        assert!(store.lookup("repo", ID2, now).unwrap().is_none(), "expired records stay hidden at read time");
        assert_eq!(std::fs::read(&file).unwrap(), bytes, "lookup must not create, rewrite, or prune");

        let (reviews, _) = store.list("repo", now).unwrap();
        assert_eq!(reviews.iter().map(|review| review.review_id.as_str()).collect::<Vec<_>>(), vec![ID]);
        assert_ne!(std::fs::read(&file).unwrap(), bytes, "registered review operations still prune");
    }

    #[test]
    fn repos_isolated_and_list_sorted() {
        let (_dir, store) = fixture();
        store.start("repo-a", ID, paths(&["a"]), 100).unwrap();
        store.start("repo-a", ID2, paths(&["b"]), 300).unwrap();
        store.start("repo-b", ID, paths(&["c"]), 200).unwrap();

        let (reviews, _) = store.list("repo-a", 400).unwrap();
        assert_eq!(reviews.iter().map(|review| review.review_id.as_str()).collect::<Vec<_>>(), vec![ID2, ID]);
        assert_eq!(reviews[0].remaining, 1);

        store.end_all("repo-a").unwrap();
        assert!(store.list("repo-a", 400).unwrap().0.is_empty());
        let (reviews, _) = store.list("repo-b", 400).unwrap();
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].review_id, ID);
    }

    #[test]
    fn restart_on_existing_overwrites() {
        let (_dir, store) = fixture();
        store.start("repo", ID, paths(&["a", "b"]), 10).unwrap();
        store.mark("repo", ID, &paths(&["a"]), true, 20).unwrap();
        store.set_last_viewed("repo", ID, Some("b".into()), 30).unwrap();

        let (state, warnings) = store.start("repo", ID, paths(&["c", "b", "c", "a"]), 40).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(state.remaining_files, paths(&["c", "b", "a"]));
        assert_eq!(state.last_active, 40);
        assert_eq!(state.last_viewed_file, None);
    }

    #[test]
    fn repo_key_hex() {
        assert_eq!(repo_key(Path::new("/a")), "2f61");
        assert_eq!(repo_key(Path::new(OsStr::from_bytes(b"/caf\xe9"))), "2f636166e9");
    }

    #[test]
    fn damaged_records_are_ignored_and_list_is_bounded() {
        let t = TestRepo::empty();
        let store = ReviewStore::open(&t.root);
        let mut records = serde_json::Map::new();
        records.insert("not-an-object".into(), serde_json::json!(1));
        records.insert("short".into(), serde_json::json!({"lastActive":0,"lastViewedFile":null,"files":[],"remainingFiles":[]}));
        records.insert(ID.into(), serde_json::json!({"lastActive":0,"lastViewedFile":null,"files":vec!["p";10_001],"remainingFiles":[]}));
        records.insert(ID2.into(), serde_json::json!({"lastActive":0,"lastViewedFile":null,"files":[],"remainingFiles":vec!["p";10_001]}));
        let mut bulk = serde_json::Map::new();
        for i in 0..=1_000u32 {
            let id = format!("{i:040x}");
            bulk.insert(id, serde_json::json!({"lastActive":i,"lastViewedFile":null,"files":["a"],"remainingFiles":["a"]}));
        }
        let mut repos = serde_json::Map::new();
        repos.insert("bad".into(), serde_json::Value::Object(records));
        repos.insert("bulk".into(), serde_json::Value::Object(bulk));
        let file = serde_json::json!({"version":1,"repos":serde_json::Value::Object(repos)});
        std::fs::write(t.root.join("code-reviews.json"), serde_json::to_vec(&file).unwrap()).unwrap();

        let (reviews, warnings) = store.list("bulk", 5_000).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(reviews.len(), 1_000);
        assert_eq!(reviews[0].last_active, 1_000);
        assert!(store.touch("bad", ID, 10).unwrap().0.is_none());
        assert!(store.touch("bad", ID2, 10).unwrap().0.is_none());
        let too_many = (0..10_001).map(|i| format!("p{i}")).collect();
        assert_eq!(store.start("bad", ID, too_many, 10).unwrap_err().code, ErrorCode::OutputLimit);
        store.start("bad", ID, paths(&["a"]), 10).unwrap();
        assert!(store.touch("bad", ID, 20).unwrap().0.is_some());
    }

    #[test]
    fn corrupt_file_warns_and_recovers() {
        let t = TestRepo::empty();
        let store = ReviewStore::open(&t.root);
        std::fs::write(t.root.join("code-reviews.json"), b"{").unwrap();
        let (reviews, warnings) = store.list("repo", 10).unwrap();
        assert!(reviews.is_empty());
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "storeQuarantined");
        let names = std::fs::read_dir(&t.root).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert!(names.iter().any(|name| name.starts_with("code-reviews.json.corrupt-")), "{names:?}");
        store.start("repo", ID, paths(&["a"]), 10).unwrap();
        let (state, _) = store.touch("repo", ID, 20).unwrap();
        assert_eq!(state.unwrap().last_active, 20);
        let reloaded = ReviewStore::open(&t.root);
        let (state, warnings) = reloaded.touch("repo", ID, 30).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(state.unwrap().last_active, 30);
    }

    #[test]
    fn clock_assisted_expire_prunes_before_end() {
        const DAY: u64 = 24 * 3600 * 1000;
        const LIMIT: u64 = 90 * DAY;
        let (_dir, store) = fixture();
        store.start("repo-a", ID, paths(&["a"]), 0).unwrap();
        store.start("repo-b", ID2, paths(&["b"]), 0).unwrap();

        store.expire(LIMIT + 1).unwrap();
        assert!(store.touch("repo-a", ID, 20).unwrap().0.is_none());
        assert!(store.touch("repo-b", ID2, 20).unwrap().0.is_none());
        store.end_all("repo-a").unwrap();
        assert!(store.list("repo-b", 20).unwrap().0.is_empty());
    }
}
