//! Confirmed settings for the find toolbar.
//!
//! Find owns a separate core settings directory,
//! `io.github.bigtomcat6.treering-find`, and never reads or writes the
//! application's store or the sidebar's store. The directory is protected by a
//! stable, nonblocking exclusive lock held for the writable service's lifetime.
//! A second instance can search with in-memory defaults but neither opens nor
//! writes the store.
//!
//! The core request/result types are used directly. This module never names the
//! serialization crate; values are inferred from the core request fields.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use treering_core::git::{DiscoveryEnv, Runner};
use treering_core::service::Service;
use treering_core::types::{
    GetSettingsRequest, SettingsResult, UiState, UpdateSettingsRequest,
};
use treering_graph::{CommitOrderSetting, DateTypeSetting, GraphSettings, graph_options};

use crate::app_state::GraphDisplay;
use crate::data::{GraphQuery, default_graph_options};

use super::find::{format_date_only, format_date_time, format_relative};

pub const KEY_DATE_FORMAT: &str = "date.format";
pub const KEY_DATE_TYPE: &str = "date.type";
pub const KEY_COLUMNS: &str = "defaultColumnVisibility";
pub const KEY_ORDER: &str = "repository.commits.order";
pub const KEY_FIRST_PARENT: &str = "repository.onlyFollowFirstParent";
pub const KEY_REMOTE_BRANCHES: &str = "repository.showRemoteBranches";
pub const KEY_TAGS: &str = "repository.showTags";
pub const KEY_FIND_SHORTCUT: &str = "keyboardShortcut.find";

const DATA_DIR_NAME: &str = "io.github.bigtomcat6.treering-find";
const LOCK_FILE_NAME: &str = "settings.lock";
const READ_ONLY: &str = "设置目录已被另一个实例锁定；当前窗口可以搜索，但不会保存偏好";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DateFormat {
    DateTime,
    DateOnly,
    IsoDateTime,
    IsoOnly,
    Relative,
}

impl DateFormat {
    pub fn from_setting(value: &str) -> Self {
        match value {
            "Date Only" => Self::DateOnly,
            "ISO Date & Time" => Self::IsoDateTime,
            "ISO Date Only" => Self::IsoOnly,
            "Relative" => Self::Relative,
            _ => Self::DateTime,
        }
    }

    pub fn value(self) -> &'static str {
        match self {
            Self::DateTime => "Date & Time",
            Self::DateOnly => "Date Only",
            Self::IsoDateTime => "ISO Date & Time",
            Self::IsoOnly => "ISO Date Only",
            Self::Relative => "Relative",
        }
    }

    /// Compact toolbar label. The full setting value is kept in the tooltip.
    pub fn label(self) -> &'static str {
        match self {
            Self::DateTime => "Date",
            Self::DateOnly => "Day",
            Self::IsoDateTime => "ISO",
            Self::IsoOnly => "ISO-D",
            Self::Relative => "Rel",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::DateTime => Self::DateOnly,
            Self::DateOnly => Self::IsoDateTime,
            Self::IsoDateTime => Self::IsoOnly,
            Self::IsoOnly => Self::Relative,
            Self::Relative => Self::DateTime,
        }
    }

    pub fn formatter(self) -> fn(i64) -> String {
        match self {
            // Keep the existing UTC presentation for the default setting.
            Self::DateTime | Self::IsoDateTime => format_date_time,
            Self::DateOnly | Self::IsoOnly => format_date_only,
            Self::Relative => format_relative,
        }
    }
}

fn default_graph_settings() -> GraphSettings {
    GraphSettings {
        commit_order: CommitOrderSetting::Date,
        include_reflogs: false,
        only_follow_first_parent: false,
        show_checked_out_branch: false,
        show_specific_branches: Vec::new(),
        show_remote_branches: true,
        show_remote_heads: true,
        show_tags: true,
        show_commits_only_referenced_by_tags: true,
        show_stashes: true,
        show_uncommitted: true,
        show_untracked: true,
        use_mailmap: false,
        date_type: DateTypeSetting::AuthorDate,
    }
}

/// One complete confirmed reply from core. `ui` is kept whole so every write
/// preserves the non-find fields exactly as the settings contract requires.
#[derive(Clone, Debug)]
pub struct Confirmed {
    pub graph: GraphSettings,
    pub ui: UiState,
    pub date_format: DateFormat,
    pub show_author: bool,
    pub show_date: bool,
    pub show_commit: bool,
    pub find_letter: Option<char>,
}

