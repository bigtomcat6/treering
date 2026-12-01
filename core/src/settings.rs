//! Settings schema table (spec 3.2), defaults and validation.
use crate::types::{AppError, ErrorCode, SettingsResult, UiState, Warning};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rule {
    Bool,
    Int(i64, i64),
    Enum(&'static [&'static str]),
    AppName,
    OptionalAppName,
    Colours,
    MenuVisibility,
    BranchGlobs,
    EmojiMappings,
    PrProviders,
    ColumnVisibility,
    FileEncoding,
    BranchNames,
    ExtraPath,
}

#[derive(Clone, Copy)]
pub(crate) struct SettingDef {
    pub key: &'static str,
    pub rule: Rule,
    pub default: fn() -> Value,
}

pub(crate) const MAX_DEPTH_KEY: &str = "maxDepthOfRepoSearch";
pub(crate) const MAX_DEPTH_DEFAULT: u8 = 3;

const KEYBOARD_SHORTCUTS: &[&str] = &[
    "UNASSIGNED", "CTRL/CMD + A", "CTRL/CMD + B", "CTRL/CMD + C", "CTRL/CMD + D", "CTRL/CMD + E",
    "CTRL/CMD + F", "CTRL/CMD + G", "CTRL/CMD + H", "CTRL/CMD + I", "CTRL/CMD + J", "CTRL/CMD + K",
    "CTRL/CMD + L", "CTRL/CMD + M", "CTRL/CMD + N", "CTRL/CMD + O", "CTRL/CMD + P", "CTRL/CMD + Q",
    "CTRL/CMD + R", "CTRL/CMD + S", "CTRL/CMD + T", "CTRL/CMD + U", "CTRL/CMD + V", "CTRL/CMD + W",
    "CTRL/CMD + X", "CTRL/CMD + Y", "CTRL/CMD + Z",
];

