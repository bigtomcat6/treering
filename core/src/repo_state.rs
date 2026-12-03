use crate::{
    session::{error, valid_graph_token},
    store::JsonStore,
    types::{
        valid_repo_keys, AppError, ErrorCode, FileViewType, Override, RepoCommitOrdering, RepoKey,
        RepoName, RepoState, SavedFilterMode, SavedRepoView, ViewColumnWidths,
        ViewStatePatch, Warning, MAX_SAFE_INTEGER,
    },
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

const FILE_MAX: usize = 4 * 1024 * 1024;
const MAX_WARNINGS: usize = 32;

pub(crate) struct RepoStateStore {
    store: JsonStore,
}

struct Record {
    state: RepoState,
    /// The removed legacy import channel is ignored but retained when present
    /// so reading and unrelated writes never discard native repository data.
    last_import_at: Option<u64>,
}

/// Store keys are the repository root bytes as lowercase hex (SP5 `repo_key`).
fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() % 2 == 0
        && key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Parse the stored shape, dropping every invalid repository entry. Entries
/// dropped for the requested repository are reported by `get`; other
/// repositories' invalid entries never affect an unrelated read.
fn parse(value: Option<Value>) -> (BTreeMap<String, Record>, HashSet<String>) {
    let mut repos = BTreeMap::new();
    let mut invalid = HashSet::new();
    let Some(repos_value) = value.as_ref().and_then(|value| value.get("repos")).and_then(Value::as_object) else {
        return (repos, invalid);
    };
    for (key, entry) in repos_value {
        if !valid_key(key) {
            continue;
        }
        let mut invalid_entry = || invalid.insert(key.clone());
        let Some(object) = entry.as_object() else { invalid_entry(); continue; };
        let Some(state_value) = object.get("state") else { invalid_entry(); continue; };
        let Ok(state) = serde_json::from_value::<RepoState>(state_value.clone()) else { invalid_entry(); continue; };
        // `lastImportAt` belongs to the removed repository-config import
        // channel. It is obsolete on native data: a missing, malformed or
        // oversized value is ignored instead of invalidating the record, and a
        // valid value is preserved verbatim on unrelated writes.
        let last_import_at = object.get("lastImportAt").and_then(Value::as_u64)
            .filter(|value| *value <= MAX_SAFE_INTEGER as u64);
        repos.insert(key.clone(), Record { state, last_import_at });
    }
    (repos, invalid)
}

fn to_value(repos: &BTreeMap<String, Record>) -> Result<Value, AppError> {
    let mut all = Map::new();
    for (key, record) in repos {
        let state = serde_json::to_value(&record.state)
            .map_err(|e| error(ErrorCode::InvalidRequest, &format!("仓库状态字段不合法：{e}")))?;
        let mut item = Map::new();
        item.insert("state".into(), state);
        if let Some(last_import_at) = record.last_import_at {
            item.insert("lastImportAt".into(), Value::from(last_import_at));
        }
        all.insert(key.clone(), Value::Object(item));
    }
    let mut root = Map::new();
    root.insert("version".into(), Value::from(1));
    root.insert("repos".into(), Value::Object(all));
    Ok(Value::Object(root))
}

/// The T16 view keys inside the existing opaque `view` map. They are plain
/// lower-case identifiers so the 128-byte key rule and the 16 KiB map budget
/// stay comfortable even for 64 lossless refs and 16 globs.
const K_BRANCH_MODE: &str = "branchMode";
const K_BRANCH_REFS: &str = "branchRefs";
const K_BRANCH_GLOBS: &str = "branchGlobs";
const K_COLUMNS: &str = "columns";
const K_FILE_VIEW: &str = "fileView";
const K_SHOW_REMOTE: &str = "showRemoteBranches";
const K_SHOW_TAGS: &str = "showTags";
const K_SHOW_STASHES: &str = "showStashes";
const K_FIRST_PARENT: &str = "firstParentOnly";
const K_ORDERING: &str = "commitOrdering";
const K_HIDDEN_REMOTES: &str = "hiddenRemotes";
const VIEW_KEY_MAX: usize = 8192;
const VIEW_COLUMN_MIN: u16 = 60;
const VIEW_COLUMN_MAX: u16 = 400;

fn view_warning(code: &str, message: &str) -> Warning {
    Warning { code: code.into(), message: message.into() }
}

/// The graph option fields have three-state overrides. The stored value is the
/// exact enum name so a future default change cannot silently reinterpret it.
fn override_of(value: &Value) -> Option<Override> {
    match value.as_str()? {
        "default" => Some(Override::Default),
        "enabled" => Some(Override::Enabled),
        "disabled" => Some(Override::Disabled),
        _ => None,
    }
}

fn override_to(value: Override) -> &'static str {
    match value { Override::Default => "default", Override::Enabled => "enabled", Override::Disabled => "disabled" }
}

fn file_view_of(value: &Value) -> Option<FileViewType> {
    match value.as_str()? {
        "default" => Some(FileViewType::Default),
        "tree" => Some(FileViewType::Tree),
        "list" => Some(FileViewType::List),
        _ => None,
    }
}

fn file_view_to(value: FileViewType) -> &'static str {
    match value { FileViewType::Default => "default", FileViewType::Tree => "tree", FileViewType::List => "list" }
}

fn ordering_of(value: &Value) -> Option<RepoCommitOrdering> {
    match value.as_str()? {
        "default" => Some(RepoCommitOrdering::Default),
        "date" => Some(RepoCommitOrdering::Date),
        "authorDate" => Some(RepoCommitOrdering::AuthorDate),
        "topo" => Some(RepoCommitOrdering::Topo),
        _ => None,
    }
}

