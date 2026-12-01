use crate::types::{AppError, ErrorCode, Warning};
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{SystemTime, UNIX_EPOCH},
};

pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(SystemTime::now)
}

/// Milliseconds since the UNIX epoch; times before it report 0.
pub fn millis(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).ok().and_then(|d| u64::try_from(d.as_millis()).ok()).unwrap_or(0)
}

fn storage(message: &str) -> AppError {
    AppError::new("", ErrorCode::StorageFailed, message, true)
}

fn quarantined() -> Warning {
    Warning { code: "storeQuarantined".into(), message: "存储文件已损坏，已隔离。".into() }
}

pub struct JsonStore {
    path: PathBuf,
    max_bytes: usize,
}

pub struct StoreLoad {
    pub value: Option<Value>,
    pub warnings: Vec<Warning>,
}

/// Read-only load result that distinguishes a missing store from an invalid
/// one without quarantining the existing bytes.
pub(crate) enum PreservedLoad {
    Missing,
    Bytes(Vec<u8>),
    Invalid,
}

enum ReadFailure {
    Invalid,
    Unreadable(AppError),
}

/// Internal save failure that remembers whether `rename` already committed.
pub(crate) struct SaveFailure {
    pub error: AppError,
    pub committed: bool,
}

#[cfg(test)]
thread_local! { static FAIL_DIRECTORY_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[cfg(test)]
thread_local! { static FAIL_BEFORE_RENAME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

#[cfg(test)]
pub(crate) fn fail_next_save_before_rename() {
    FAIL_BEFORE_RENAME.with(|f| f.set(true));
}

#[cfg(test)]
pub(crate) fn fail_next_directory_sync() {
    FAIL_DIRECTORY_SYNC.with(|f| f.set(true));
}

#[cfg(test)]
#[allow(dead_code)]
fn take_failed_directory_sync() -> bool {
    FAIL_DIRECTORY_SYNC.with(|f| f.replace(false))
}

impl JsonStore {
    pub fn new(path: PathBuf, max_bytes: usize) -> Self {
        Self { path, max_bytes }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn load(&self) -> Result<StoreLoad, AppError> {
        match self.read() {
            Ok(value) => Ok(StoreLoad { value, warnings: Vec::new() }),
            Err(ReadFailure::Invalid) => {
                self.quarantine()?;
                Ok(StoreLoad { value: None, warnings: vec![quarantined()] })
            }
            Err(ReadFailure::Unreadable(error)) => Err(error),
        }
    }

    /// Like `load`, but report invalid data without quarantining it.
    pub(crate) fn load_read_only(&self) -> Result<Option<Value>, AppError> {
        self.read().map_err(|failure| match failure {
            ReadFailure::Invalid => storage("存储文件无效。"),
            ReadFailure::Unreadable(error) => error,
        })
    }

    /// Read the original bytes for a caller that validates its own format.
    pub(crate) fn load_preserving(&self) -> Result<PreservedLoad, AppError> {
        let unreadable = || storage("存储文件不可读。");
        let file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(&self.path) {
            Ok(file) => file,
            // A dangling symlink has no readable target, but the entry exists.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => match fs::symlink_metadata(&self.path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(PreservedLoad::Missing),
                _ => return Err(unreadable()),
            },
            Err(_) => return Err(unreadable()),
        };
        if !file.metadata().map_err(|_| unreadable())?.is_file() {
            return Err(unreadable());
        }
        match self.read_bounded(file) {
            Ok(bytes) => Ok(PreservedLoad::Bytes(bytes)),
            Err(ReadFailure::Invalid) => Ok(PreservedLoad::Invalid),
            Err(ReadFailure::Unreadable(error)) => Err(error),
        }
    }

    fn read(&self) -> Result<Option<Value>, ReadFailure> {
        let unreadable = |_| ReadFailure::Unreadable(storage("存储文件不可读。"));
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(unreadable(e)),
        };
        if metadata.len() > self.max_bytes as u64 {
            return Err(ReadFailure::Invalid);
        }
        let bytes = self.read_bounded(File::open(&self.path).map_err(unreadable)?)?;
        let value: Value = serde_json::from_slice(&bytes).map_err(|_| ReadFailure::Invalid)?;
        let valid = value.as_object().is_some_and(|obj| {
            matches!(obj.get("version"), Some(Value::Number(n)) if n.as_u64() == Some(1))
        });
        if !valid {
            return Err(ReadFailure::Invalid);
        }
        Ok(Some(value))
    }

    fn read_bounded(&self, file: File) -> Result<Vec<u8>, ReadFailure> {
        let mut bytes = Vec::new();
        file.take(self.max_bytes as u64 + 1).read_to_end(&mut bytes)
            .map_err(|_| ReadFailure::Unreadable(storage("存储文件不可读。")))?;
        if bytes.len() > self.max_bytes {
            return Err(ReadFailure::Invalid);
        }
        Ok(bytes)
    }

    pub fn save(&self, value: &Value) -> Result<(), AppError> {
        self.save_with_outcome(value).map_err(|failure| failure.error)
    }

    pub(crate) fn save_with_outcome(&self, value: &Value) -> Result<(), SaveFailure> {
        let bytes = serde_json::to_vec(value).map_err(|_| SaveFailure {
            error: storage("存储内容无法序列化。"), committed: false,
        })?;
        self.save_bytes(&bytes, || Ok(()))
    }

    pub(crate) fn save_if_unchanged(&self, bytes: &[u8], expected: Option<&[u8]>) -> Result<(), SaveFailure> {
        self.save_bytes(bytes, || match self.load_preserving()? {
            PreservedLoad::Missing if expected.is_none() => Ok(()),
            PreservedLoad::Bytes(current) if expected == Some(current.as_slice()) => Ok(()),
            _ => Err(storage("偏好文件已变更，已拒绝覆盖原文件。请重新启动后再试。")),
        })
    }

    fn save_bytes(&self, bytes: &[u8], check_destination: impl FnOnce() -> Result<(), AppError>) -> Result<(), SaveFailure> {
        let not_committed = |message: &str| SaveFailure { error: storage(message), committed: false };
        if bytes.len() > self.max_bytes {
            return Err(not_committed("存储内容超过大小上限。"));
        }
        let parent = self.path.parent().ok_or_else(|| not_committed("存储路径没有父目录。"))?;
        let name = self.path.file_name().ok_or_else(|| not_committed("存储路径没有文件名。"))?;
        // Open the directory before renaming so a directory we cannot sync
        // fails while the old file and the caller's memory are still intact.
        let directory = File::open(parent).map_err(|_| not_committed("存储目录无法打开。"))?;
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".tmp-{}-{}", std::process::id(), SEQUENCE.fetch_add(1, Ordering::Relaxed)));
        let temp = parent.join(temp_name);
        let write = (|| {
            let mut file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
            file.write_all(bytes)?;
            file.sync_all()
        })();
        if let Err(_) = write {
            let _ = fs::remove_file(&temp);
            return Err(not_committed("临时存储文件无法写入。"));
        }
        #[cfg(test)]
        if FAIL_BEFORE_RENAME.with(|f| f.replace(false)) {
            let _ = fs::remove_file(&temp);
            return Err(not_committed("存储文件替换失败。"));
        }
        // The caller holds its writer lock. This check is not atomic with
        // rename against a noncooperating editor, so run it after temp fsync.
        if let Err(error) = check_destination() {
            let _ = fs::remove_file(&temp);
            return Err(SaveFailure { error, committed: false });
        }
        if fs::rename(&temp, &self.path).is_err() {
            let _ = fs::remove_file(&temp);
            return Err(not_committed("存储文件替换失败。"));
        }
        let synced = directory.sync_all().is_ok();
        #[cfg(test)]
        let synced = synced && !take_failed_directory_sync();
        if !synced {
            return Err(SaveFailure { error: storage("存储目录落盘失败。"), committed: true });
        }
        Ok(())
    }

    fn quarantine(&self) -> Result<(), AppError> {
        let name = self.path.file_name().ok_or_else(|| storage("存储路径没有文件名。"))?;
        let mut dest = name.to_os_string();
        dest.push(format!(".corrupt-{}", millis(SystemTime::now())));
        fs::rename(&self.path, self.path.with_file_name(dest)).map_err(|_| storage("损坏的存储文件无法隔离。"))
    }
}

