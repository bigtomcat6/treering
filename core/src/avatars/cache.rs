#![allow(dead_code)] // SP4 Task 7 building blocks are consumed by Task 8.
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};
use serde_json::{Map, Value};
use crate::{
    codec::base64,
    store::{millis, JsonStore},
    sys::O_NOFOLLOW,
    types::{AppError, ErrorCode, Warning},
};

const INDEX_LIMIT: usize = 2 * 1024 * 1024;
const IMAGE_LIMIT: usize = 512 * 1024;
const TOTAL_LIMIT: u64 = 64 * 1024 * 1024;
const REAL_TTL_MS: u64 = 14 * 24 * 60 * 60 * 1000;
const IDENTICON_TTL_MS: u64 = 4 * 24 * 60 * 60 * 1000;
const TYPES: [(&str, &str); 4] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
];
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! { static FAIL_UNLINK: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) }; }

#[cfg(test)]
pub(crate) fn fail_unlink_once(name: &str) {
    FAIL_UNLINK.with(|slot| *slot.borrow_mut() = Some(name.to_owned()));
}

fn storage(message: &str) -> AppError { AppError::new("", ErrorCode::StorageFailed, message, true) }
fn invalid(message: &str) -> AppError { AppError::new("", ErrorCode::InvalidRequest, message, true) }

#[derive(Clone, Debug)]
struct Entry {
    file: String,
    fetched_at: u64,
    identicon: bool,
}

pub(crate) struct AvatarCache {
    dir: PathBuf,
    store: JsonStore,
    entries: BTreeMap<String, Entry>,
}

pub(crate) struct CachedAvatar {
    pub(crate) data_url: String,
    pub(crate) stale: bool,
}

fn mime_type(content_type: &str) -> Option<(&'static str, &'static str)> {
    let mime = content_type.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    TYPES.iter().find(|(name, _)| *name == mime).copied()
}

fn extension_mime(extension: &str) -> Option<&'static str> {
    TYPES.iter().find(|(_, ext)| *ext == extension).map(|(mime, _)| *mime)
}

fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128 && !key.starts_with('.') && !key.contains("..")
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

fn valid_file(file: &str) -> bool {
    if file.is_empty() || file.len() > 255 || file.starts_with('.') || file.contains("..") { return false; }
    if file.contains('/') || file.contains('\\') || file.contains('\0') { return false; }
    if !file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) { return false; }
    file.rsplit_once('.').is_some_and(|(_, extension)| extension_mime(extension).is_some())
}

fn canonical_avatar_file(name: &str) -> bool {
    let Some((stem, extension)) = name.rsplit_once('.') else { return false };
    stem.len() == 64
        && stem.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
        && extension_mime(extension).is_some()
}

fn scan_avatars(dir: &Path) -> Result<BTreeMap<String, u64>, AppError> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir).map_err(|_| storage("头像目录不可读取。"))? {
        let Ok(entry) = entry else { continue };
        let Ok(name) = entry.file_name().into_string() else { continue };
        if !canonical_avatar_file(&name) { continue; }
        let Ok(metadata) = fs::symlink_metadata(entry.path()) else { continue };
        if metadata.file_type().is_file() { files.insert(name, metadata.len()); }
    }
    Ok(files)
}

fn ensure_dir(dir: &Path) -> Result<(), AppError> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(storage("头像目录不可用。")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(|_| storage("头像目录无法创建。"))
        }
        Err(_) => Err(storage("头像目录不可用。")),
    }
}

fn parse_entries(value: &Value) -> BTreeMap<String, Entry> {
    let mut entries = BTreeMap::new();
    let Some(object) = value.get("entries").and_then(Value::as_object) else { return entries };
    for (key, item) in object {
        if !valid_key(key) { continue; }
        let Some(item) = item.as_object() else { continue };
        let (Some(file), Some(fetched_at), Some(identicon)) = (
            item.get("file").and_then(Value::as_str),
            item.get("fetchedAt").and_then(Value::as_u64),
            item.get("identicon").and_then(Value::as_bool),
        ) else { continue };
        if !valid_file(file) { continue; }
        entries.insert(key.clone(), Entry { file: file.to_owned(), fetched_at, identicon });
    }
    entries
}