fn ordering_to(value: RepoCommitOrdering) -> &'static str {
    match value {
        RepoCommitOrdering::Default => "default",
        RepoCommitOrdering::Date => "date",
        RepoCommitOrdering::AuthorDate => "authorDate",
        RepoCommitOrdering::Topo => "topo",
    }
}

fn mode_of(value: &Value) -> Option<SavedFilterMode> {
    match value.as_str()? {
        "all" => Some(SavedFilterMode::All),
        "head" => Some(SavedFilterMode::Head),
        "branches" => Some(SavedFilterMode::Branches),
        _ => None,
    }
}

fn mode_to(value: SavedFilterMode) -> &'static str {
    match value { SavedFilterMode::All => "all", SavedFilterMode::Head => "head", SavedFilterMode::Branches => "branches" }
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: [u8; 16] = *b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    if value.is_empty() || value.len() % 2 != 0 {
        return None;
    }
    let nibble = |byte: u8| match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    };
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        out.push((nibble(pair[0])? << 4) | nibble(pair[1])?);
    }
    Some(out)
}

/// Strictly bounded so one stored value can never expand into a huge in-memory
/// view. Each field fails independently: a bad column width keeps the other
/// restored fields.
fn read_view(map: &Map<String, Value>) -> (SavedRepoView, Vec<Warning>) {
    let mut view = SavedRepoView::default();
    let mut warnings = Vec::new();
    // Decode every stored identity independently. One damaged entry (bad hex,
    // truncated bytes, a non-`refs/` name) must not discard its valid siblings:
    // they are the only lossless record of the user's exact filter, and the
    // branch mode must stay usable for unrelated saves.
    let mut refs_damaged = false;
    if let Some(value) = map.get(K_BRANCH_MODE) {
        match mode_of(value) {
            Some(mode) => view.branch_filter.mode = mode,
            None => warnings.push(view_warning("invalidViewState", "保存的分支筛选模式不合法，已使用默认值。")),
        }
    }
    if let Some(value) = map.get(K_BRANCH_REFS) {
        if let Some(list) = value.as_array() {
            let mut refs = Vec::new();
            let mut bytes = 0usize;
            for (index, item) in list.iter().enumerate() {
                if index >= 64 {
                    refs_damaged = true;
                    break;
                }
                let decoded = item.as_str().and_then(|text| {
                    let raw = hex_decode(text)?;
                    if raw.len() > 512
                        || !raw.starts_with(b"refs/")
                        || raw.iter().any(|byte| *byte == 0 || *byte < 0x20)
                    {
                        return None;
                    }
                    Some(raw)
                });
                match decoded {
                    Some(raw) => {
                        bytes += raw.len();
                        refs.push(raw);
                    }
                    None => refs_damaged = true,
                }
            }
            if bytes > VIEW_KEY_MAX {
                refs_damaged = true;
                refs.clear();
            }
            view.branch_filter.refs = refs;
        }
        if !value.is_array() {
            refs_damaged = true;
        }
        if refs_damaged {
            warnings.push(view_warning(
                "invalidViewState",
                "部分保存的分支筛选引用不合法，已忽略这些引用。",
            ));
        }
    }
    if let Some(value) = map.get(K_BRANCH_GLOBS) {
        let mut damaged = true;
        if let Some(list) = value.as_array() {
            for item in list {
                if let Some(glob) = item.as_str().filter(|glob| valid_graph_token(glob)) {
                    view.branch_filter.globs.push(glob.to_owned());
                    if view.branch_filter.globs.len() == 16 {
                        break;
                    }
                }
            }
            damaged = view.branch_filter.globs.len() != list.len();
        }
        if damaged {
            warnings.push(view_warning(
                "invalidViewState",
                "部分保存的分支筛选模式串不合法，已忽略这些模式串。",
            ));
        }
    }
    if let Some(value) = map.get(K_COLUMNS) {
        let columns = value.as_object().and_then(|object| {
            let column = |name: &str| -> Option<u16> {
                let number = object.get(name)?.as_u64()?;
                u16::try_from(number).ok().filter(|value| {
                    (VIEW_COLUMN_MIN..=VIEW_COLUMN_MAX).contains(value)
                })
            };
            Some(ViewColumnWidths {
                author: column("author")?,
                date: column("date")?,
                hash: column("hash")?,
            })
        });
        match columns {
            Some(columns) => view.columns = columns,
            None => warnings.push(view_warning("invalidViewState", "保存的列宽不合法，已使用默认值。")),
        }
    }
    if let Some(value) = map.get(K_FILE_VIEW) {
        match file_view_of(value) {
            Some(file_view) => view.file_view = file_view,
            None => warnings.push(view_warning("invalidViewState", "保存的文件视图不合法，已使用默认值。")),
        }
    }
    for (key, assign, label) in [
        (K_SHOW_REMOTE, 0u8, "远程分支显示"),
        (K_SHOW_TAGS, 1, "标签显示"),
        (K_SHOW_STASHES, 2, "stash 显示"),
        (K_FIRST_PARENT, 3, "首父显示"),
    ] {
        if let Some(value) = map.get(key) {
            match override_of(value) {
                Some(parsed) => match assign {
                    0 => view.show_remote_branches = parsed,
                    1 => view.show_tags = parsed,
                    2 => view.show_stashes = parsed,
                    _ => view.only_follow_first_parent = parsed,
                },
                None => warnings.push(view_warning("invalidViewState", &format!("保存的{label}覆盖值不合法，已使用默认值。"))),
            }
        }
    }
    if let Some(value) = map.get(K_ORDERING) {
        match ordering_of(value) {
            Some(ordering) => view.commit_ordering = ordering,
            None => warnings.push(view_warning("invalidViewState", "保存的提交排序不合法，已使用默认值。")),
        }
    }
    if let Some(value) = map.get(K_HIDDEN_REMOTES) {
        let remotes = value.as_array().filter(|list| list.len() <= 64).and_then(|list| {
            let mut remotes = Vec::with_capacity(list.len());
            for item in list {
                let text = item.as_str()?;
                if text.is_empty() || text.len() > 255 || text.bytes().any(|b| b.is_ascii_control()) {
                    return None;
                }
                remotes.push(text.to_owned());
            }
            Some(remotes)
        });
        match remotes {
            Some(remotes) => view.hidden_remotes = remotes,
            None => warnings.push(view_warning("invalidViewState", "保存的隐藏远程不合法，已使用默认值。")),
        }
    }
    if view.branch_filter.mode == SavedFilterMode::Branches
        && view.branch_filter.refs.is_empty()
        && view.branch_filter.globs.is_empty()
    {
        // A restored branch mode must carry at least one criterion. Keeping it
        // empty would both make the first request invalid and make every later
        // save of an unrelated field fail `validate_view`; fall back to all
        // branches and say so.
        view.branch_filter.mode = SavedFilterMode::All;
        warnings.push(view_warning(
            "invalidViewState",
            "保存的分支筛选缺少有效条件，已显示全部分支。",
        ));
    }
    (view, warnings)
}