#[cfg(test)]
mod tests {
    use super::{fail_next_directory_sync, fail_next_save_before_rename, JsonStore};
    use crate::test_common::TestRepo;
    use crate::types::ErrorCode;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn missing_file_is_none() {
        let t = TestRepo::empty();
        let loaded = JsonStore::new(t.root.join("settings.json"), 4096).load().unwrap();
        assert!(loaded.value.is_none());
        assert!(loaded.warnings.is_empty());
        assert!(names(&t.root).is_empty());
    }

    #[test]
    fn roundtrip_and_no_temp_left() {
        let t = TestRepo::empty();
        let store = JsonStore::new(t.root.join("settings.json"), 4096);
        let value = json!({"version":1,"a":1});
        store.save(&value).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.value, Some(value));
        assert!(loaded.warnings.is_empty());
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
    }

    #[test]
    fn quarantine_cases() {
        let oversized = format!("{{\"version\":1,\"padding\":\"{}\"}}", "x".repeat(128)).into_bytes();
        let cases = vec![
            (b"not json".to_vec(), 4096),
            (b"[1]".to_vec(), 4096),
            (b"{\"version\":2}".to_vec(), 4096),
            (b"{}".to_vec(), 4096),
            (oversized, 64),
        ];
        for (content, max_bytes) in cases {
            let t = TestRepo::empty();
            let path = t.root.join("settings.json");
            fs::write(&path, &content).unwrap();
            let loaded = JsonStore::new(path.clone(), max_bytes).load().unwrap();
            assert!(loaded.value.is_none(), "content must be quarantined: {content:?}");
            assert_eq!(loaded.warnings.len(), 1);
            assert_eq!(loaded.warnings[0].code, "storeQuarantined");
            assert!(!path.exists());
            let names = names(&t.root);
            assert_eq!(names.len(), 1, "{names:?}");
            let name = &names[0];
            let suffix = name.strip_prefix("settings.json.corrupt-").expect("corrupt name");
            assert!(!suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()));
            assert_eq!(fs::read(t.root.join(name)).unwrap(), content);
        }
    }

    #[test]
    fn oversized_save_fails() {
        let t = TestRepo::empty();
        let path = t.root.join("settings.json");
        fs::write(&path, br#"{"version":1,"a":1}"#).unwrap();
        let store = JsonStore::new(path.clone(), 32);
        let big = json!({"version":1,"text":"a".repeat(64)});
        let error = store.save(&big).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(&path).unwrap(), br#"{"version":1,"a":1}"#);
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
    }

    #[test]
    fn save_pre_open_failure_is_not_committed() {
        let t = TestRepo::empty();
        let path = t.root.join("settings.json");
        fs::write(&path, br#"{"version":1,"a":1}"#).unwrap();
        fs::set_permissions(&t.root, fs::Permissions::from_mode(0o300)).unwrap();
        let result = JsonStore::new(path.clone(), 4096).save_with_outcome(&json!({"version":1,"a":2}));
        fs::set_permissions(&t.root, fs::Permissions::from_mode(0o700)).unwrap();
        let failure = result.unwrap_err();
        assert!(!failure.committed);
        assert_eq!(failure.error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(&path).unwrap(), br#"{"version":1,"a":1}"#);
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
    }

    #[test]
    fn pre_rename_failure_is_not_committed_and_only_fails_once() {
        let t = TestRepo::empty();
        let path = t.root.join("settings.json");
        let store = JsonStore::new(path.clone(), 4096);
        let old = json!({"version":1,"a":1});
        store.save(&old).unwrap();
        let new = json!({"version":1,"a":2});
        fail_next_save_before_rename();
        let failure = store.save_with_outcome(&new).unwrap_err();
        assert!(!failure.committed);
        assert_eq!(failure.error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(&path).unwrap(), serde_json::to_vec(&old).unwrap());
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
        assert!(store.save_with_outcome(&new).is_ok());
        assert_eq!(store.load().unwrap().value, Some(new));
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
    }

    #[test]
    fn directory_sync_failure_after_rename_is_committed() {
        let t = TestRepo::empty();
        let path = t.root.join("settings.json");
        fs::write(&path, br#"{"version":1,"a":1}"#).unwrap();
        let new = json!({"version":1,"a":2});
        fail_next_directory_sync();
        let failure = JsonStore::new(path.clone(), 4096).save_with_outcome(&new).unwrap_err();
        assert!(failure.committed);
        assert_eq!(failure.error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(&path).unwrap(), serde_json::to_vec(&new).unwrap());
        assert_eq!(names(&t.root), vec!["settings.json".to_string()]);
    }

    #[test]
    fn quarantine_rename_failure() {
        let t = TestRepo::empty();
        let path = t.root.join("settings.json");
        fs::write(&path, b"not json").unwrap();
        fs::set_permissions(&t.root, fs::Permissions::from_mode(0o500)).unwrap();
        let result = JsonStore::new(path.clone(), 4096).load();
        fs::set_permissions(&t.root, fs::Permissions::from_mode(0o700)).unwrap();
        let error = match result { Err(error) => error, Ok(_) => panic!("read-only directory must fail quarantine") };
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert_eq!(fs::read(&path).unwrap(), b"not json");
    }

}