/// The 77 implemented settings in the spec 3.2 table order.
pub(crate) static SETTINGS: &[SettingDef] = &[
    SettingDef { key: "commitDetailsView.autoCenter", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "commitDetailsView.fileView.fileTree.compactFolders", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "commitDetailsView.fileView.type", rule: Rule::Enum(&["File Tree", "File List"]), default: || json!("File Tree") },
    SettingDef { key: "commitDetailsView.location", rule: Rule::Enum(&["Inline", "Docked to Bottom"]), default: || json!("Inline") },
    SettingDef { key: "contextMenuActionsVisibility", rule: Rule::MenuVisibility, default: || json!({}) },
    SettingDef { key: "customBranchGlobPatterns", rule: Rule::BranchGlobs, default: || json!([]) },
    SettingDef { key: "customEmojiShortcodeMappings", rule: Rule::EmojiMappings, default: || json!([]) },
    SettingDef { key: "customPullRequestProviders", rule: Rule::PrProviders, default: || json!([]) },
    SettingDef { key: "date.format", rule: Rule::Enum(&["Date & Time", "Date Only", "ISO Date & Time", "ISO Date Only", "Relative"]), default: || json!("Date & Time") },
    SettingDef { key: "date.type", rule: Rule::Enum(&["Author Date", "Commit Date"]), default: || json!("Author Date") },
    SettingDef { key: "defaultColumnVisibility", rule: Rule::ColumnVisibility, default: || json!({"Date":true,"Author":true,"Commit":true}) },
    SettingDef { key: "dialog.addTag.pushToRemote", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.addTag.type", rule: Rule::Enum(&["Annotated", "Lightweight"]), default: || json!("Annotated") },
    SettingDef { key: "dialog.applyStash.reinstateIndex", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.cherryPick.noCommit", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.cherryPick.recordOrigin", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.createBranch.checkOut", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.deleteBranch.forceDelete", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.fetchIntoLocalBranch.forceFetch", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.fetchRemote.prune", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.fetchRemote.pruneTags", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.general.referenceInputSpaceSubstitution", rule: Rule::Enum(&["None", "Hyphen", "Underscore"]), default: || json!("None") },
    SettingDef { key: "dialog.merge.noCommit", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.merge.noFastForward", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "dialog.merge.squashCommits", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.merge.squashMessageFormat", rule: Rule::Enum(&["Default", "Git SQUASH_MSG"]), default: || json!("Default") },
    SettingDef { key: "dialog.popStash.reinstateIndex", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.pullBranch.noFastForward", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.pullBranch.squashCommits", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.pullBranch.squashMessageFormat", rule: Rule::Enum(&["Default", "Git SQUASH_MSG"]), default: || json!("Default") },
    SettingDef { key: "dialog.rebase.ignoreDate", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "dialog.rebase.launchInteractiveRebase", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "dialog.resetCurrentBranchToCommit.mode", rule: Rule::Enum(&["Soft", "Mixed", "Hard"]), default: || json!("Mixed") },
    SettingDef { key: "dialog.resetUncommittedChanges.mode", rule: Rule::Enum(&["Mixed", "Hard"]), default: || json!("Mixed") },
    SettingDef { key: "dialog.stashUncommittedChanges.includeUntracked", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "enhancedAccessibility", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "fileEncoding", rule: Rule::FileEncoding, default: || json!("utf8") },
    SettingDef { key: "graph.colours", rule: Rule::Colours, default: || json!(["#0085d9","#d9008f","#00d90a","#d98500","#a300d9","#ff0000","#00d9cc","#e138e8","#85d900","#dc5b23","#6f24d6","#ffcc00"]) },
    SettingDef { key: "graph.style", rule: Rule::Enum(&["rounded", "angular"]), default: || json!("rounded") },
    SettingDef { key: "graph.uncommittedChanges", rule: Rule::Enum(&["Open Circle at the Uncommitted Changes", "Open Circle at the Checked Out Commit"]), default: || json!("Open Circle at the Uncommitted Changes") },
    SettingDef { key: "keyboardShortcut.find", rule: Rule::Enum(KEYBOARD_SHORTCUTS), default: || json!("CTRL/CMD + F") },
    SettingDef { key: "keyboardShortcut.refresh", rule: Rule::Enum(KEYBOARD_SHORTCUTS), default: || json!("CTRL/CMD + R") },
    SettingDef { key: "keyboardShortcut.scrollToHead", rule: Rule::Enum(KEYBOARD_SHORTCUTS), default: || json!("CTRL/CMD + H") },
    SettingDef { key: "keyboardShortcut.scrollToStash", rule: Rule::Enum(KEYBOARD_SHORTCUTS), default: || json!("CTRL/CMD + S") },
    SettingDef { key: "markdown", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "referenceLabels.alignment", rule: Rule::Enum(&["Normal", "Branches (on the left) & Tags (on the right)", "Branches (aligned to the graph) & Tags (on the right)"]), default: || json!("Normal") },
    SettingDef { key: "referenceLabels.combineLocalAndRemoteBranchLabels", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.commits.fetchAvatars", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.commits.initialLoad", rule: Rule::Int(1, 5000), default: || json!(300) },
    SettingDef { key: "repository.commits.loadMore", rule: Rule::Int(1, 5000), default: || json!(100) },
    SettingDef { key: "repository.commits.loadMoreAutomatically", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.commits.mute.commitsThatAreNotAncestorsOfHead", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.commits.mute.mergeCommits", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.commits.order", rule: Rule::Enum(&["date", "author-date", "topo"]), default: || json!("date") },
    SettingDef { key: "repository.commits.showSignatureStatus", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.fetchAndPrune", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.fetchAndPruneTags", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.includeCommitsMentionedByReflogs", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.onLoad.scrollToHead", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.onLoad.showCheckedOutBranch", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.onLoad.showSpecificBranches", rule: Rule::BranchNames, default: || json!([]) },
    SettingDef { key: "repository.onlyFollowFirstParent", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.showCommitsOnlyReferencedByTags", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showRemoteBranches", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showRemoteHeads", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showStashes", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showTags", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showUncommittedChanges", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.showUntrackedFiles", rule: Rule::Bool, default: || json!(true) },
    SettingDef { key: "repository.sign.commits", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.sign.tags", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: "repository.useMailmap", rule: Rule::Bool, default: || json!(false) },
    SettingDef { key: MAX_DEPTH_KEY, rule: Rule::Int(0, 16), default: || json!(MAX_DEPTH_DEFAULT) },
    SettingDef { key: "repositoryDropdownOrder", rule: Rule::Enum(&["Manual", "Full Path", "Name"]), default: || json!("Manual") },
    SettingDef { key: "integrations.terminalApp", rule: Rule::AppName, default: || json!("Terminal") },
    SettingDef { key: "integrations.openFileApp", rule: Rule::OptionalAppName, default: || json!("") },
    SettingDef { key: "git.extraPath", rule: Rule::ExtraPath, default: || json!([]) },
];

/// The 58 right-click menu actions grouped by menu name.
pub(crate) static MENU_ACTIONS: &[(&str, &[&str])] = &[
    ("branch", &["checkout", "rename", "delete", "merge", "rebase", "push", "viewIssue", "createPullRequest", "createArchive", "selectInBranchesDropdown", "unselectInBranchesDropdown", "copyName"]),
    ("commit", &["addTag", "createBranch", "checkout", "cherrypick", "revert", "drop", "merge", "rebase", "reset", "copyHash", "copySubject"]),
    ("commitDetailsViewFile", &["viewDiff", "viewFileAtThisRevision", "viewDiffWithWorkingFile", "openFile", "markAsReviewed", "markAsNotReviewed", "resetFileToThisRevision", "copyAbsoluteFilePath", "copyRelativeFilePath"]),
    ("remoteBranch", &["checkout", "delete", "fetch", "merge", "pull", "viewIssue", "createPullRequest", "createArchive", "selectInBranchesDropdown", "unselectInBranchesDropdown", "copyName"]),
    ("stash", &["apply", "createBranch", "pop", "drop", "copyName", "copyHash"]),
    ("tag", &["viewDetails", "delete", "push", "createArchive", "copyName"]),
    ("uncommittedChanges", &["stash", "reset", "clean", "openSourceControlView"]),
];

fn invalid(key: &str) -> AppError {
    crate::session::error(ErrorCode::InvalidRequest, &format!("设置 {key} 的值非法"))
}

fn bad_char(s: &str) -> bool { s.bytes().any(|b| b.is_ascii_control()) }
fn clean_len(s: &str, min: usize, max: usize) -> bool { (min..=max).contains(&s.len()) && !bad_char(s) }

fn valid_colour(s: &str) -> bool {
    if let Some(hex) = s.strip_prefix('#') {
        return [3usize, 4, 6, 8].contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    let (with_alpha, rest) = if let Some(rest) = s.strip_prefix("rgba(") { (true, rest) } else if let Some(rest) = s.strip_prefix("rgb(") { (false, rest) } else { return false };
    let Some(inner) = rest.strip_suffix(')') else { return false };
    let mut parts = inner.split(',');
    let channel = |p: Option<&str>| p.and_then(|p| p.trim().parse::<u32>().ok()).is_some_and(|n| n <= 255);
    let alpha = |p: Option<&str>| p.and_then(|p| p.trim().parse::<f64>().ok()).is_some_and(|a| (0.0..=1.0).contains(&a));
    let r = channel(parts.next());
    let g = channel(parts.next());
    let b = channel(parts.next());
    if with_alpha { r && g && b && alpha(parts.next()) && parts.next().is_none() } else { r && g && b && parts.next().is_none() }
}

fn valid_glob(s: &str) -> bool { clean_len(s, 1, 255) && !s.starts_with('-') }

fn valid_app_name(s: &str) -> bool {
    if !clean_len(s, 1, 255) || s.starts_with('-') { return false; }
    if s.contains('/') { s.starts_with('/') && s.ends_with(".app") } else { true }
}

fn valid_menu_visibility(value: &Value) -> bool {
    let Some(object) = value.as_object() else { return false };
    if !object.values().all(|v| v.is_object()) { return false; }
    object.iter().all(|(group, actions)| {
        let Some((_, known)) = MENU_ACTIONS.iter().find(|(g, _)| *g == group) else { return false };
        let Some(actions_object) = actions.as_object() else { return false };
        actions_object.len() <= known.len()
            && actions_object.iter().all(|(action, visible)| visible.is_boolean() && known.contains(&action.as_str()))
    })
}

fn valid_branch_glob(v: &Value) -> bool {
    let Some(object) = v.as_object() else { return false };
    if object.len() != 2 { return false; }
    object.get("name").and_then(Value::as_str).is_some_and(|s| clean_len(s, 1, 255))
        && object.get("glob").and_then(Value::as_str).is_some_and(valid_glob)
}

fn valid_emoji_mapping(v: &Value) -> bool {
    let Some(object) = v.as_object() else { return false };
    if object.len() != 2 { return false; }
    let short_ok = object.get("shortcode").and_then(Value::as_str).is_some_and(|s| {
        let inner = s.strip_prefix(':').and_then(|rest| rest.strip_suffix(':'));
        inner.is_some_and(|name| (1..=62).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'+' || b == b'-'))
    });
    short_ok && object.get("emoji").and_then(Value::as_str).is_some_and(|s| (1..=32).contains(&s.len()))
}

fn valid_pr_provider(v: &Value) -> bool {
    let Some(object) = v.as_object() else { return false };
    if object.len() != 2 { return false; }
    object.get("name").and_then(Value::as_str).is_some_and(|s| clean_len(s, 1, 64))
        && object.get("templateUrl").and_then(Value::as_str).is_some_and(|s| clean_len(s, 1, 2048))
}

fn validate_value(key: &str, value: &Value) -> Result<(), AppError> {
    let def = SETTINGS.iter().find(|d| d.key == key).ok_or_else(|| invalid(key))?;
    let ok = match def.rule {
        Rule::Bool => value.is_boolean(),
        Rule::Int(lo, hi) => value.as_i64().is_some_and(|n| (lo..=hi).contains(&n)),
        Rule::Enum(options) => value.as_str().is_some_and(|s| options.contains(&s)),
        Rule::AppName => value.as_str().is_some_and(valid_app_name),
        Rule::OptionalAppName => value.as_str().is_some_and(|s| s.is_empty() || valid_app_name(s)),
        Rule::Colours => value.as_array().is_some_and(|a| (1..=64).contains(&a.len()) && a.iter().all(|v| v.as_str().is_some_and(valid_colour))),
        Rule::MenuVisibility => valid_menu_visibility(value),
        Rule::BranchGlobs => value.as_array().is_some_and(|a| (0..=64).contains(&a.len()) && a.iter().all(valid_branch_glob)),
        Rule::EmojiMappings => value.as_array().is_some_and(|a| (0..=1000).contains(&a.len()) && a.iter().all(valid_emoji_mapping)),
        Rule::PrProviders => value.as_array().is_some_and(|a| (0..=64).contains(&a.len()) && a.iter().all(valid_pr_provider)),
        Rule::ColumnVisibility => value.as_object().is_some_and(|o| {
            o.len() == 3
                && o.get("Date").is_some_and(Value::is_boolean)
                && o.get("Author").is_some_and(Value::is_boolean)
                && o.get("Commit").is_some_and(Value::is_boolean)
        }),
        Rule::FileEncoding => value.as_str().is_some_and(|s| {
            (1..=64).contains(&s.len())
                && s.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
                && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'_' || b == b':' || b == b'-')
        }),
        Rule::BranchNames => value.as_array().is_some_and(|a| {
            (0..=64).contains(&a.len()) && a.iter().all(|v| v.as_str().is_some_and(|s| clean_len(s, 1, 255) && !s.contains('\t')))
        }),
        Rule::ExtraPath => value.as_array().is_some_and(|a| {
            (0..=16).contains(&a.len()) && a.iter().all(|v| {
                v.as_str().is_some_and(|s| s.len() <= 1024 && s.starts_with('/') && !s.contains(':') && !bad_char(s))
            })
        }),
    };
    if ok { Ok(()) } else { Err(invalid(key)) }
}

/// Unknown keys and invalid values both produce `InvalidRequest` naming the key.
pub(crate) fn validate(key: &str, value: &Value) -> Result<(), AppError> {
    validate_value(key, value)
}

pub(crate) fn validate_ui_state(ui: &UiState) -> Result<(), AppError> {
    if let Some(config) = &ui.issue_linking_config {
        if !clean_len(&config.issue, 1, 1024) || !clean_len(&config.url, 1, 2048) {
            return Err(crate::session::error(ErrorCode::InvalidRequest, "界面状态中的 issue 链接配置非法"));
        }
    }
    Ok(())
}

/// Live settings snapshot: explicit values over defaults.
#[derive(Clone, Debug)]
pub struct Settings { values: Map<String, Value> }

impl Settings {
    pub fn defaults() -> Self {
        let mut values = Map::new();
        for def in SETTINGS { values.insert(def.key.to_owned(), (def.default)()); }
        Self { values }
    }
    pub fn bool(&self, key: &str) -> bool {
        match self.value(key) { Value::Bool(b) => *b, _ => panic!("settings key {key} is not a bool") }
    }
    pub fn str(&self, key: &str) -> &str {
        match self.value(key) { Value::String(s) => s, _ => panic!("settings key {key} is not a string") }
    }
    pub fn paths(&self, key: &str) -> Vec<PathBuf> {
        match self.value(key) {
            Value::Array(items) => items.iter().filter_map(|v| v.as_str().map(PathBuf::from)).collect(),
            _ => panic!("settings key {key} is not an array"),
        }
    }
    pub(crate) fn max_depth(&self) -> u8 {
        self.value(MAX_DEPTH_KEY)
            .as_u64()
            .and_then(|value| u8::try_from(value).ok())
            .unwrap_or(MAX_DEPTH_DEFAULT)
    }
    pub fn value(&self, key: &str) -> &Value {
        self.values.get(key).unwrap_or_else(|| panic!("unknown settings key {key}"))
    }
}

const MAX_WARNINGS: usize = 32;
const SETTINGS_FILE_MAX: usize = 256 * 1024;

fn warning(code: &str, message: String) -> Warning { Warning { code: code.into(), message } }

fn push_warning(warnings: &mut Vec<Warning>, w: Warning) {
    if warnings.len() < MAX_WARNINGS { warnings.push(w); }
}

pub(crate) struct SettingsState {
    store: crate::store::JsonStore,
    explicit: Map<String, Value>,
    ui: UiState,
    warnings: Vec<Warning>,
    write_committed: bool,
}

impl SettingsState {
    pub(crate) fn open(dir: &Path) -> Result<Self, AppError> {
        let store = crate::store::JsonStore::new(dir.join("settings.json"), SETTINGS_FILE_MAX);
        let loaded = store.load()?;
        let mut warnings = loaded.warnings;
        let mut explicit = Map::new();
        let mut ui = UiState::default();
        if let Some(value) = loaded.value {
            if let Some(object) = value.as_object() {
                if let Some(settings) = object.get("settings").and_then(Value::as_object) {
                    for (key, value) in settings {
                        if SETTINGS.iter().any(|d| d.key == key) {
                            match validate_value(key, value) {
                                Ok(()) => { explicit.insert(key.clone(), value.clone()); }
                                Err(e) => push_warning(&mut warnings, warning("invalidSetting", e.message.clone())),
                            }
                        } else {
                            push_warning(&mut warnings, warning("unknownSetting", format!("未知设置键 {key}")));
                        }
                    }
                }
                match object.get("uiState") {
                    None => {}
                    Some(Value::Null) => {}
                    Some(ui_state) => {
                        match serde_json::from_value::<UiState>(ui_state.clone()) {
                            Ok(parsed) if validate_ui_state(&parsed).is_ok() => ui = parsed,
                            _ => push_warning(&mut warnings, warning("invalidSetting", "界面状态非法，已恢复默认".into())),
                        }
                    }
                }
            }
        }
        Ok(Self { store, explicit, ui, warnings, write_committed: false })
    }

    /// Whether the last `apply` call had already replaced the file by rename.
    pub(crate) fn last_write_committed(&self) -> bool { self.write_committed }

    pub(crate) fn effective(&self) -> Settings {
        let mut values = Settings::defaults().values;
        for (key, value) in &self.explicit { values.insert(key.clone(), value.clone()); }
        Settings { values }
    }

    pub(crate) fn result(&self) -> SettingsResult {
        let effective = self.effective();
        let mut explicit: Vec<String> = self.explicit.keys().cloned().collect();
        explicit.sort();
        SettingsResult { values: effective.values, explicit, ui_state: self.ui.clone(), warnings: self.warnings.clone() }
    }

    /// Validates everything first, then writes the file. A pre-commit failure
    /// changes nothing; a post-rename directory-sync failure adopts the
    /// written candidate and reports a committed StorageFailed.
    pub(crate) fn apply(&mut self, changes: &Map<String, Value>, ui: Option<&UiState>) -> Result<(), AppError> {
        self.write_committed = false;
        for (key, value) in changes {
            if value.is_null() {
                if !SETTINGS.iter().any(|d| d.key == key) { return Err(invalid(key)); }
            } else {
                validate_value(key, value)?;
            }
        }
        if let Some(ui) = ui { validate_ui_state(ui)?; }
        let mut explicit = self.explicit.clone();
        for (key, value) in changes {
            if value.is_null() { explicit.remove(key); } else { explicit.insert(key.clone(), value.clone()); }
        }
        let mut next_ui = self.ui.clone();
        if let Some(ui) = ui { next_ui = ui.clone(); }
        let file = serde_json::json!({
            "version": 1,
            "settings": explicit,
            "uiState": serde_json::to_value(&next_ui).map_err(|_| crate::session::error(ErrorCode::StorageFailed, "界面状态无法序列化"))?,
        });
        match self.store.save_with_outcome(&file) {
            Ok(()) => {
                self.explicit = explicit;
                self.ui = next_ui;
                self.warnings.clear();
                self.write_committed = true;
                Ok(())
            }
            Err(failure) if failure.committed => {
                self.explicit = explicit;
                self.ui = next_ui;
                self.write_committed = true;
                Err(crate::session::error(ErrorCode::StorageFailed, "设置已替换，但目录同步失败，断电持久性无法确认"))
            }
            Err(failure) => Err(failure.error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;
    use crate::types::IssueLinkingConfig;
    use std::collections::HashSet;

    fn section<'a>(doc: &'a str, start: &str, end: &str) -> &'a str {
        let begin = doc.find(start).unwrap();
        let finish = doc[begin..].find(end).unwrap() + begin;
        &doc[begin..finish]
    }

    fn markers<'a>(text: &'a str, prefix: &str) -> Vec<&'a str> {
        let mut out = Vec::new();
        let mut rest = text;
        while let Some(start) = rest.find(prefix) {
            let after = &rest[start + 1..];
            let end = after.find('`').unwrap();
            out.push(&after[..end]);
            rest = &after[end + 1..];
        }
        out
    }

    fn ok(key: &str, value: Value) {
        assert!(validate(key, &value).is_ok(), "valid value rejected for {key}: {value}");
    }

    fn bad(key: &str, value: Value) {
        let error = validate(key, &value).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest, "invalid value accepted for {key}: {value}");
        assert!(error.message.contains(key), "validation message must name {key}: {error:?}");
    }

    #[test]
    fn table_has_77_unique_keys() {
        assert_eq!(SETTINGS.len(), 77);
        let keys = SETTINGS.iter().map(|d| d.key).collect::<HashSet<_>>();
        assert_eq!(keys.len(), 77);
    }

    #[test]
    fn table_matches_parity_doc() {
        let doc = include_str!("../../docs/PARITY.md");
        let mut documented = markers(section(doc, "### 2.1", "### 2.2"), "`set:")
            .into_iter()
            .map(|m| m.strip_prefix("set:").unwrap())
            .collect::<Vec<_>>();
        // The single 项目树 addition is the §2.2 maxDepth key;
        // other VS Code-only rows stay unimplemented.
        documented.extend(markers(section(doc, "### 2.2", "### 2.3"), "`set:")
            .into_iter()
            .filter(|m| *m == "set:maxDepthOfRepoSearch")
            .map(|m| m.strip_prefix("set:").unwrap()));
        documented.sort();
        let mut actual = SETTINGS.iter().map(|d| d.key).collect::<Vec<_>>();
        actual.sort();
        assert_eq!(actual, documented);
    }

    #[test]
    fn menu_actions_match_parity_doc() {
        let doc = include_str!("../../docs/PARITY.md");
        let mut documented = markers(section(doc, "## 1.", "## 2."), "`menu:")
            .into_iter()
            .map(str::to_owned)
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        documented.sort();
        let mut actual = MENU_ACTIONS
            .iter()
            .flat_map(|(group, actions)| actions.iter().map(move |action| format!("menu:{group}.{action}")))
            .collect::<Vec<_>>();
        actual.sort();
        assert_eq!(actual, documented);
        assert_eq!(MENU_ACTIONS.iter().map(|(_, a)| a.len()).sum::<usize>(), 58);
    }

    #[test]
    fn rule_samples() {
        for value in [json!(1), json!(5000)] { ok("repository.commits.initialLoad", value); }
        for value in [json!(0), json!(5001), json!(1.5), json!("3")] { bad("repository.commits.initialLoad", value); }

        for value in [json!(0), json!(16)] { ok("maxDepthOfRepoSearch", value); }
        for value in [json!(-1), json!(17), json!(1.5), json!("3")] { bad("maxDepthOfRepoSearch", value); }

        ok("date.format", json!("Relative"));
        for value in [json!("relative"), json!("")] { bad("date.format", value); }

        for value in [json!("Terminal"), json!("iTerm"), json!("/Applications/iTerm.app")] { ok("integrations.terminalApp", value); }
        for value in [json!(""), json!("-x"), json!("a/b"), json!("/usr/bin/xterm"), json!("a\nb"), json!("a".repeat(256))] {
            bad("integrations.terminalApp", value);
        }

        for value in [json!(""), json!("TextEdit")] { ok("integrations.openFileApp", value); }
        bad("integrations.openFileApp", json!("-x"));

        ok("graph.colours", json!(["#abc", "#abcd", "#aabbcc", "#aabbccdd", "rgb(0, 128,255)", "rgba(1,2,3,0.5)"]));
        for value in [
            json!([]),
            json!(vec!["#abc"; 65]),
            json!(["#ab"]),
            json!(["rgb(256,0,0)"]),
            json!(["rgba(1,2,3,1.5)"]),
            json!(["rgb(0,0,0"]),
            json!(["rgba(1,2,3,0.5"]),
            json!(["red"]),
        ] { bad("graph.colours", value); }

        for value in [json!({}), json!({"branch":{"checkout":false}})] { ok("contextMenuActionsVisibility", value); }
        for value in [json!({"foo":{}}), json!({"branch":{"nope":true}}), json!({"branch":{"checkout":1}})] {
            bad("contextMenuActionsVisibility", value);
        }

        ok("customBranchGlobPatterns", json!([{"name":"Feature","glob":"heads/feature/*"}]));
        for value in [
            json!([{"name":"","glob":"x"}]),
            json!([{"name":"a","glob":"-x"}]),
            json!([{"name":"a","glob":"x","extra":true}]),
            json!(vec![json!({"name":"a","glob":"x"}); 65]),
        ] { bad("customBranchGlobPatterns", value); }

        ok("customEmojiShortcodeMappings", json!([{"shortcode":":ok_1+-:","emoji":"👍"}]));
        for value in [
            json!([{"shortcode":"ok","emoji":"x"}]),
            json!([{"shortcode":":a b:","emoji":"x"}]),
            json!([{"shortcode":":ok:","emoji":"x".repeat(33)}]),
            json!(vec![json!({"shortcode":":ok:","emoji":"x"}); 1001]),
        ] { bad("customEmojiShortcodeMappings", value); }

        ok("customPullRequestProviders", json!([{"name":"Gitea","templateUrl":"https://h/$1"}]));
        for value in [
            json!([{"name":"n".repeat(65),"templateUrl":"https://h"}]),
            json!([{"name":"Gitea","templateUrl":"https://h/\n"}]),
        ] { bad("customPullRequestProviders", value); }

        ok("defaultColumnVisibility", json!({"Date":true,"Author":false,"Commit":true}));
        for value in [
            json!({"Date":true,"Author":false}),
            json!({"Date":true,"Author":false,"Commit":true,"X":true}),
            json!({"Date":true,"Author":false,"Commit":1}),
        ] { bad("defaultColumnVisibility", value); }

        for value in [json!("utf8"), json!("ISO-8859-1"), json!("cp1252")] { ok("fileEncoding", value); }
        for value in [json!(""), json!("-x"), json!("a b"), json!("a".repeat(65))] { bad("fileEncoding", value); }

        ok("repository.onLoad.showSpecificBranches", json!(["main","origin/dev"]));
        for value in [json!([""]), json!(["a\tb"]), json!(vec!["main"; 65])] {
            bad("repository.onLoad.showSpecificBranches", value);
        }

        ok("git.extraPath", json!(["/opt/homebrew/bin"]));
        for value in [json!(["bin"]), json!(["/a:b"]), json!(vec!["/usr/bin"; 17]), json!([format!("/{}", "a".repeat(1024))])] {
            bad("git.extraPath", value);
        }

        let issue = UiState { issue_linking_config: Some(IssueLinkingConfig { issue: "x".repeat(1025), url: "https://x".into() }), ..UiState::default() };
        let error = validate_ui_state(&issue).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let url = UiState { issue_linking_config: Some(IssueLinkingConfig { issue: "#1".into(), url: "https://x/\u{7}".into() }), ..UiState::default() };
        let error = validate_ui_state(&url).unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        validate_ui_state(&UiState::default()).unwrap();
    }

    #[test]
    fn values_accept_all_77_keys_and_reject_unknown_or_invalid_both_directions() {
        let mut values = Map::new();
        for def in SETTINGS { values.insert(def.key.to_owned(), (def.default)()); }
        let result = SettingsResult { values: values.clone(), explicit: Vec::new(), ui_state: UiState::default(), warnings: Vec::new() };
        let encoded = serde_json::to_value(&result).unwrap();
        assert_eq!(serde_json::from_value::<SettingsResult>(encoded).unwrap(), result);

        let mut unknown = values.clone();
        unknown.insert("unknown.setting".into(), json!(true));
        let result = SettingsResult { values: unknown.clone(), explicit: Vec::new(), ui_state: UiState::default(), warnings: Vec::new() };
        assert!(serde_json::to_value(&result).is_err());
        let encoded = json!({"values":unknown,"explicit":[],"uiState":UiState::default(),"warnings":[]});
        assert!(serde_json::from_value::<SettingsResult>(encoded).is_err());

        let mut invalid = values;
        invalid.insert("markdown".into(), json!("yes"));
        let result = SettingsResult { values: invalid.clone(), explicit: Vec::new(), ui_state: UiState::default(), warnings: Vec::new() };
        assert!(serde_json::to_value(&result).is_err());
        let encoded = json!({"values":invalid,"explicit":[],"uiState":UiState::default(),"warnings":[]});
        assert!(serde_json::from_value::<SettingsResult>(encoded).is_err());

        let mut bad_colour = Map::new();
        for def in SETTINGS { bad_colour.insert(def.key.to_owned(), (def.default)()); }
        bad_colour.insert("graph.colours".into(), json!(["rgb(1,2,3"]));
        let result = SettingsResult { values: bad_colour.clone(), explicit: Vec::new(), ui_state: UiState::default(), warnings: Vec::new() };
        assert!(serde_json::to_value(&result).is_err());
        let encoded = json!({"values":bad_colour,"explicit":[],"uiState":UiState::default(),"warnings":[]});
        assert!(serde_json::from_value::<SettingsResult>(encoded).is_err());
    }

    #[test]
    fn post_rename_directory_sync_failure_adopts_candidate_and_reports_committed() {
        let t = TestRepo::empty();
        let mut state = SettingsState::open(&t.root).unwrap();
        let mut changes = Map::new();
        changes.insert("markdown".into(), json!(false));
        let ui = UiState { always_accept_checkout_commit: true, ..UiState::default() };
        crate::store::fail_next_directory_sync();
        let error = state.apply(&changes, Some(&ui)).unwrap_err();
        assert_eq!(error.code, ErrorCode::StorageFailed);
        assert!(error.message.contains("设置已替换，但目录同步失败，断电持久性无法确认"), "{error:?}");
        assert_eq!(state.effective().bool("markdown"), false);
        assert_eq!(state.result().explicit, vec!["markdown".to_string()]);
        assert!(state.result().ui_state.always_accept_checkout_commit);
        let file: Value = serde_json::from_slice(&std::fs::read(t.root.join("settings.json")).unwrap()).unwrap();
        assert_eq!(file["settings"]["markdown"], false);
        assert_eq!(file["uiState"]["alwaysAcceptCheckoutCommit"], true);

        // A later partial update builds on the committed candidate.
        let mut changes = Map::new();
        changes.insert("graph.style".into(), json!("angular"));
        state.apply(&changes, None).unwrap();
        assert!(state.result().ui_state.always_accept_checkout_commit);
        let file: Value = serde_json::from_slice(&std::fs::read(t.root.join("settings.json")).unwrap()).unwrap();
        assert_eq!(file["settings"]["markdown"], false);
        assert_eq!(file["settings"]["graph.style"], "angular");
        assert_eq!(file["uiState"]["alwaysAcceptCheckoutCommit"], true);
    }
}