/// Project the T16 fields out of one full record. The typed `RepoState` fields
/// are authoritative for the overrides; the opaque `view` map is authoritative
/// for the losslessly encoded branch filter and column widths. Malformed map
/// values fall back per field and report one warning each.
fn project(state: &RepoState) -> (SavedRepoView, Vec<Warning>) {
    let (mut view, warnings) = read_view(&state.view.0);
    view.file_view = state.file_view_type;
    view.show_remote_branches = state.show_remote_branches;
    view.show_tags = state.show_tags;
    view.show_stashes = state.show_stashes;
    view.only_follow_first_parent = state.only_follow_first_parent;
    view.commit_ordering = state.commit_ordering;
    view.hidden_remotes.clone_from(&state.hide_remotes);
    (view, warnings)
}

fn validate_view(view: &SavedRepoView) -> Result<(), AppError> {
    if view.branch_filter.refs.len() > 64 {
        return Err(error(ErrorCode::InvalidRequest, "保存的分支筛选引用过多"));
    }
    if view.branch_filter.refs.iter().any(|raw| {
        raw.is_empty()
            || raw.len() > 512
            || !raw.starts_with(b"refs/")
            || raw.iter().any(|byte| *byte == 0 || *byte < 0x20)
    }) {
        return Err(error(ErrorCode::InvalidRequest, "保存的分支筛选引用不合法"));
    }
    if view.branch_filter.globs.len() > 16 {
        return Err(error(ErrorCode::InvalidRequest, "保存的分支筛选模式串过多"));
    }
    if view.branch_filter.globs.iter().any(|glob| !valid_graph_token(glob)) {
        return Err(error(ErrorCode::InvalidRequest, "保存的分支筛选模式串不合法"));
    }
    if view.branch_filter.mode == SavedFilterMode::Branches
        && view.branch_filter.refs.is_empty()
        && view.branch_filter.globs.is_empty()
    {
        return Err(error(ErrorCode::InvalidRequest, "分支筛选缺少条件"));
    }
    if !(u16::from(VIEW_COLUMN_MIN)..=u16::from(VIEW_COLUMN_MAX)).contains(&view.columns.author)
        || !(u16::from(VIEW_COLUMN_MIN)..=u16::from(VIEW_COLUMN_MAX)).contains(&view.columns.date)
        || !(u16::from(VIEW_COLUMN_MIN)..=u16::from(VIEW_COLUMN_MAX)).contains(&view.columns.hash)
    {
        return Err(error(ErrorCode::InvalidRequest, "保存的列宽超出范围"));
    }
    if view.hidden_remotes.len() > 64
        || view.hidden_remotes.iter().any(|remote| {
            remote.is_empty() || remote.len() > 255 || remote.bytes().any(|b| b.is_ascii_control())
        })
    {
        return Err(error(ErrorCode::InvalidRequest, "保存的隐藏远程不合法"));
    }
    Ok(())
}

