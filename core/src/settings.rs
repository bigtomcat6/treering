//! TreeRing-native preferences: four typed groups in `preferences-v1.json`.
//!
//! The legacy Git Graph settings map is intentionally not read, migrated or
//! rewritten. A `settings.json` left in the data directory is inert bytes.
use crate::store::PreservedLoad;
use crate::types::{
    AppError, DetailsPreferences, DiscoveryPreferences, ErrorCode, GraphPreferences, PagingPreferences,
    Preferences, PreferencesPatch, RowsPreferences, SearchPreferences, SettingsResult,
    TimelinePreferences, Warning,
};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;

pub(crate) const PREFERENCES_FILE: &str = "preferences-v1.json";
pub(crate) const SCAN_DEPTH_KEY: &str = "discovery.scanDepth";
pub(crate) const SCAN_DEPTH_MAX: u8 = 16;
pub(crate) const INITIAL_COUNT_KEY: &str = "paging.initialCount";
pub(crate) const INITIAL_COUNT_RANGE: std::ops::RangeInclusive<usize> = 1..=100_000;
pub(crate) const MORE_COUNT_KEY: &str = "paging.moreCount";
pub(crate) const MORE_COUNT_RANGE: std::ops::RangeInclusive<usize> = 1..=5_000;

const PREFERENCES_MAX: usize = 64 * 1024;
const MAX_WARNINGS: usize = 32;

fn invalid_message(key: &str) -> String {
    format!("偏好 {key} 的值非法")
}

fn invalid(key: &str) -> AppError {
    crate::session::error(ErrorCode::InvalidRequest, &invalid_message(key))
}

/// A negative persisted paging value fails typed decoding before range
/// validation can name its field. The field-specific decoder error is mapped
/// back to its key; every other decode failure keeps the generic warning so
/// unknown and duplicate fields stay authoritative.
fn paging_decode_detail(error: &serde_json::Error) -> Option<String> {
    let message = error.to_string();
    for (needle, key) in [
        ("invalid paging.initialCount", INITIAL_COUNT_KEY),
        ("invalid paging.moreCount", MORE_COUNT_KEY),
    ] {
        if message.contains(needle) {
            return Some(invalid_message(key));
        }
    }
    None
}

fn warning(code: &str, message: String) -> Warning { Warning { code: code.into(), message } }

fn push_warning(warnings: &mut Vec<Warning>, warning: Warning) {
    if warnings.len() < MAX_WARNINGS { warnings.push(warning); }
}

fn valid_find_shortcut(value: &str) -> bool {
    let mut bytes = value.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_uppercase()) && bytes.next().is_none()
}

fn validate_preferences(preferences: &Preferences) -> Result<(), AppError> {
    if preferences.discovery.scan_depth > SCAN_DEPTH_MAX {
        return Err(invalid(SCAN_DEPTH_KEY));
    }
    if !valid_find_shortcut(&preferences.search.find_shortcut) {
        return Err(invalid("search.findShortcut"));
    }
    if !INITIAL_COUNT_RANGE.contains(&preferences.paging.initial_count) {
        return Err(invalid(INITIAL_COUNT_KEY));
    }
    if !MORE_COUNT_RANGE.contains(&preferences.paging.more_count) {
        return Err(invalid(MORE_COUNT_KEY));
    }
    Ok(())
}

/// Validate a sparse patch before any candidate is applied or any file is
/// touched. Unknown fields already failed during typed deserialization.
pub(crate) fn validate_patch(patch: &PreferencesPatch) -> Result<(), AppError> {
    if let Some(discovery) = &patch.discovery {
        if discovery.scan_depth.is_some_and(|depth| depth > SCAN_DEPTH_MAX) {
            return Err(invalid(SCAN_DEPTH_KEY));
        }
    }
    if let Some(search) = &patch.search {
        if let Some(shortcut) = &search.find_shortcut {
            if !valid_find_shortcut(shortcut) {
                return Err(invalid("search.findShortcut"));
            }
        }
    }
    if let Some(paging) = &patch.paging {
        if let Some(count) = paging.initial_count {
            if !INITIAL_COUNT_RANGE.contains(&count) {
                return Err(invalid(INITIAL_COUNT_KEY));
            }
        }
        if let Some(count) = paging.more_count {
            if !MORE_COUNT_RANGE.contains(&count) {
                return Err(invalid(MORE_COUNT_KEY));
            }
        }
    }
    Ok(())
}