impl Default for Confirmed {
    fn default() -> Self {
        Self {
            graph: default_graph_settings(),
            ui: UiState::default(),
            date_format: DateFormat::DateTime,
            show_author: true,
            show_date: true,
            show_commit: true,
            find_letter: Some('F'),
        }
    }
}

impl Confirmed {
    pub fn from_result(result: &SettingsResult) -> Self {
        let graph =
            GraphSettings::from_values(&result.values).unwrap_or_else(|_| default_graph_settings());
        let date_format = result
            .values
            .get(KEY_DATE_FORMAT)
            .and_then(|value| value.as_str())
            .map(DateFormat::from_setting)
            .unwrap_or(DateFormat::DateTime);
        let columns = result
            .values
            .get(KEY_COLUMNS)
            .and_then(|value| value.as_object());
        let column = |name: &str| {
            columns
                .and_then(|object| object.get(name))
                .and_then(|value| value.as_bool())
                .unwrap_or(true)
        };
        let find_letter = result
            .values
            .get(KEY_FIND_SHORTCUT)
            .and_then(|value| value.as_str())
            .and_then(find_binding_letter);
        Self {
            graph,
            ui: result.ui_state.clone(),
            date_format,
            show_author: column("Author"),
            show_date: column("Date"),
            show_commit: column("Commit"),
            find_letter,
        }
    }

    pub fn display(&self) -> GraphDisplay {
        GraphDisplay {
            show_author: self.show_author,
            show_date: self.show_date,
            format_date: self.date_format.formatter(),
        }
    }

    /// Build the graph request from the supported subset, keeping #29's
    /// read defaults for every option this toolbar does not expose.
    pub fn query(&self, branch: Option<&[u8]>) -> GraphQuery {
        let mut options = graph_options(&self.graph, None, None);
        let defaults = default_graph_options();
        options.include_reflogs = defaults.include_reflogs;
        options.hidden_remotes = defaults.hidden_remotes;
        options.show_remote_heads = defaults.show_remote_heads;
        options.show_commits_only_referenced_by_tags =
            defaults.show_commits_only_referenced_by_tags;
        options.show_stashes = defaults.show_stashes;
        options.show_uncommitted = defaults.show_uncommitted;
        options.show_untracked = defaults.show_untracked;
        options.use_mailmap = defaults.use_mailmap;
        GraphQuery {
            options,
            branches: branch.map(|raw| vec![raw.to_vec()]),
        }
    }

    /// Apply a typed setting to the local confirmed copy when no core store is
    /// available (unit tests and an unavailable user data directory).
    pub fn set_text(&mut self, key: &str, value: &str) -> bool {
        match key {
            KEY_DATE_FORMAT => {
                self.date_format = DateFormat::from_setting(value);
                true
            }
            KEY_DATE_TYPE => match value {
                "Author Date" => {
                    self.graph.date_type = DateTypeSetting::AuthorDate;
                    true
                }
                "Commit Date" => {
                    self.graph.date_type = DateTypeSetting::CommitDate;
                    true
                }
                _ => false,
            },
            KEY_ORDER => match value {
                "date" => {
                    self.graph.commit_order = CommitOrderSetting::Date;
                    true
                }
                "author-date" => {
                    self.graph.commit_order = CommitOrderSetting::AuthorDate;
                    true
                }
                "topo" => {
                    self.graph.commit_order = CommitOrderSetting::Topo;
                    true
                }
                _ => false,
            },
            _ => false,
        }
    }

    pub fn set_bool(&mut self, key: &str, value: bool) -> bool {
        match key {
            KEY_FIRST_PARENT => {
                self.graph.only_follow_first_parent = value;
                true
            }
            KEY_REMOTE_BRANCHES => {
                self.graph.show_remote_branches = value;
                true
            }
            KEY_TAGS => {
                self.graph.show_tags = value;
                true
            }
            _ => false,
        }
    }

    pub fn set_columns(&mut self, show_date: bool, show_author: bool, show_commit: bool) {
        self.show_date = show_date;
        self.show_author = show_author;
        self.show_commit = show_commit;
    }
}

/// `CTRL/CMD + F` (or UNASSIGNED) exactly as the keyboard settings schema stores
/// it. Only a single ASCII letter is actionable.
pub fn find_binding_letter(value: &str) -> Option<char> {
    let rest = value.strip_prefix("CTRL/CMD + ")?;
    let mut chars = rest.chars();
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
    _file: File,
}