/// Merge only the T16-owned fields into a full record, leaving names, pull
/// request configuration and every other owner's fields exactly as stored.
fn merge(state: &mut RepoState, view: &SavedRepoView) {
    state.file_view_type = view.file_view;
    state.show_remote_branches = view.show_remote_branches;
    state.show_tags = view.show_tags;
    state.show_stashes = view.show_stashes;
    state.only_follow_first_parent = view.only_follow_first_parent;
    state.commit_ordering = view.commit_ordering;
    state.hide_remotes.clone_from(&view.hidden_remotes);
    let map = &mut state.view.0;
    map.insert(K_BRANCH_MODE.into(), Value::from(mode_to(view.branch_filter.mode)));
    map.insert(
        K_BRANCH_REFS.into(),
        Value::Array(view.branch_filter.refs.iter().map(|raw| Value::from(hex_encode(raw))).collect()),
    );
    map.insert(
        K_BRANCH_GLOBS.into(),
        Value::Array(view.branch_filter.globs.iter().map(|glob| Value::from(glob.clone())).collect()),
    );
    let mut columns = Map::new();
    columns.insert("author".into(), Value::from(view.columns.author));
    columns.insert("date".into(), Value::from(view.columns.date));
    columns.insert("hash".into(), Value::from(view.columns.hash));
    map.insert(K_COLUMNS.into(), Value::Object(columns));
    map.insert(K_FILE_VIEW.into(), Value::from(file_view_to(view.file_view)));
    map.insert(K_SHOW_REMOTE.into(), Value::from(override_to(view.show_remote_branches)));
    map.insert(K_SHOW_TAGS.into(), Value::from(override_to(view.show_tags)));
    map.insert(K_SHOW_STASHES.into(), Value::from(override_to(view.show_stashes)));
    map.insert(K_FIRST_PARENT.into(), Value::from(override_to(view.only_follow_first_parent)));
    map.insert(K_ORDERING.into(), Value::from(ordering_to(view.commit_ordering)));
    map.insert(
        K_HIDDEN_REMOTES.into(),
        Value::Array(view.hidden_remotes.iter().map(|remote| Value::from(remote.clone())).collect()),
    );
}

fn apply_patch(view: &mut SavedRepoView, patch: &ViewStatePatch) {
    view.apply_patch(patch);
}

fn warning() -> Warning {
    Warning { code: "invalidRepoState".into(), message: "仓库状态条目不合法，已丢弃。".into() }
}


#[allow(dead_code)] // consumed by Task 4 (get_repo_names)
fn names_truncated() -> Warning {
    Warning {
        code: "repoNamesWarningsTruncated".into(),
        message: "仓库名字警告超过 32 条，已截断。".into(),
    }
}

/// Keep 31 real warnings plus one bounded summary, as spec 4.2 requires.
#[allow(dead_code)] // consumed by Task 4 (get_repo_names)
fn capped(mut warnings: Vec<Warning>) -> Vec<Warning> {
    if warnings.len() > MAX_WARNINGS {
        warnings.truncate(MAX_WARNINGS - 1);
        warnings.push(names_truncated());
    }
    warnings
}

#[cfg(test)]
thread_local! {
    static STORE_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static STORE_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn record_load() { STORE_LOADS.with(|count| count.set(count.get() + 1)); }
#[cfg(test)]
fn record_parse() { STORE_PARSES.with(|count| count.set(count.get() + 1)); }
#[cfg(test)]
fn counts() -> (usize, usize) {
    (STORE_LOADS.with(std::cell::Cell::get), STORE_PARSES.with(std::cell::Cell::get))
}
#[cfg(test)]
fn reset_counts() {
    STORE_LOADS.with(|count| count.set(0));
    STORE_PARSES.with(|count| count.set(0));
}

impl RepoStateStore {
    pub(crate) fn open(dir: &Path) -> Self {
        Self { store: JsonStore::new(dir.join("repo-states.json"), FILE_MAX) }
    }

    fn load(&self) -> Result<BTreeMap<String, Record>, AppError> {
        Ok(parse(self.store.load()?.value).0)
    }

    /// One batch projection over a single load and parse. The caller holds the
    /// `repo_states` lock; an empty request performs no storage access at all.
    #[allow(dead_code)] // consumed by Task 4 (Service::get_repo_names)
    pub(crate) fn get_names(&self, keys: &[RepoKey]) -> Result<(Vec<RepoName>, Vec<Warning>), AppError> {
        if !valid_repo_keys(keys) {
            return Err(error(ErrorCode::InvalidRequest, "仓库键列表不合法"));
        }
        if keys.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let loaded = self.store.load()?;
        #[cfg(test)] record_load();
        let (repos, invalid) = parse(loaded.value);
        #[cfg(test)] record_parse();
        let mut sorted: Vec<&RepoKey> = keys.iter().collect();
        sorted.sort();
        let mut warnings = loaded.warnings;
        let mut names = Vec::with_capacity(sorted.len());
        for key in sorted {
            let name = repos.get(key.as_str()).and_then(|record| record.state.name.clone());
            if invalid.contains(key.as_str()) {
                warnings.push(warning());
            }
            names.push(RepoName { repo_key: key.clone(), name });
        }
        Ok((names, capped(warnings)))
    }

    pub(crate) fn get(&self, repo: &str) -> Result<(RepoState, Vec<Warning>), AppError> {
        let loaded = self.store.load()?;
        let (repos, invalid) = parse(loaded.value);
        let mut warnings = loaded.warnings;
        if invalid.contains(repo) && warnings.len() < MAX_WARNINGS {
            warnings.push(warning());
        }
        Ok(match repos.get(repo) {
            Some(record) => (record.state.clone(), warnings),
            None => (RepoState::default(), warnings),
        })
    }

    /// Replace the repository's state while preserving the obsolete import
    /// field when the native record already carries one.
    pub(crate) fn put(&self, repo: &str, state: &RepoState) -> Result<(), AppError> {
        let mut repos = self.load()?;
        let last_import_at = repos.get(repo).and_then(|record| record.last_import_at);
        repos.insert(repo.to_owned(), Record { state: state.clone(), last_import_at });
        self.store.save(&to_value(&repos)?)
    }

    /// Read the T16 projection of one repository. A missing record is silent
    /// defaults. Malformed `view` values fall back per field with a warning.
    pub(crate) fn restore_view(
        &self,
        repo: &str,
    ) -> Result<(SavedRepoView, Vec<Warning>), AppError> {
        let loaded = self.store.load()?;
        let (repos, invalid) = parse(loaded.value);
        let mut warnings = loaded.warnings;
        if invalid.contains(repo) && warnings.len() < MAX_WARNINGS {
            warnings.push(warning());
        }
        let state = repos.get(repo).map(|record| record.state.clone()).unwrap_or_default();
        let (view, decode) = project(&state);
        warnings.extend(decode);
        Ok((view, capped(warnings)))
    }

    /// Read-only restore. It uses the existing `JsonStore::load_read_only`
    /// typed parse and never creates, quarantines, repairs or rewrites the file.
    /// A missing file is defaults; invalid or unreadable data is defaults plus a
    /// warning naming the reason.
    pub(crate) fn restore_view_read_only(
        &self,
        repo: &str,
    ) -> Result<(SavedRepoView, Vec<Warning>), AppError> {
        let loaded = self.store.load_read_only();
        let value = match loaded {
            Ok(value) => value,
            Err(error) => {
                return Ok((
                    SavedRepoView::default(),
                    vec![view_warning("viewStateUnusable", &format!("保存的仓库视图不可用（{}），已使用默认值。", error.message))],
                ));
            }
        };
        let value = match value {
            Some(value) => value,
            None => return Ok((SavedRepoView::default(), Vec::new())),
        };
        let (repos, invalid) = parse(Some(value));
        let mut warnings = Vec::new();
        if invalid.contains(repo) {
            warnings.push(warning());
        }
        let state = repos.get(repo).map(|record| record.state.clone()).unwrap_or_default();
        let (view, decode) = project(&state);
        warnings.extend(decode);
        Ok((view, warnings))
    }

    /// Merge only the T16-owned fields into the latest record for `repo`. This
    /// runs with the caller's `repo_states` lock held, so the read/modify/write
    /// cannot race another state write. `put` preserves the obsolete import
    /// field, so unrelated owners keep their data.
    pub(crate) fn save_view(
        &self,
        repo: &str,
        patch: &ViewStatePatch,
    ) -> Result<(SavedRepoView, Vec<Warning>), AppError> {
        if patch.is_empty() {
            let (view, warnings) = self.restore_view(repo)?;
            return Ok((view, warnings));
        }
        let (mut view, warnings) = self.restore_view(repo)?;
        apply_patch(&mut view, patch);
        validate_view(&view)?;
        let mut repos = self.load()?;
        let last_import_at = repos.get(repo).and_then(|record| record.last_import_at);
        let mut state = repos.get(repo).map(|record| record.state.clone()).unwrap_or_default();
        merge(&mut state, &view);
        repos.insert(repo.to_owned(), Record { state, last_import_at });
        self.store.save(&to_value(&repos)?)?;
        Ok((view, warnings))
    }
}

/// Strip trailing `/` from `hostRootUrl`, as saves must store the canonical
/// host root (spec 2.3). Keep the `http://`/`https://` scheme itself so a
/// value the contract accepted can never become invalid by normalization.
pub(crate) fn normalize(mut state: RepoState) -> RepoState {
    if let Some(config) = &mut state.pull_request_config {
        let url = &config.host_root_url;
        let scheme = if url.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) { 8 }
            else if url.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) { 7 }
            else { 0 };
        let mut end = url.len();
        while end > scheme && url.as_bytes()[end - 1] == b'/' { end -= 1; }
        config.host_root_url = url[..end].to_owned();
    }
    state
}

