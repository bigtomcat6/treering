//! Confirmed preferences for the find toolbar.
//!
//! The one authority is [`crate::session::CoreSession`]: the toolbar and the
//! sidebar patch the same application-data `preferences-v1.json`. The previous
//! `io.github.bigtomcat6.treering-find` directory is left untouched and is never
//! read, migrated, written or deleted; users who customized the old store must
//! reapply those choices.
//!
//! `CoreSettings` is the isolated test fixture for store-level coverage only;
//! the desktop application never constructs it.

#![allow(dead_code)] // isolated fixture wired only by feature tests

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::service::Service;
use treering_core::types::{
    CommitOrder, DateDisplay, Preferences, PreferencesPatch, RowsPatch, SearchPatch,
    SettingsResult, TimelinePatch, TimestampSource,
};
use treering_core::types::{GetSettingsRequest, UpdateSettingsRequest};

use crate::app_state::GraphDisplay;
#[cfg(test)]
use crate::data::GraphQuery;
use crate::data::{format_date, format_date_only};

use super::find::format_relative;

const DATA_DIR_NAME: &str = "io.github.bigtomcat6.treering-find";
const LOCK_FILE_NAME: &str = "settings.lock";
#[cfg(test)]
const PREFERENCES_FILE_NAME: &str = "preferences-v1.json";
const READ_ONLY: &str = "设置目录已被另一个实例锁定；当前窗口可以搜索，但不会保存偏好";

pub fn date_display_formatter(display: DateDisplay) -> fn(i64) -> String {
    match display {
        DateDisplay::UtcDay => format_date_only,
        DateDisplay::UtcTimestamp => format_date,
        DateDisplay::Relative => format_relative,
    }
}

pub fn date_display_label(display: DateDisplay) -> &'static str {
    match display {
        DateDisplay::UtcDay => "Day",
        DateDisplay::UtcTimestamp => "Time",
        DateDisplay::Relative => "Rel",
    }
}

pub fn next_date_display(display: DateDisplay) -> DateDisplay {
    match display {
        DateDisplay::UtcDay => DateDisplay::UtcTimestamp,
        DateDisplay::UtcTimestamp => DateDisplay::Relative,
        DateDisplay::Relative => DateDisplay::UtcDay,
    }
}

pub fn patch_search(case_sensitive: Option<bool>, regex: Option<bool>) -> PreferencesPatch {
    PreferencesPatch {
        search: Some(SearchPatch { case_sensitive, regex, ..SearchPatch::default() }),
        ..PreferencesPatch::default()
    }
}

pub fn patch_rows(
    show_author: Option<bool>,
    show_date: Option<bool>,
    show_remote_branches: Option<bool>,
    show_tags: Option<bool>,
    first_parent_only: Option<bool>,
) -> PreferencesPatch {
    PreferencesPatch {
        rows: Some(RowsPatch {
            show_author,
            show_date,
            show_remote_branches,
            show_tags,
            first_parent_only,
            ..RowsPatch::default()
        }),
        ..PreferencesPatch::default()
    }
}

pub fn patch_timeline(
    commit_order: Option<CommitOrder>,
    timestamp_source: Option<TimestampSource>,
    date_display: Option<DateDisplay>,
) -> PreferencesPatch {
    PreferencesPatch {
        timeline: Some(TimelinePatch { commit_order, timestamp_source, date_display }),
        ..PreferencesPatch::default()
    }
}

/// One complete confirmed reply from core.
#[derive(Clone, Debug)]
pub struct Confirmed {
    pub preferences: Preferences,
    pub find_letter: Option<char>,
}

impl Default for Confirmed {
    fn default() -> Self {
        Self { preferences: Preferences::default(), find_letter: Some('F') }
    }
}

impl Confirmed {
    pub fn from_preferences(preferences: Preferences) -> Self {
        let find_letter = find_binding_letter(&preferences.search.find_shortcut);
        Self { preferences, find_letter }
    }