/// The one existing core settings service, bound to an explicit directory. The
/// caller owns discovery; tests pass a temporary directory and never touch the
/// real application data directory. The lock file stays in place; the kernel
/// releases `flock` ownership when the handle drops.
pub struct CoreSettings {
    service: Arc<Service>,
    last: Mutex<SettingsResult>,
    _lock: DataLock,
}

macro_rules! commit {
    ($self:expr, $changes:expr, $ui:expr) => {{
        let result = $self
            .service
            .update_settings(UpdateSettingsRequest {
                request_id: "find-bar-save".to_string(),
                changes: $changes,
                ui_state: $ui,
            })
            .map_err(|error| error.message)?;
        let confirmed = Confirmed::from_result(&result);
        *$self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = result;
        Ok(confirmed)
    }};
}


impl CoreSettings {
    pub fn open(dir: PathBuf) -> Result<Self, String> {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true).mode(0o700);
        builder
            .create(&dir)
            .map_err(|_| "find settings directory cannot be created".to_string())?;
        // Binding may quarantine invalid settings, so it is a writer operation.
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

    pub fn update_ui(&self, ui: UiState) -> Result<Confirmed, String> {
        let mut changes = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values
            .clone();
        changes.clear();
        commit!(self, changes, Some(ui))
    }

    pub fn update_bool(&self, key: &str, value: bool) -> Result<Confirmed, String> {
        let mut changes = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values
            .clone();
        changes.clear();
        changes.insert(key.to_string(), value.into());
        commit!(self, changes, None)
    }

    pub fn update_text(&self, key: &str, value: &str) -> Result<Confirmed, String> {
        let mut changes = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values
            .clone();
        changes.clear();
        changes.insert(key.to_string(), value.to_string().into());
        commit!(self, changes, None)
    }

    pub fn update_columns(
        &self,
        show_date: bool,
        show_author: bool,
        show_commit: bool,
    ) -> Result<Confirmed, String> {
        let mut changes = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values
            .clone();
        changes.clear();
        let mut columns = self
            .last
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values
            .get(KEY_COLUMNS)
            .cloned()
            .unwrap_or_default();
        if let Some(object) = columns.as_object_mut() {
            object.insert("Date".to_string(), show_date.into());
            object.insert("Author".to_string(), show_author.into());
            object.insert("Commit".to_string(), show_commit.into());
        }
        changes.insert(KEY_COLUMNS.to_string(), columns);
        commit!(self, changes, None)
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
        return Ok(DataLock { _file: file });
    }
    let error = io::Error::last_os_error();
    let code = error.raw_os_error();
    if code == Some(libc::EWOULDBLOCK) || code == Some(libc::EAGAIN) {
        Err(READ_ONLY.to_string())
    } else {
        Err("find settings lock cannot be acquired".to_string())
    }
}