#[cfg(test)]
mod tests {
    use super::{normalize, RepoStateStore};
    use crate::review::repo_key;
    use crate::test_common::TestRepo;
    use crate::types::{Override, RepoState, SavedFilterMode, ViewColumnWidths, ViewStatePatch};
    use std::path::Path;

    fn columns(width: u16) -> ViewColumnWidths {
        ViewColumnWidths { author: width, date: 120, hash: 80 }
    }

    #[test]
    fn damaged_saved_refs_keep_valid_identities_and_unrelated_saves() {
        // One valid exact identity, one non-hex value, one identity with an
        // embedded NUL: the valid bytes survive and the bad entries only warn.
        let valid_ref = "726566732f68656164732f6d61696e";
        let non_utf8 = "726566732f68656164732f62ff";
        let bad_ref = "726566732f68656164732f6200";
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = repo_key(Path::new("/a")).to_string();
        let mut state = RepoState::default();
        state.view.0.insert("branchMode".into(), serde_json::Value::from("branches"));
        state.view.0.insert(
            "branchRefs".into(),
            serde_json::json!([valid_ref, "zz", non_utf8, bad_ref]),
        );
        state.view.0.insert("branchGlobs".into(), serde_json::json!([]));
        store.put(&key, &state).unwrap();

        let (view, warnings) = store.restore_view(&key).unwrap();
        assert_eq!(
            view.branch_filter.refs,
            vec![b"refs/heads/main".to_vec(), b"refs/heads/b\xff".to_vec()],
            "valid exact identities survive their damaged siblings"
        );
        assert!(
            warnings.iter().any(|warning| warning.code == "invalidViewState"),
            "the dropped identities are reported: {warnings:?}"
        );

        // The damaged filter must not make an unrelated column save fail. The
        // old decoder dropped all refs while keeping `branches`, so validation
        // rejected every later write to this record.
        let wanted = columns(210);
        let saved = store
            .save_view(
                &key,
                &ViewStatePatch {
                    columns: Some(wanted),
                    ..ViewStatePatch::default()
                },
            )
            .expect("an unrelated column save must succeed despite the damaged filter");
        assert_eq!(saved.0.columns, wanted);
        assert_eq!(saved.0.branch_filter.refs, view.branch_filter.refs);
        let (reread, _) = store.restore_view(&key).unwrap();
        assert_eq!(reread.columns, wanted);
        assert_eq!(reread.branch_filter.refs, view.branch_filter.refs);
    }