    pub fn from_result(result: &SettingsResult) -> Self {
        let find_letter = find_binding_letter(&result.preferences.search.find_shortcut);
        Self { preferences: result.preferences.clone(), find_letter }
    }

    pub fn display(&self) -> GraphDisplay {
        GraphDisplay {
            show_author: self.preferences.rows.show_author,
            show_date: self.preferences.rows.show_date,
            format_date: date_display_formatter(self.preferences.timeline.date_display),
        }
    }

    /// Build the graph request from the current preferences. `branch` is the
    /// toolbar's raw ref identity; unrelated read defaults stay in core.
    #[cfg(test)]
    pub fn query(&self, branch: Option<&[u8]>) -> GraphQuery {
        GraphQuery {
            options: treering_core::settings::graph_options(&self.preferences, None, None),
            branches: branch.map(|raw| vec![raw.to_vec()]),
        }
    }

    pub fn apply_patch(&mut self, patch: &PreferencesPatch) {
        self.preferences.apply_patch(patch);
        self.find_letter = find_binding_letter(&self.preferences.search.find_shortcut);
    }
}

/// A TreeRing-native shortcut stores one uppercase ASCII letter. Only that
/// single letter is actionable.
pub fn find_binding_letter(value: &str) -> Option<char> {
    let mut chars = value.chars();
    let letter = chars.next()?;
    if chars.next().is_some() || !letter.is_ascii_uppercase() {
        return None;
    }
    Some(letter)
}

/// The Solid dispatcher refuses combinations owned by the platform pristine
/// menu or an editing control before any page binding is considered.
pub fn is_reserved_find_letter(letter: char) -> bool {
    matches!(letter, 'H' | 'Q' | 'W' | 'M' | 'A' | 'C' | 'V' | 'X' | 'Z')
}

struct DataLock {
    file: File,
}

impl Drop for DataLock {
    fn drop(&mut self) {
        // Closing alone can leave the lock held by a forked child until exec.
        // SAFETY: This guard owns the live File and is only constructed after locking it.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// Test-only isolated core preferences fixture. Production never constructs it.
pub struct CoreSettings {
    service: Arc<Service>,
    last: Mutex<SettingsResult>,
    _lock: DataLock,
}

impl CoreSettings {
    pub fn open(dir: PathBuf) -> Result<Self, String> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&dir)
            .map_err(|_| "find settings directory cannot be created".to_string())?;
        // Hold the writer lock before capturing the on-disk snapshot.
        let lock = acquire_lock(&dir)?;
        let service = Service::new(
            Runner::new(),
            DiscoveryEnv {
                path: None,
                excluded: Vec::new(),
            },
        );
        service
            .bind_data_dir(dir)
            .map_err(|error| error.message)?;
        let result = service
            .get_settings(GetSettingsRequest {
                request_id: "find-bar-load".to_string(),
            })
            .map_err(|error| error.message)?;
        Ok(Self {
            service: Arc::new(service),
            last: Mutex::new(result),
            _lock: lock,
        })
    }

    #[cfg_attr(test, allow(dead_code))]
    pub fn discover() -> Result<Self, String> {
        let dir = default_data_dir()
            .ok_or_else(|| "no application data directory is available".to_string())?;
        Self::open(dir)
    }

    pub fn load(&self) -> Result<Confirmed, String> {
        let result = self
            .service
            .get_settings(GetSettingsRequest {
                request_id: "find-bar-load".to_string(),
            })
            .map_err(|error| error.message)?;
        let confirmed = Confirmed::from_result(&result);
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        Ok(confirmed)
    }

    /// Save one sparse typed patch. Untouched preference fields survive in the
    /// service and in the native file.
    pub fn update(&self, patch: PreferencesPatch) -> Result<Confirmed, String> {
        let result = self
            .service
            .update_settings(UpdateSettingsRequest {
                request_id: "find-bar-save".to_string(),
                changes: patch,
            })
            .map_err(|error| error.message)?;
        let confirmed = Confirmed::from_result(&result);
        *self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        Ok(confirmed)
    }
}