fn override_value(value: crate::types::Override, global: bool) -> bool {
    match value {
        crate::types::Override::Enabled => true,
        crate::types::Override::Disabled => false,
        crate::types::Override::Default => global,
    }
}

fn repo_order(value: crate::types::RepoCommitOrdering, global: crate::types::CommitOrder) -> crate::types::CommitOrder {
    match value {
        crate::types::RepoCommitOrdering::Default => global,
        crate::types::RepoCommitOrdering::Date => crate::types::CommitOrder::Date,
        crate::types::RepoCommitOrdering::AuthorDate => crate::types::CommitOrder::AuthorDate,
        crate::types::RepoCommitOrdering::Topo => crate::types::CommitOrder::Topo,
    }
}

/// The single preferences-to-wire mapping for a graph request. Repository
/// overrides still apply to the fields TreeRing exposes in native repo state;
/// fields this product does not expose keep the preference defaults.
pub fn graph_options(
    preferences: &Preferences,
    include_remote: Option<bool>,
    repo: Option<&crate::types::RepoState>,
) -> crate::types::GraphOptions {
    use crate::types::GraphOptions;
    let mut options = preferences.graph_options();
    if let Some(repo) = repo {
        options.order = match repo_order(repo.commit_ordering, preferences.timeline.commit_order) {
            crate::types::CommitOrder::Date => crate::types::GraphOrder::Date,
            crate::types::CommitOrder::AuthorDate => crate::types::GraphOrder::AuthorDate,
            crate::types::CommitOrder::Topo => crate::types::GraphOrder::Topo,
        };
        options.first_parent = override_value(repo.only_follow_first_parent, options.first_parent);
        options.include_reflogs = override_value(repo.include_commits_mentioned_by_reflogs, options.include_reflogs);
        options.show_remote_branches = override_value(repo.show_remote_branches, options.show_remote_branches);
        options.show_tags = override_value(repo.show_tags, options.show_tags);
        options.show_stashes = override_value(repo.show_stashes, options.show_stashes);
        options.hidden_remotes.clone_from(&repo.hide_remotes);
    }
    GraphOptions {
        show_remote_branches: include_remote.unwrap_or(options.show_remote_branches),
        ..options
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreferencesFile {
    version: u64,
    #[serde(default)]
    timeline: TimelinePreferences,
    #[serde(default)]
    rows: RowsPreferences,
    #[serde(default)]
    search: SearchPreferences,
    #[serde(default)]
    discovery: DiscoveryPreferences,
    #[serde(default)]
    graph: GraphPreferences,
    #[serde(default)]
    paging: PagingPreferences,
    #[serde(default)]
    details: DetailsPreferences,
}

impl PreferencesFile {
    fn parse(bytes: &[u8]) -> Result<Preferences, Option<String>> {
        // Serde structs can also decode sequences; the file envelope is an object.
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err(None);
        }
        // Decode directly so duplicate keys reach the typed field checks.
        let Self { version, timeline, rows, search, discovery, graph, paging, details } =
            serde_json::from_slice(bytes).map_err(|error| paging_decode_detail(&error))?;
        if version != 1 { return Err(None); }
        let preferences = Preferences { timeline, rows, search, discovery, graph, paging, details };
        validate_preferences(&preferences).map_err(|error| Some(error.message))?;
        Ok(preferences)
    }
}

pub(crate) struct SettingsState {
    store: crate::store::JsonStore,
    preferences: Preferences,
    warnings: Vec<Warning>,
    write_committed: bool,
    snapshot: PreservedLoad,
}

impl SettingsState {
    /// A missing preferences file yields in-memory defaults without writing.
    /// The legacy `settings.json` is never opened, so malformed or valid bytes
    /// there can never be quarantined or rewritten by this store.
    pub(crate) fn open(dir: &Path) -> Result<Self, AppError> {
        let store = crate::store::JsonStore::new(dir.join(PREFERENCES_FILE), PREFERENCES_MAX);
        let mut warnings = Vec::new();
        let mut invalid_detail = None;
        let (preferences, snapshot) = match store.load_preserving()? {
            PreservedLoad::Missing => (Preferences::default(), PreservedLoad::Missing),
            PreservedLoad::Bytes(bytes) => match PreferencesFile::parse(&bytes) {
                Ok(parsed) => (parsed, PreservedLoad::Bytes(bytes)),
                Err(detail) => {
                    invalid_detail = detail;
                    (Preferences::default(), PreservedLoad::Invalid)
                }
            },
            PreservedLoad::Invalid => (Preferences::default(), PreservedLoad::Invalid),
        };
        if matches!(snapshot, PreservedLoad::Invalid) {
            let message = match invalid_detail {
                Some(detail) => format!("{detail}，已保留原文件并拒绝覆盖。"),
                None => "偏好文件无效，已保留原文件并拒绝覆盖。".into(),
            };
            push_warning(&mut warnings, warning("invalidPreferences", message));
        }
        Ok(Self { store, preferences, warnings, write_committed: false, snapshot })
    }

    /// Whether the last `apply` call had already replaced the file by rename.
    pub(crate) fn last_write_committed(&self) -> bool { self.write_committed }

    pub(crate) fn effective(&self) -> Preferences { self.preferences.clone() }

    pub(crate) fn result(&self) -> SettingsResult {
        SettingsResult { preferences: self.preferences.clone(), warnings: self.warnings.clone() }
    }

    /// Validate the patch and the complete candidate first, then write one
    /// complete native document. A pre-commit failure changes nothing; a
    /// post-rename directory-sync failure adopts the written candidate and
    /// reports a committed StorageFailed.
    pub(crate) fn apply(&mut self, patch: &PreferencesPatch) -> Result<(), AppError> {
        self.write_committed = false;
        let expected = match &self.snapshot {
            PreservedLoad::Missing => None,
            PreservedLoad::Bytes(bytes) => Some(bytes.as_slice()),
            PreservedLoad::Invalid => {
                return Err(crate::session::error(ErrorCode::StorageFailed, "偏好文件无效，已拒绝覆盖原文件"));
            }
        };
        validate_patch(patch)?;
        let mut candidate = self.preferences.clone();
        candidate.apply_patch(patch);
        validate_preferences(&candidate)?;
        let mut file = serde_json::to_value(&candidate)
            .map_err(|_| crate::session::error(ErrorCode::StorageFailed, "偏好无法序列化"))?;
        let Some(object) = file.as_object_mut() else {
            return Err(crate::session::error(ErrorCode::StorageFailed, "偏好无法序列化"));
        };
        object.insert("version".into(), Value::from(1));
        let bytes = serde_json::to_vec(&file)
            .map_err(|_| crate::session::error(ErrorCode::StorageFailed, "偏好无法序列化"))?;
        let outcome = match self.store.save_if_unchanged(&bytes, expected) {
            Ok(()) => Ok(()),
            Err(failure) if failure.committed => {
                Err(crate::session::error(ErrorCode::StorageFailed, "偏好已替换，但目录同步失败，断电持久性无法确认"))
            }
            Err(failure) => return Err(failure.error),
        };
        self.preferences = candidate;
        self.snapshot = PreservedLoad::Bytes(bytes);
        self.warnings.clear();
        self.write_committed = true;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;
    use crate::types::{CommitOrder, TimelinePatch};

    fn patch(order: CommitOrder) -> PreferencesPatch {
        PreferencesPatch {
            timeline: Some(TimelinePatch { commit_order: Some(order), ..TimelinePatch::default() }),
            ..PreferencesPatch::default()
        }
    }

    #[test]
    fn post_rename_directory_sync_failure_adopts_candidate_and_reports_committed() {
        let t = TestRepo::empty();
        let mut state = SettingsState::open(&t.root).unwrap();
        crate::store::fail_next_directory_sync();
        let error = state.apply(&patch(CommitOrder::AuthorDate)).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert!(error.message.contains("偏好已替换，但目录同步失败"), "{error:?}");
        assert_eq!(state.effective().timeline.commit_order, CommitOrder::AuthorDate);
        let file: Value = serde_json::from_slice(&std::fs::read(t.root.join(PREFERENCES_FILE)).unwrap()).unwrap();
        assert_eq!(file["version"], 1);
        assert_eq!(file["timeline"]["commitOrder"], "authorDate");

        // A later partial update builds on the committed candidate.
        state.apply(&patch(CommitOrder::Topo)).unwrap();
        let file: Value = serde_json::from_slice(&std::fs::read(t.root.join(PREFERENCES_FILE)).unwrap()).unwrap();
        assert_eq!(file["timeline"]["commitOrder"], "topo");
        assert_eq!(file["timeline"]["timestampSource"], "author");
        assert_eq!(file["discovery"]["scanDepth"], 3);
    }

    #[test]
    fn legacy_settings_file_is_not_created_or_reopened() {
        let t = TestRepo::empty();
        state_defaults(&t);
    }

    #[test]
    fn default_graph_request_uses_native_timeline_rows_and_graph_defaults() {
        let options = graph_options(&Preferences::default(), None, None);
        assert_eq!(options.order, crate::types::GraphOrder::Date);
        assert!(!options.first_parent);
        assert!(!options.include_reflogs);
        assert!(options.show_remote_branches);
        assert!(options.show_remote_heads);
        assert!(options.show_tags);
        assert!(options.show_commits_only_referenced_by_tags);
        assert!(options.show_stashes);
        assert!(options.show_uncommitted);
        assert!(options.show_untracked);
        assert!(!options.use_mailmap);
        assert_eq!(options.timestamp_source, crate::types::TimestampSource::Author);
        let wire = serde_json::to_value(&options).unwrap();
        assert_eq!(wire["timestampSource"], "author");
    }

    #[test]
    fn repo_overrides_and_toolbar_precedence_are_composed() {
        let mut prefs = Preferences::default();
        prefs.timeline.commit_order = crate::types::CommitOrder::Topo;
        prefs.rows.show_remote_branches = true;
        prefs.rows.show_tags = true;
        prefs.rows.first_parent_only = false;
        let mut repo = crate::types::RepoState::default();
        repo.commit_ordering = crate::types::RepoCommitOrdering::AuthorDate;
        repo.only_follow_first_parent = crate::types::Override::Enabled;
        repo.show_remote_branches = crate::types::Override::Disabled;
        repo.show_tags = crate::types::Override::Disabled;
        repo.include_commits_mentioned_by_reflogs = crate::types::Override::Enabled;
        repo.show_stashes = crate::types::Override::Disabled;
        repo.hide_remotes = vec!["origin".into()];
        let options = graph_options(&prefs, None, Some(&repo));
        assert_eq!(options.order, crate::types::GraphOrder::AuthorDate);
        assert!(options.first_parent);
        assert!(options.include_reflogs);
        assert!(!options.show_remote_branches);
        assert!(!options.show_tags);
        assert!(!options.show_stashes);
        assert_eq!(options.hidden_remotes, vec!["origin".to_string()]);
        let toolbar = graph_options(&prefs, Some(true), Some(&repo));
        assert!(toolbar.show_remote_branches, "the toolbar toggle wins over the repository override");
    }

    fn state_defaults(t: &TestRepo) {
        let state = SettingsState::open(&t.root).unwrap();
        assert_eq!(state.effective(), Preferences::default());
        assert!(std::fs::read_dir(&t.root).unwrap().next().is_none());
        assert!(!t.root.join("settings.json").exists());
    }
}