    #[test]
    fn damaged_filter_with_no_valid_criteria_restores_all_and_saves_unrelated_fields() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = repo_key(Path::new("/a")).to_string();
        let mut state = RepoState::default();
        state.name = Some("Saved".into());
        state.view.0.insert("branchMode".into(), serde_json::Value::from("branches"));
        state.view.0.insert("branchRefs".into(), serde_json::json!(["zz", ""]));
        state.view.0.insert("branchGlobs".into(), serde_json::json!([]));
        store.put(&key, &state).unwrap();

        let (view, warnings) = store.restore_view(&key).unwrap();
        assert_eq!(
            view.branch_filter.mode,
            SavedFilterMode::All,
            "a branch mode with no surviving criteria cannot restore as `branches`"
        );
        assert!(view.branch_filter.refs.is_empty());
        assert!(warnings.iter().any(|warning| warning.code == "invalidViewState"));

        // The same write that previously failed `分支筛选缺少条件` now persists
        // the unrelated column width and keeps the native name.
        let wanted = columns(170);
        let saved = store
            .save_view(
                &key,
                &ViewStatePatch {
                    columns: Some(wanted),
                    ..ViewStatePatch::default()
                },
            )
            .expect("unrelated fields must save even when the stored filter was damaged");
        assert_eq!(saved.0.columns, wanted);
        assert_eq!(saved.0.branch_filter.mode, SavedFilterMode::All);
        let (reread, _) = store.restore_view(&key).unwrap();
        assert_eq!(reread.columns, wanted);
        let (full, _) = store.get(&key).unwrap();
        assert_eq!(full.name.as_deref(), Some("Saved"));
    }

    #[test]
    fn invalid_saved_globs_without_other_criteria_restore_all() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = repo_key(Path::new("/a")).to_string();
        for invalid in ["", "-topic*", "topic\u{0085}*"] {
            let mut state = RepoState::default();
            state.view.0.insert("branchMode".into(), serde_json::json!("branches"));
            state.view.0.insert("branchGlobs".into(), serde_json::json!([invalid]));
            store.put(&key, &state).unwrap();

            let (view, warnings) = store.restore_view(&key).unwrap();
            assert_eq!(view.branch_filter.mode, SavedFilterMode::All, "{invalid:?}");
            assert!(view.branch_filter.globs.is_empty());
            assert!(warnings.iter().any(|warning| warning.code == "invalidViewState"));
            let (saved, _) = store
                .save_view(&key, &ViewStatePatch {
                    columns: Some(columns(170)),
                    ..ViewStatePatch::default()
                })
                .expect("the damaged filter must not poison unrelated saves");
            assert_eq!(saved.columns, columns(170));
            assert_eq!(saved.branch_filter, view.branch_filter);
        }
    }

    #[test]
    fn invalid_saved_globs_keep_valid_patterns_and_exact_refs() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = repo_key(Path::new("/a")).to_string();
        let mut state = RepoState::default();
        state.view.0.insert("branchMode".into(), serde_json::json!("branches"));
        state.view.0.insert("branchRefs".into(), serde_json::json!(["726566732f68656164732f62ff"]));
        state.view.0.insert("branchGlobs".into(), serde_json::json!(["release/é*", "", 42, "-topic*"]));
        store.put(&key, &state).unwrap();

        let (view, warnings) = store.restore_view(&key).unwrap();
        assert_eq!(view.branch_filter.mode, SavedFilterMode::Branches);
        assert_eq!(view.branch_filter.globs, ["release/é*"]);
        assert_eq!(view.branch_filter.refs, [b"refs/heads/b\xff".to_vec()]);
        assert!(warnings.iter().any(|warning| warning.code == "invalidViewState"));
        let (saved, _) = store
            .save_view(&key, &ViewStatePatch {
                columns: Some(columns(170)),
                ..ViewStatePatch::default()
            })
            .unwrap();
        assert_eq!(saved.branch_filter, view.branch_filter);
    }

    fn custom_state() -> RepoState {
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/contracts-parity.json")).unwrap();
        serde_json::from_value(fixtures["repoState"]["custom"].clone()).unwrap()
    }

    #[test]
    fn put_creates_and_updates_records_without_an_import_channel() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = repo_key(Path::new("/a"));
        let fresh = repo_key(Path::new("/b"));
        let mut state = RepoState::default();
        state.show_tags = Override::Disabled;
        store.put(&key, &state).unwrap();
        state.name = Some("Renamed".into());
        store.put(&key, &state).unwrap();
        let (read, warnings) = store.get(&key).unwrap();
        assert_eq!(read, state);
        assert!(warnings.is_empty());

        let (read, _) = store.get(&fresh).unwrap();
        assert_eq!(read, RepoState::default());
        let file: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.root.join("repo-states.json")).unwrap()).unwrap();
        assert!(file["repos"][&key]["lastImportAt"].is_null(), "new native records do not grow an import field");
    }

    #[test]
    fn obsolete_last_import_at_is_ignored_but_preserved_on_update() {
        let dir = TestRepo::empty();
        let key = repo_key(Path::new("/a"));
        let mut state = RepoState::default();
        state.name = Some("Stored".into());
        std::fs::write(
            dir.root.join("repo-states.json"),
            serde_json::to_vec(&serde_json::json!({
                "version": 1,
                "repos": {&key: {"state": serde_json::to_value(&state).unwrap(), "lastImportAt": 42}}
            })).unwrap(),
        ).unwrap();

        let store = RepoStateStore::open(&dir.root);
        let (read, warnings) = store.get(&key).unwrap();
        assert_eq!(read, state);
        assert!(warnings.is_empty(), "the obsolete field never invalidates a native record");

        state.name = Some("Renamed".into());
        store.put(&key, &state).unwrap();
        let file: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.root.join("repo-states.json")).unwrap()).unwrap();
        assert_eq!(file["repos"][&key]["lastImportAt"], 42, "an unrelated write preserves the obsolete native value");
        assert_eq!(file["repos"][&key]["state"]["name"], "Renamed");
    }

    #[test]
    fn malformed_obsolete_import_field_is_ignored() {
        let dir = TestRepo::empty();
        let key = repo_key(Path::new("/a"));
        let state = RepoState::default();
        for value in [serde_json::json!("invalid"), serde_json::json!(9_007_199_254_740_992u64)] {
            std::fs::write(
                dir.root.join("repo-states.json"),
                serde_json::to_vec(&serde_json::json!({
                    "version": 1,
                    "repos": {&key: {"state": serde_json::to_value(&state).unwrap(), "lastImportAt": value}}
                })).unwrap(),
            ).unwrap();
            let store = RepoStateStore::open(&dir.root);
            let (read, warnings) = store.get(&key).unwrap();
            assert_eq!(read, state);
            assert!(warnings.is_empty(), "obsolete data must not invalidate the record");
        }
    }

    #[test]
    fn normalize_strips_all_trailing_slashes_but_keeps_the_scheme() {
        let mut state = custom_state();
        state.pull_request_config.as_mut().unwrap().host_root_url = "https://h////".into();
        assert_eq!(normalize(state).pull_request_config.unwrap().host_root_url, "https://h");
        for (input, expected) in [("https://", "https://"), ("http://", "http://"), ("https://h//", "https://h")] {
            let mut state = custom_state();
            state.pull_request_config.as_mut().unwrap().host_root_url = input.into();
            assert_eq!(normalize(state).pull_request_config.unwrap().host_root_url, expected, "{input}");
        }
        let state = RepoState::default();
        assert_eq!(normalize(state.clone()), state);
    }
}