/// The platform application-data base. Find deliberately owns a sibling
/// directory; it never probes or copies the application or sidebar data directory.
#[cfg_attr(test, allow(dead_code))]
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
    use treering_core::types::{GraphDateType, GraphOrder};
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
            (confirmed.date_format.formatter())(1_700_000_000),
            format_date_time(1_700_000_000)
        );
        assert!(confirmed.show_author);
        assert!(confirmed.show_date);
    }

    #[test]
    fn supported_graph_options_change_the_query_without_touching_read_defaults() {
        let mut confirmed = defaults();
        assert!(confirmed.set_text(KEY_ORDER, "topo"));
        assert!(confirmed.set_bool(KEY_FIRST_PARENT, true));
        assert!(confirmed.set_text(KEY_DATE_TYPE, "Commit Date"));
        assert!(confirmed.set_bool(KEY_REMOTE_BRANCHES, false));
        assert!(confirmed.set_bool(KEY_TAGS, false));

        let query = confirmed.query(Some(b"refs/heads/main"));
        assert_eq!(query.options.order, GraphOrder::Topo);
        assert!(query.options.first_parent);
        assert_eq!(query.options.date_type, GraphDateType::Commit);
        assert!(!query.options.show_remote_branches);
        assert!(!query.options.show_tags);
        assert_eq!(query.branches, Some(vec![b"refs/heads/main".to_vec()]));
        let defaults = default_graph_options();
        assert_eq!(query.options.show_uncommitted, defaults.show_uncommitted);
        assert_eq!(query.options.show_stashes, defaults.show_stashes);
        assert_eq!(query.options.show_untracked, defaults.show_untracked);
        assert_eq!(query.options.include_reflogs, defaults.include_reflogs);
        assert_eq!(query.options.use_mailmap, defaults.use_mailmap);
        assert_eq!(query.options.show_remote_heads, defaults.show_remote_heads);
        assert_eq!(
            query.options.show_commits_only_referenced_by_tags,
            defaults.show_commits_only_referenced_by_tags
        );
    }

    #[test]
    fn columns_and_date_formats_round_trip_locally() {
        let mut confirmed = defaults();
        confirmed.set_columns(false, true, false);
        assert!(!confirmed.show_date);
        assert!(confirmed.show_author);
        assert!(!confirmed.show_commit);
        assert!(confirmed.set_text(KEY_DATE_FORMAT, "Relative"));
        assert_eq!(confirmed.date_format, DateFormat::Relative);
        assert_eq!(DateFormat::Relative.next(), DateFormat::DateTime);
    }

    #[test]
    fn invalid_values_are_refused() {
        let mut confirmed = defaults();
        assert!(!confirmed.set_text(KEY_ORDER, "sideways"));
        assert!(!confirmed.set_text(KEY_FIRST_PARENT, "yes"));
    }

    #[test]
    fn keyboard_binding_requires_one_letter_and_respects_reserved_keys() {
        assert_eq!(find_binding_letter("CTRL/CMD + F"), Some('F'));
        assert_eq!(find_binding_letter("UNASSIGNED"), None);
        assert_eq!(find_binding_letter("CTRL/CMD + FOO"), None);
        assert!(is_reserved_find_letter('W'));
        assert!(!is_reserved_find_letter('F'));
    }

    #[test]
    fn settings_persist_only_through_an_explicit_isolated_directory() {
        let dir = TempDir::new();
        let backend = CoreSettings::open(dir.0.clone()).expect("open isolated settings");
        let loaded = backend.load().expect("load defaults");
        assert_eq!(loaded.ui, UiState::default());
        assert_eq!(loaded.query(None), GraphQuery::default());

        let mut ui = loaded.ui.clone();
        ui.find_case_sensitive = true;
        ui.find_regex = true;
        let confirmed = backend.update_ui(ui.clone()).expect("save settings");
        assert_eq!(confirmed.ui, ui);
        assert!(
            backend.update_bool(KEY_FIRST_PARENT, true).is_ok(),
            "the locked owner can save"
        );
        assert!(
            backend.update_text(KEY_ORDER, "author-date").is_ok(),
            "the locked owner can save"
        );
        assert!(
            backend
                .update_text(KEY_DATE_FORMAT, "ISO Date Only")
                .is_ok()
        );
        assert!(
            backend.update_columns(true, false, true).is_ok(),
            "column visibility is a typed save"
        );

        drop(backend);
        let reopened = CoreSettings::open(dir.0.clone()).expect("reopen isolated settings");
        let loaded = reopened.load().expect("reload persisted settings");
        assert!(loaded.ui.find_case_sensitive);
        assert!(loaded.ui.find_regex);
        assert!(loaded.graph.only_follow_first_parent);
        assert_eq!(loaded.graph.commit_order, CommitOrderSetting::AuthorDate);
        assert_eq!(loaded.date_format, DateFormat::IsoOnly);
        assert!(!loaded.show_author);
        assert!(
            dir.0.join("settings.json").exists(),
            "the confirmed settings file lives in the injected directory"
        );
    }

    #[test]
    fn a_contending_instance_cannot_open_or_quarantine_the_owners_store() {
        let dir = TempDir::new();
        let owner = CoreSettings::open(dir.0.clone()).expect("open owner");
        // A bind without the lock quarantines malformed data, even without a save.
        let settings = dir.0.join("settings.json");
        let invalid = b"invalid settings from the locked instance";
        fs::write(&settings, invalid).expect("seed malformed settings under the lock");
        let files = || {
            fs::read_dir(&dir.0)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect::<std::collections::BTreeSet<_>>()
        };
        let before = files();
        let blocked = CoreSettings::open(dir.0.clone());
        assert_eq!(files(), before, "the contender must not quarantine any file");
        assert_eq!(fs::read(&settings).unwrap(), invalid);
        assert_eq!(blocked.err().as_deref(), Some(READ_ONLY));
        assert!(
            owner.update_bool(KEY_TAGS, false).is_ok(),
            "the owner remains writable"
        );
        drop(owner);
        let reopened = CoreSettings::open(dir.0.clone()).expect("lock released");
        assert!(!reopened.load().unwrap().graph.show_tags);
    }
}