fn entries_value(entries: &BTreeMap<String, Entry>) -> Value {
    let mut object = Map::new();
    for (key, entry) in entries {
        let mut item = Map::new();
        item.insert("file".into(), Value::String(entry.file.clone()));
        item.insert("fetchedAt".into(), Value::from(entry.fetched_at));
        item.insert("identicon".into(), Value::Bool(entry.identicon));
        object.insert(key.clone(), Value::Object(item));
    }
    let mut root = Map::new();
    root.insert("version".into(), Value::from(1));
    root.insert("entries".into(), Value::Object(object));
    Value::Object(root)
}

fn write_file(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let result = (|| {
        let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    match result {
        Ok(()) => Ok(()),
        Err(_) => { let _ = fs::remove_file(path); Err(storage("头像图片无法写入。")) }
    }
}

fn remove_checked(path: &Path) -> Result<bool, AppError> {
    #[cfg(test)]
    {
        let name = path.file_name().and_then(|name| name.to_str()).unwrap_or("");
        let fail = FAIL_UNLINK.with(|slot| {
            let mut slot = slot.borrow_mut();
            if slot.as_deref() == Some(name) { slot.take(); true } else { false }
        });
        if fail { return Err(storage("头像图片无法删除。")); }
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(storage("头像图片无法删除。")),
    }
}

fn remove_file(path: &Path) {
    let _ = remove_checked(path);
}

impl AvatarCache {
    pub(crate) fn open(dir: &Path) -> Result<(Self, Vec<Warning>), AppError> {
        ensure_dir(dir)?;
        let store = JsonStore::new(dir.join("index.json"), INDEX_LIMIT);
        let loaded = store.load()?;
        let entries = loaded.value.as_ref().map(parse_entries).unwrap_or_default();
        Ok((Self { dir: dir.to_path_buf(), store, entries }, loaded.warnings))
    }

    pub(crate) fn get(&self, key: &str, now: SystemTime) -> Option<CachedAvatar> {
        let entry = self.entries.get(key)?;
        if !valid_file(&entry.file) { return None; }
        let path = self.dir.join(&entry.file);
        let metadata = fs::symlink_metadata(&path).ok()?;
        if !metadata.file_type().is_file() || metadata.len() > IMAGE_LIMIT as u64 { return None; }
        let mut bytes = Vec::new();
        let file = OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(&path).ok()?;
        file.take(IMAGE_LIMIT as u64 + 1).read_to_end(&mut bytes).ok()?;
        if bytes.len() > IMAGE_LIMIT { return None; }
        let extension = Path::new(&entry.file).extension()?.to_str()?;
        let mime = extension_mime(extension)?;
        let ttl = if entry.identicon { IDENTICON_TTL_MS } else { REAL_TTL_MS };
        let stale = millis(now).saturating_sub(entry.fetched_at) > ttl;
        Some(CachedAvatar { data_url: format!("data:{mime};base64,{}", base64(&bytes)), stale })
    }

    pub(crate) fn put(&mut self, key: &str, content_type: &str, bytes: &[u8], identicon: bool, now: SystemTime) -> Result<(), AppError> {
        self.put_impl(key, content_type, bytes, identicon, now, true)
    }

    #[cfg(test)]
    pub(crate) fn put_unchecked(&mut self, key: &str, content_type: &str, bytes: &[u8], identicon: bool, now: SystemTime) -> Result<(), AppError> {
        self.put_impl(key, content_type, bytes, identicon, now, false)
    }

    fn put_impl(&mut self, key: &str, content_type: &str, bytes: &[u8], identicon: bool, now: SystemTime, enforce_size: bool) -> Result<(), AppError> {
        let Some((_, extension)) = mime_type(content_type) else { return Err(invalid("头像类型不受支持。")); };
        if enforce_size && bytes.len() > IMAGE_LIMIT { return Err(invalid("头像图片超过 512 KiB。")); }
        if !valid_key(key) { return Err(invalid("头像键无效。")); }
        let file = format!("{key}.{extension}");
        let old = self.entries.get(key).cloned();
        let mut next = self.entries.clone();
        next.insert(key.to_owned(), Entry { file: file.clone(), fetched_at: millis(now), identicon });
        let referenced = self.entries.values().chain(next.values()).map(|entry| entry.file.clone()).collect::<BTreeSet<_>>();
        let mut sizes = scan_avatars(&self.dir)?;
        if let Some(old) = &old {
            if !next.values().any(|entry| entry.file == old.file) { sizes.remove(&old.file); }
        }
        sizes.insert(file.clone(), bytes.len() as u64);
        let mut total = sizes.values().copied().sum::<u64>();
        if total > TOTAL_LIMIT {
            let orphans = sizes.iter().filter(|(name, _)| !referenced.contains(*name))
                .map(|(name, size)| (name.clone(), *size)).collect::<Vec<_>>();
            for (name, size) in orphans {
                if total <= TOTAL_LIMIT { break; }
                remove_checked(&self.dir.join(&name))?;
                sizes.remove(&name);
                total = total.saturating_sub(size);
            }
        }
        let mut evicted: Vec<(String, Entry)> = Vec::new();
        while total > TOTAL_LIMIT && next.len() > 1 {
            let victim = next.iter()
                .min_by(|a, b| a.1.fetched_at.cmp(&b.1.fetched_at).then_with(|| a.0.cmp(b.0)))
                .map(|(name, _)| name.clone())
                .unwrap();
            if let Some(entry) = next.remove(&victim) {
                if !next.values().any(|kept| kept.file == entry.file) {
                    total = total.saturating_sub(sizes.remove(&entry.file).unwrap_or(0));
                }
                evicted.push((victim, entry));
            }
        }
        if total > TOTAL_LIMIT { return Err(storage("头像缓存超过大小上限。")); }

        let keep_new = next.contains_key(key);
        let final_path = self.dir.join(&file);
        let staging = if keep_new {
            let path = self.temp_path("stage");
            write_file(&path, bytes)?;
            Some(path)
        } else {
            None
        };
        let backup = if keep_new && old.as_ref().is_some_and(|entry| entry.file == file) {
            let path = self.temp_path("backup");
            match fs::rename(&final_path, &path) {
                Ok(()) => Some(path),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(_) => {
                    if let Some(staging) = &staging { remove_file(staging); }
                    return Err(storage("头像图片无法替换。"));
                }
            }
        } else {
            None
        };
        if let Some(staging) = &staging {
            if fs::rename(staging, &final_path).is_err() {
                if let Some(backup) = &backup { let _ = fs::rename(backup, &final_path); }
                remove_file(staging);
                return Err(storage("头像图片无法替换。"));
            }
        }

        let save = self.store.save_with_outcome(&entries_value(&next));
        match save {
            Ok(()) => { self.finish_commit(next, evicted, old, &file, backup); Ok(()) }
            Err(failure) if failure.committed => {
                self.finish_commit(next, evicted, old, &file, backup);
                Err(failure.error)
            }
            Err(failure) => {
                if keep_new {
                    if let Some(backup) = &backup { let _ = fs::rename(backup, &final_path); }
                    else { remove_file(&final_path); }
                }
                Err(failure.error)
            }
        }
    }

    fn finish_commit(&mut self, next: BTreeMap<String, Entry>, evicted: Vec<(String, Entry)>, old: Option<Entry>, file: &str, backup: Option<PathBuf>) {
        self.entries = next;
        let referenced = self.entries.values().map(|entry| entry.file.clone()).collect::<BTreeSet<_>>();
        for (_, entry) in evicted {
            if !referenced.contains(&entry.file) { remove_file(&self.dir.join(&entry.file)); }
        }
        if let Some(old) = old {
            if old.file != file && !referenced.contains(&old.file) { remove_file(&self.dir.join(&old.file)); }
        }
        if let Some(backup) = backup { remove_file(&backup); }
    }

    pub(crate) fn clear(&mut self) -> Result<u64, AppError> {
        let files = scan_avatars(&self.dir)?;
        let outcome = self.store.save_with_outcome(&entries_value(&BTreeMap::new()));
        if let Err(failure) = outcome {
            if !failure.committed { return Err(failure.error); }
            self.entries.clear();
            let _ = self.remove_files(&files);
            return Err(failure.error);
        }
        self.entries.clear();
        self.remove_files(&files)
    }

    fn remove_files(&self, files: &BTreeMap<String, u64>) -> Result<u64, AppError> {
        let mut removed = 0;
        let mut failure = None;
        for name in files.keys() {
            match remove_checked(&self.dir.join(name)) {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(error) => { if failure.is_none() { failure = Some(error); } }
            }
        }
        match failure { Some(error) => Err(error), None => Ok(removed) }
    }

    fn temp_path(&self, kind: &str) -> PathBuf {
        self.dir.join(format!(".avatar-{}-{}-{kind}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::JsonStore;
    use crate::test_common::TestRepo;
    use std::fs;
    use std::time::{Duration, UNIX_EPOCH};

    const MIB: usize = 1024 * 1024;

    fn fixed() -> SystemTime { UNIX_EPOCH + Duration::from_secs(1_700_000_000) }
    fn key(n: u64) -> String { format!("{n:064x}") }

    fn image_bytes_on_disk(dir: &Path) -> u64 {
        fs::read_dir(dir).unwrap().map(|entry| entry.unwrap()).filter(|entry| {
            entry.file_name() != "index.json" && entry.file_type().unwrap().is_file()
        }).map(|entry| entry.metadata().unwrap().len()).sum()
    }

    #[test]
    fn indexed_image_and_orphans_stay_within_disk_limit() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        let body = vec![0xAB; 512 * 1024];
        cache.put(&key(0), "image/png", &body, false, fixed()).unwrap();
        for n in 1000..1128 {
            fs::write(dir.join(format!("{}.png", key(n))), &body).unwrap();
        }
        assert_eq!(image_bytes_on_disk(&dir), 64 * MIB as u64 + 512 * 1024);

        cache.put(&key(500), "image/png", &body, false, fixed() + Duration::from_millis(1)).unwrap();
        let disk = image_bytes_on_disk(&dir);
        assert!(disk <= 64 * MIB as u64, "indexed image was counted twice: {disk} bytes remain");
        let index = cache.store.load().unwrap().value.unwrap();
        for n in [0, 500] {
            assert!(cache.entries.contains_key(&key(n)), "indexed image {n} evicted before orphans");
            assert!(index["entries"].get(key(n)).is_some());
            assert!(cache.get(&key(n), fixed()).is_some(), "indexed image {n} is unreadable");
        }
    }

    #[test]
    fn orphan_cleanup_preserves_four_successive_indexed_images() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        let body = vec![0xAB; 512 * 1024];
        for n in 1000..1128 {
            fs::write(dir.join(format!("{}.png", key(n))), &body).unwrap();
        }
        assert_eq!(image_bytes_on_disk(&dir), 64 * MIB as u64);

        for n in 1..=4 {
            cache.put(&key(n), "image/png", &body, false, fixed() + Duration::from_millis(n)).unwrap();
            let disk = image_bytes_on_disk(&dir);
            assert!(disk <= 64 * MIB as u64, "put {n} left {disk} bytes");
        }
        let index = cache.store.load().unwrap().value.unwrap();
        let (reopened, _) = AvatarCache::open(&dir).unwrap();
        for n in 1..=4 {
            assert!(cache.entries.contains_key(&key(n)), "orphan cleanup evicted indexed image {n}");
            assert!(index["entries"].get(key(n)).is_some());
            assert!(cache.get(&key(n), fixed()).is_some());
            assert!(reopened.get(&key(n), fixed()).is_some());
        }
    }

    #[test]
    fn uncommitted_eviction_preserves_all_old_images() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        let body = vec![0xAB; 512 * 1024];
        for n in 0..128 {
            cache.put(&key(n), "image/png", &body, false, fixed() + Duration::from_millis(n)).unwrap();
        }
        let old_index = fs::read(dir.join("index.json")).unwrap();
        for n in 1000..1128 {
            fs::write(dir.join(format!("{}.png", key(n))), &body).unwrap();
        }
        assert_eq!(image_bytes_on_disk(&dir), 128 * MIB as u64);

        crate::store::fail_next_save_before_rename();
        let error = cache.put(&key(500), "image/png", &body, false, fixed() + Duration::from_millis(128)).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(dir.join("index.json")).unwrap(), old_index);
        assert_eq!(cache.entries.len(), 128);
        assert!(!cache.entries.contains_key(&key(500)));
        assert!(cache.get(&key(500), fixed()).is_none());
        assert!(!dir.join(format!("{}.png", key(500))).exists());
        let (reopened, _) = AvatarCache::open(&dir).unwrap();
        for n in 0..128 {
            assert!(dir.join(format!("{}.png", key(n))).is_file(), "uncommitted eviction deleted old image {n}");
            assert!(cache.get(&key(n), fixed()).is_some(), "old image {n} is unreadable");
            assert!(reopened.get(&key(n), fixed()).is_some());
        }
        assert_eq!(image_bytes_on_disk(&dir), 64 * MIB as u64, "only true orphans may be removed before commit");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 129, "rollback left temporary files");

        cache.put(&key(500), "image/png", &body, false, fixed() + Duration::from_millis(129)).unwrap();
        assert!(cache.get(&key(0), fixed()).is_none());
        assert!(cache.get(&key(500), fixed()).is_some());
        assert_eq!(cache.entries.len(), 128);
        assert_eq!(image_bytes_on_disk(&dir), 64 * MIB as u64);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 129);
    }

    #[test]
    fn put_get_roundtrip() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, warnings) = AvatarCache::open(&dir).unwrap();
        assert!(warnings.is_empty());
        let png = b"\x89PNG\r\n\x1a\n";
        cache.put(&key(1), "image/png", png, false, fixed()).unwrap();
        let got = cache.get(&key(1), fixed()).unwrap();
        assert_eq!(got.data_url, format!("data:image/png;base64,{}", crate::codec::base64(png)));
        assert!(!got.stale);
        let jpeg = b"\xff\xd8\xff";
        cache.put(&key(2), "image/jpeg", jpeg, false, fixed()).unwrap();
        assert!(dir.join(format!("{}.jpg", key(2))).is_file());
        assert_eq!(cache.get(&key(2), fixed()).unwrap().data_url, format!("data:image/jpeg;base64,{}", crate::codec::base64(jpeg)));
        let (cache, warnings) = AvatarCache::open(&dir).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(cache.get(&key(1), fixed()).unwrap().data_url, format!("data:image/png;base64,{}", crate::codec::base64(png)));
    }

    #[test]
    fn missing_image_can_be_cached_again() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"first", false, fixed()).unwrap();
        let image = dir.join(format!("{}.png", key(1)));
        fs::remove_file(&image).unwrap();
        assert!(cache.get(&key(1), fixed()).is_none());

        cache.put(&key(1), "image/png", b"second", false, fixed() + Duration::from_millis(1)).unwrap();
        assert_eq!(cache.get(&key(1), fixed()).unwrap().data_url, format!("data:image/png;base64,{}", crate::codec::base64(b"second")));
        let disk = JsonStore::new(dir.join("index.json"), 2 * MIB).load().unwrap().value.unwrap();
        assert_eq!(disk["entries"][&key(1)]["file"], format!("{}.png", key(1)));
        let (reopened, _) = AvatarCache::open(&dir).unwrap();
        assert_eq!(reopened.get(&key(1), fixed()).unwrap().data_url, format!("data:image/png;base64,{}", crate::codec::base64(b"second")));
    }

    #[test]
    fn corrupt_index_clear_removes_orphan_images() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"orphan", false, fixed()).unwrap();
        let image = dir.join(format!("{}.png", key(1)));
        fs::write(dir.join("index.json"), b"{").unwrap();
        let (mut cache, warnings) = AvatarCache::open(&dir).unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(image.is_file());
        assert_eq!(cache.clear().unwrap(), 1);
        assert!(!image.exists());
    }

    #[test]
    fn orphan_images_count_toward_total_limit() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        let body = vec![0xAB; 30 * MIB];
        cache.put_unchecked(&key(1), "image/png", &body, false, fixed()).unwrap();
        cache.put_unchecked(&key(2), "image/png", &body, false, fixed() + Duration::from_millis(1)).unwrap();
        fs::write(dir.join(format!("{}.png", key(99))), vec![0xCD; 30 * MIB]).unwrap();
        cache.put_unchecked(&key(3), "image/png", &body, false, fixed() + Duration::from_millis(2)).unwrap();
        let disk = fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap()).filter_map(|entry| {
            let metadata = entry.metadata().ok()?;
            (metadata.is_file() && entry.file_name() != "index.json").then_some(metadata.len())
        }).sum::<u64>();
        assert!(disk <= TOTAL_LIMIT as u64, "orphan bypassed the 64 MiB limit: {disk}");
        assert!(cache.entries.contains_key(&key(3)));
        assert!(dir.join(format!("{}.png", key(3))).is_file());
    }

    #[test]
    fn clear_retries_failed_unlink_and_counts_actual_removals() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"one", false, fixed()).unwrap();
        cache.put(&key(2), "image/webp", b"two", false, fixed()).unwrap();
        let blocked = format!("{}.png", key(1));
        fail_unlink_once(&blocked);
        assert!(cache.clear().is_err());
        assert!(cache.entries.is_empty());
        assert!(dir.join(&blocked).is_file(), "failed unlink must stay retryable");
        assert!(!dir.join(format!("{}.webp", key(2))).exists());
        assert_eq!(cache.clear().unwrap(), 1);
        assert!(!dir.join(&blocked).exists());
    }

    #[test]
    fn clear_keeps_unknown_files_and_symlinks() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"one", false, fixed()).unwrap();
        fs::write(dir.join("keep.txt"), b"keep").unwrap();
        let outside = t.root.join("outside.png");
        fs::write(&outside, b"outside").unwrap();
        let link = format!("{}.png", key(77));
        std::os::unix::fs::symlink(&outside, dir.join(&link)).unwrap();
        assert_eq!(cache.clear().unwrap(), 1);
        assert!(dir.join("keep.txt").is_file());
        assert!(dir.join(&link).is_symlink());
        assert!(outside.is_file());
    }

    #[test]
    fn stale_after_14_or_4_days() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"real", false, fixed()).unwrap();
        cache.put(&key(2), "image/png", b"identicon", true, fixed()).unwrap();
        assert!(!cache.get(&key(1), fixed() + Duration::from_secs(14 * 24 * 60 * 60)).unwrap().stale);
        assert!(cache.get(&key(1), fixed() + Duration::from_secs(14 * 24 * 60 * 60) + Duration::from_millis(1)).unwrap().stale);
        assert!(!cache.get(&key(2), fixed() + Duration::from_secs(4 * 24 * 60 * 60)).unwrap().stale);
        assert!(cache.get(&key(2), fixed() + Duration::from_secs(4 * 24 * 60 * 60) + Duration::from_millis(1)).unwrap().stale);
    }

    #[test]
    fn evicts_oldest_over_64_mib() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        let body = vec![0xAB; 30 * MIB];
        cache.put_unchecked(&key(1), "image/png", &body, false, fixed()).unwrap();
        cache.put_unchecked(&key(2), "image/png", &body, false, fixed() + Duration::from_millis(1)).unwrap();
        cache.put_unchecked(&key(3), "image/png", &body, false, fixed() + Duration::from_millis(2)).unwrap();
        assert_eq!(cache.entries.len(), 2);
        assert!(!dir.join(format!("{}.png", key(1))).exists());
        assert!(dir.join(format!("{}.png", key(2))).exists());
        assert!(dir.join(format!("{}.png", key(3))).exists());
        let disk = JsonStore::new(dir.join("index.json"), 2 * MIB).load().unwrap().value.unwrap();
        assert_eq!(disk["entries"].as_object().unwrap().len(), 2);
        let (cache, _) = AvatarCache::open(&dir).unwrap();
        assert!(!cache.entries.contains_key(&key(1)));
        assert!(cache.entries.contains_key(&key(2)));
        assert!(cache.entries.contains_key(&key(3)));
    }

    #[test]
    fn clear_removes_everything() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        let (mut cache, _) = AvatarCache::open(&dir).unwrap();
        cache.put(&key(1), "image/png", b"one", false, fixed()).unwrap();
        cache.put(&key(2), "image/webp", b"two", false, fixed()).unwrap();
        assert_eq!(cache.clear().unwrap(), 2);
        assert!(cache.entries.is_empty());
        assert!(cache.get(&key(1), fixed()).is_none());
        assert!(!dir.join(format!("{}.png", key(1))).exists());
        assert!(!dir.join(format!("{}.webp", key(2))).exists());
        let disk = JsonStore::new(dir.join("index.json"), 2 * MIB).load().unwrap().value.unwrap();
        assert!(disk["entries"].as_object().unwrap().is_empty());
    }

    #[test]
    fn corrupt_index_quarantined() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.json"), b"{").unwrap();
        let (cache, warnings) = AvatarCache::open(&dir).unwrap();
        assert!(cache.entries.is_empty());
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "storeQuarantined");
        assert!(!dir.join("index.json").exists());
        let names = fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        assert!(names.iter().any(|name| name.starts_with("index.json.corrupt-")), "{names:?}");
    }

    #[test]
    fn index_rejects_escaping_files() {
        let t = TestRepo::empty();
        let dir = t.root.join("avatars");
        fs::create_dir_all(&dir).unwrap();
        let outside = t.root.join("evil.png");
        fs::write(&outside, b"EVIL").unwrap();
        fs::write(dir.join("ok.png"), b"OK").unwrap();
        let entries = serde_json::json!({
            key(1): {"file": "../evil.png", "fetchedAt": 0, "identicon": false},
            key(2): {"file": "sub/evil.png", "fetchedAt": 0, "identicon": false},
            key(3): {"file": "/tmp/evil.png", "fetchedAt": 0, "identicon": false},
            key(4): {"file": "ok.png", "fetchedAt": 0, "identicon": false},
        });
        fs::write(dir.join("index.json"), serde_json::json!({"version": 1, "entries": entries}).to_string()).unwrap();
        let (cache, warnings) = AvatarCache::open(&dir).unwrap();
        assert!(warnings.is_empty());
        for k in [key(1), key(2), key(3)] {
            assert!(cache.get(&k, fixed()).is_none(), "escaping index entry {k} was read");
        }
        assert!(cache.get(&key(4), fixed()).is_some());

        std::os::unix::fs::symlink(&outside, dir.join("link.png")).unwrap();
        let entries = serde_json::json!({key(5): {"file": "link.png", "fetchedAt": 0, "identicon": false}});
        fs::write(dir.join("index.json"), serde_json::json!({"version": 1, "entries": entries}).to_string()).unwrap();
        let (cache, _) = AvatarCache::open(&dir).unwrap();
        assert!(cache.get(&key(5), fixed()).is_none());
    }
}