fn acquire_lock(dir: &Path) -> Result<DataLock, String> {
    let path = dir.join(LOCK_FILE_NAME);
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .open(&path)
        .map_err(|_| "find settings lock cannot be opened".to_string())?;
    let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if locked == 0 {
        return Ok(DataLock { file });
    }
    let error = io::Error::last_os_error();
    let code = error.raw_os_error();
    if code == Some(libc::EWOULDBLOCK) || code == Some(libc::EAGAIN) {
        Err(READ_ONLY.to_string())
    } else {
        Err("find settings lock cannot be acquired".to_string())
    }
}

/// Test fixture only: a private directory for the isolated preferences store.
fn default_data_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    #[cfg(target_os = "macos")]
    {
        Some(
            PathBuf::from(home)
                .join("Library/Application Support")
                .join(DATA_DIR_NAME),
        )
    }
    #[cfg(target_os = "linux")]
    {
        let base = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(&home).join(".local/share"));
        Some(base.join(DATA_DIR_NAME))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = home;
        None
    }
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use treering_core::types::{GraphOrder, TimestampSource};
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "treering-find-settings-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = fs::remove_dir_all(&path);
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn defaults() -> Confirmed {
        Confirmed::default()
    }

    #[test]
    fn default_query_matches_the_existing_read_request() {
        let confirmed = defaults();
        assert_eq!(confirmed.query(None), GraphQuery::default());
        assert_eq!(
            (confirmed.display().format_date)(1_700_000_000),
            format_date_only(1_700_000_000),
            "the visible date defaults to the UTC calendar day"
        );
        assert!(confirmed.display().show_author);
        assert!(confirmed.display().show_date);
    }

    #[test]
    fn supported_graph_options_change_the_query_without_touching_read_defaults() {
        let mut confirmed = defaults();
        confirmed.apply_patch(&patch_timeline(Some(CommitOrder::Topo), Some(TimestampSource::Commit), None));
        confirmed.apply_patch(&patch_rows(None, None, Some(false), Some(false), Some(true)));

        let query = confirmed.query(Some(b"refs/heads/main"));
        assert_eq!(query.options.order, GraphOrder::Topo);
        assert!(query.options.first_parent);
        assert_eq!(query.options.timestamp_source, TimestampSource::Commit);
        assert!(!query.options.show_remote_branches);
        assert!(!query.options.show_tags);
        assert_eq!(query.branches, Some(vec![b"refs/heads/main".to_vec()]));
        let defaults = GraphQuery::default();
        assert_eq!(query.options.show_uncommitted, defaults.options.show_uncommitted);
        assert_eq!(query.options.show_stashes, defaults.options.show_stashes);
        assert_eq!(query.options.show_untracked, defaults.options.show_untracked);
        assert_eq!(query.options.include_reflogs, defaults.options.include_reflogs);
        assert_eq!(query.options.use_mailmap, defaults.options.use_mailmap);
        assert_eq!(query.options.show_remote_heads, defaults.options.show_remote_heads);
        assert_eq!(
            query.options.show_commits_only_referenced_by_tags,
            defaults.options.show_commits_only_referenced_by_tags
        );
    }

    #[test]
    fn columns_and_date_displays_round_trip_locally() {
        let mut confirmed = defaults();
        confirmed.apply_patch(&patch_rows(None, Some(false), None, None, None));
        assert!(!confirmed.display().show_date);
        assert!(confirmed.display().show_author);
        confirmed.apply_patch(&patch_timeline(None, None, Some(DateDisplay::Relative)));
        assert_eq!(confirmed.preferences.timeline.date_display, DateDisplay::Relative);
        assert_eq!(next_date_display(DateDisplay::Relative), DateDisplay::UtcDay);
        assert_eq!(date_display_label(DateDisplay::UtcDay), "Day");
    }

    #[test]
    fn keyboard_binding_requires_one_letter_and_respects_reserved_keys() {
        assert_eq!(find_binding_letter("F"), Some('F'));
        assert_eq!(find_binding_letter("FOO"), None);
        assert_eq!(find_binding_letter("f"), None);
        assert!(is_reserved_find_letter('W'));
        assert!(!is_reserved_find_letter('F'));
    }

    #[test]
    fn preferences_persist_only_through_an_explicit_isolated_directory() {
        let dir = TempDir::new();
        let backend = CoreSettings::open(dir.0.clone()).expect("open isolated preferences");
        let loaded = backend.load().expect("load defaults");
        assert_eq!(loaded.preferences, Preferences::default());
        assert_eq!(loaded.query(None), GraphQuery::default());

        let confirmed = backend
            .update(patch_search(Some(true), Some(true)))
            .expect("save search preferences");
        assert!(confirmed.preferences.search.case_sensitive);
        assert!(confirmed.preferences.search.regex);
        assert!(backend.update(patch_rows(None, None, None, Some(false), Some(true))).is_ok());
        assert!(backend.update(patch_timeline(Some(CommitOrder::AuthorDate), None, None)).is_ok());
        assert!(backend.update(patch_timeline(None, None, Some(DateDisplay::UtcTimestamp))).is_ok());

        drop(backend);
        let reopened = CoreSettings::open(dir.0.clone()).expect("reopen isolated preferences");
        let loaded = reopened.load().expect("reload persisted preferences");
        assert!(loaded.preferences.search.case_sensitive);
        assert!(loaded.preferences.search.regex);
        assert!(loaded.preferences.rows.first_parent_only);
        assert!(!loaded.preferences.rows.show_tags);
        assert_eq!(loaded.preferences.timeline.commit_order, CommitOrder::AuthorDate);
        assert_eq!(loaded.preferences.timeline.date_display, DateDisplay::UtcTimestamp);
        assert!(
            dir.0.join(PREFERENCES_FILE_NAME).exists(),
            "the confirmed preferences file lives in the injected directory"
        );
        assert!(!dir.0.join("settings.json").exists(), "the legacy settings file is never created");
    }

    #[test]
    fn dropping_settings_releases_the_lock_even_with_a_duplicate_descriptor() {
        let dir = TempDir::new();
        let owner = CoreSettings::open(dir.0.clone()).expect("open owner");
        // A forked child can hold the same open file description until exec.
        let duplicate = owner._lock.file.try_clone().expect("duplicate lock descriptor");

        drop(owner);
        let _reopened = CoreSettings::open(dir.0.clone()).expect("lock released despite duplicate");
        drop(duplicate);
    }

    #[test]
    fn a_contending_instance_cannot_open_or_quarantine_the_owners_store() {
        let dir = TempDir::new();
        let owner = CoreSettings::open(dir.0.clone()).expect("open owner");
        let preferences = dir.0.join(PREFERENCES_FILE_NAME);
        owner.update(patch_search(Some(true), None)).expect("owner can write");
        let original = fs::read(&preferences).unwrap();
        let invalid = b"invalid preferences from an external editor";
        fs::write(&preferences, invalid).expect("replace preferences outside the writer lock");
        let files = || {
            fs::read_dir(&dir.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = files();
        let blocked = CoreSettings::open(dir.0.clone());
        assert_eq!(files(), before, "the contender must not quarantine any file");
        assert_eq!(fs::read(&preferences).unwrap(), invalid);
        assert_eq!(blocked.err().as_deref(), Some(READ_ONLY));
        let update = patch_rows(None, None, None, Some(false), None);
        assert!(owner.update(update.clone()).is_err(), "even the owner must preserve an external change");
        assert_eq!(fs::read(&preferences).unwrap(), invalid);
        assert!(owner.load().unwrap().preferences.rows.show_tags);
        assert_eq!(files(), before);

        fs::write(&preferences, original).unwrap();
        owner.update(update).expect("owner can save once the exact snapshot is restored");
        drop(owner);
        let reopened = CoreSettings::open(dir.0.clone()).expect("lock released");
        assert!(!reopened.load().unwrap().preferences.rows.show_tags);
    }
}