#[cfg(test)]
mod repo_name_tests {
    use super::{counts, normalize, reset_counts, RepoStateStore};
    use crate::git::display_bytes;
    use crate::review::repo_key;
    use crate::test_common::TestRepo;
    use crate::types::{ErrorCode, RepoKey, RepoState};
    use serde_json::{Map, Value, json};
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        path::Path,
    };

    fn key(n: usize) -> RepoKey { RepoKey::new(&format!("{n:04x}")).unwrap() }

    fn records(entries: &[(String, Value, u64)]) -> Vec<u8> {
        let mut repos = Map::new();
        for (key, state, last_import_at) in entries {
            repos.insert(key.clone(), json!({"state": state, "lastImportAt": last_import_at}));
        }
        serde_json::to_vec(&json!({"version": 1, "repos": Value::Object(repos)})).unwrap()
    }

    fn name_state(name: Option<&str>) -> Value {
        let mut state = RepoState::default();
        state.name = name.map(str::to_owned);
        serde_json::to_value(&state).unwrap()
    }

    fn invalid_state() -> Value {
        let mut state = name_state(Some("Ignored"));
        state.as_object_mut().unwrap().remove("showTags");
        state
    }

    fn entries() -> Vec<(String, Value, u64)> {
        (0..200).map(|n| (format!("{n:04x}"), name_state(Some(&format!("Name{n}"))), n as u64)).collect()
    }

    #[test]
    fn repo_names_batch_loads_once() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let mut all = entries();
        all[10].1 = invalid_state();
        std::fs::write(dir.root.join("repo-states.json"), records(&all)).unwrap();
        let before = std::fs::read(dir.root.join("repo-states.json")).unwrap();

        let requested: Vec<RepoKey> = (0..200).rev().map(key).collect();
        reset_counts();
        let (names, warnings) = store.get_names(&requested).unwrap();
        assert_eq!(counts(), (1, 1), "one non-empty batch must load and parse exactly once");
        assert_eq!(names.len(), 200);
        for (n, name) in names.iter().enumerate() {
            assert_eq!(name.repo_key, key(n), "names must be sorted by repoKey");
        }
        assert_eq!(names[10].name, None, "invalid RepoState must project null");
        assert_eq!(names[11].name.as_deref(), Some("Name11"));
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "invalidRepoState");
        assert_eq!(std::fs::read(dir.root.join("repo-states.json")).unwrap(), before, "a read must not rewrite the store");

        reset_counts();
        let (empty, warnings) = store.get_names(&[]).unwrap();
        assert!(empty.is_empty() && warnings.is_empty());
        assert_eq!(counts(), (0, 0), "empty batch must not load or parse");

        let over: Vec<RepoKey> = (0..201).map(key).collect();
        reset_counts();
        assert_eq!(store.get_names(&over).unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(counts(), (0, 0), "201 requested keys are rejected before loading");
        reset_counts();
        assert_eq!(store.get_names(&[key(1), key(1)]).unwrap_err().code, ErrorCode::InvalidRequest);
        assert_eq!(counts(), (0, 0), "duplicate requested keys are rejected before loading");
    }

    #[test]
    fn repo_names_invalid_entries_are_isolated_and_truncated() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let mut all: Vec<(String, Value, u64)> = (0..40).map(|n| (format!("{n:04x}"), invalid_state(), n as u64)).collect();
        all[0].1 = name_state(Some("Keep"));
        std::fs::write(dir.root.join("repo-states.json"), records(&all)).unwrap();
        let requested: Vec<RepoKey> = (0..40).rev().map(key).collect();
        let (names, warnings) = store.get_names(&requested).unwrap();
        assert_eq!(names.len(), 40);
        assert_eq!(names[0].name.as_deref(), Some("Keep"), "valid records keep their names");
        assert!(names[1..].iter().all(|name| name.name.is_none()));
        assert_eq!(warnings.len(), 32);
        assert_eq!(warnings[..31].iter().filter(|w| w.code == "invalidRepoState").count(), 31);
        assert_eq!(warnings[31].code, "repoNamesWarningsTruncated");
        assert!(warnings[31].message.len() <= 4096);

        let all: Vec<(String, Value, u64)> = (0..32).map(|n| (format!("{n:04x}"), invalid_state(), 0)).collect();
        std::fs::write(dir.root.join("repo-states.json"), records(&all)).unwrap();
        let requested: Vec<RepoKey> = (0..32).map(key).collect();
        let (names, warnings) = store.get_names(&requested).unwrap();
        assert_eq!(names.len(), 32);
        assert_eq!(warnings.len(), 32);
        assert!(warnings.iter().all(|w| w.code == "invalidRepoState"), "32 warnings need no summary");
    }

    #[test]
    fn repo_names_store_retains_sp6_semantics() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let key = key(1);
        let (names, warnings) = store.get_names(&[key.clone()]).unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].name, None);
        assert!(warnings.is_empty());
        assert!(std::fs::read_dir(&dir.root).unwrap().next().is_none(), "no record must not create the store");

        let mut state = RepoState::default();
        state.name = Some("Stored".into());
        store.put(key.as_str(), &state).unwrap();
        let (names, _) = store.get_names(&[key.clone()]).unwrap();
        assert_eq!(names[0].name.as_deref(), Some("Stored"));
        let (read, _) = store.get(key.as_str()).unwrap();
        assert_eq!(read, state);

        state.name = None;
        store.put(key.as_str(), &state).unwrap();
        let (names, _) = store.get_names(&[key.clone()]).unwrap();
        assert_eq!(names[0].name, None, "name:null clears the stored name");
        let before = std::fs::read(dir.root.join("repo-states.json")).unwrap();
        let reopened = RepoStateStore::open(&dir.root);
        let (names, _) = reopened.get_names(&[key.clone()]).unwrap();
        assert_eq!(names[0].name, None);
        let (read, _) = reopened.get(key.as_str()).unwrap();
        assert_eq!(read, RepoState::default());
        assert_eq!(std::fs::read(dir.root.join("repo-states.json")).unwrap(), before, "reads must not write");
        assert_eq!(normalize(read), RepoState::default());
    }

    #[test]
    fn repo_names_storage_errors_and_quarantine() {
        let dir = TestRepo::empty();
        let path = dir.root.join("repo-states.json");
        let store = RepoStateStore::open(&dir.root);
        std::fs::write(&path, vec![b'x'; 4 * 1024 * 1024 + 1]).unwrap();
        let (names, warnings) = store.get_names(&[key(1)]).unwrap();
        assert_eq!(names[0].name, None);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].code, "storeQuarantined");
        assert!(!path.exists());
        let corrupt: Vec<String> = std::fs::read_dir(&dir.root).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(corrupt.len(), 1, "{corrupt:?}");
        assert!(corrupt[0].starts_with("repo-states.json.corrupt-"));

        std::fs::write(&path, b"not json").unwrap();
        let (names, warnings) = store.get_names(&[key(1)]).unwrap();
        assert_eq!(names[0].name, None);
        assert_eq!(warnings[0].code, "storeQuarantined");
        assert!(!path.exists());

        std::fs::write(&path, records(&[])).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let result = store.get_names(&[key(1)]);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(result.unwrap_err().code, ErrorCode::StorageFailed);
    }

    #[test]
    fn repo_names_use_registered_raw_root() {
        let dir = TestRepo::empty();
        let store = RepoStateStore::open(&dir.root);
        let raw = Path::new(OsStr::from_bytes(b"/caf\xe9"));
        let raw_key = repo_key(raw);
        let (display, _) = display_bytes(raw.as_os_str().as_bytes());
        let display_key = repo_key(Path::new(&display));
        assert_ne!(raw_key, display_key, "escaped display text must not reproduce the raw-byte key");
        for key in [&raw_key, &display_key] {
            assert_eq!(key.len() % 2, 0);
            assert!(key.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{key}");
        }
        let raw = RepoKey::new(&raw_key).unwrap();
        let display = RepoKey::new(&display_key).unwrap();
        let mut state = RepoState::default();
        state.name = Some("Raw root".into());
        store.put(raw.as_str(), &state).unwrap();
        let (names, warnings) = store.get_names(&[raw.clone(), display.clone()]).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(names.iter().find(|n| n.repo_key == raw).unwrap().name.as_deref(), Some("Raw root"));
        assert_eq!(names.iter().find(|n| n.repo_key == display).unwrap().name, None, "display-derived key must not alias the raw root");
        state.name = Some("Display".into());
        store.put(display.as_str(), &state).unwrap();
        let (names, _) = store.get_names(&[raw, display.clone()]).unwrap();
        assert_eq!(names.iter().find(|n| n.repo_key == display).unwrap().name.as_deref(), Some("Display"));
    }
}
