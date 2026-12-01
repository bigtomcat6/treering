//! Repository configuration file `<root>/.vscode/vscode-git-graph.json`:
//! bounded, symlink-refusing reads and atomic, symlink-replacing exports.
use crate::{
    session::error,
    sys::O_NOFOLLOW,
    types::{AppError, ErrorCode, FileViewType, IssueLinkingConfig, Override, PendingImport, PullRequestConfig, RepoCommitOrdering, RepoState, Warning, MAX_SAFE_INTEGER},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

const DIR: &str = ".vscode";
const FILE: &str = "vscode-git-graph.json";
const FILE_MAX: usize = 256 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) enum FileRead {
    Missing,
    Ignored(Warning),
    Found(Value),
}

fn ignored() -> Warning {
    Warning { code: "repoConfigFileIgnored".into(), message: "仓库配置文件已忽略。".into() }
}

fn invalid(message: &str) -> AppError { error(ErrorCode::InvalidFile, message) }

fn changed() -> AppError { error(ErrorCode::RepositoryChanged, "仓库路径已变化，请重新选择") }

fn plain_file(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_file() && !metadata.file_type().is_symlink()
}

fn real_dir(metadata: &fs::Metadata) -> bool {
    metadata.is_dir() && !metadata.file_type().is_symlink()
}

fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().filter(real_dir).map(|metadata| (metadata.dev(), metadata.ino()))
}

/// Identity of the repository root at binding time. The service captures it
/// before `revalidate_repo`; both reads and writes re-check it so a swapped
/// root can never receive an export or supply import bytes.
pub(crate) fn root_identity(root: &Path) -> Option<(u64, u64)> { directory_identity(root) }

fn same_identity(root: &Path, expected: Option<(u64, u64)>) -> bool {
    expected.is_none_or(|identity| directory_identity(root) == Some(identity))
}

/// Reads the repository configuration file without following `.vscode` or the
/// file itself. Anything that is not a bounded regular file is ignored rather
/// than reported as importable.
#[allow(dead_code)] // plan interface; the service uses the identity-checked variant
pub(crate) fn read_config_file(root: &Path) -> FileRead {
    read_config_file_checked(root, None)
}

pub(crate) fn read_config_file_checked(root: &Path, identity: Option<(u64, u64)>) -> FileRead {
    if !same_identity(root, identity) {
        return FileRead::Ignored(ignored());
    }
    let dir = root.join(DIR);
    let dir_metadata = match fs::symlink_metadata(&dir) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileRead::Missing,
        Err(_) => return FileRead::Ignored(ignored()),
    };
    if !real_dir(&dir_metadata) {
        return FileRead::Ignored(ignored());
    }
    let path = dir.join(FILE);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileRead::Missing,
        Err(_) => return FileRead::Ignored(ignored()),
    };
    if !plain_file(&metadata) || metadata.len() > FILE_MAX as u64 {
        return FileRead::Ignored(ignored());
    }
    let file = match OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(&path) {
        Ok(file) => file,
        Err(_) => return FileRead::Ignored(ignored()),
    };
    // The open fd is the authority: `O_NOFOLLOW` rejects a swapped-in symlink
    // and the post-open metadata must still describe a bounded regular file.
    let opened = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => return FileRead::Ignored(ignored()),
    };
    if !plain_file(&opened) || opened.len() > FILE_MAX as u64 {
        return FileRead::Ignored(ignored());
    }
    // `.vscode` and the root must still be the directories that were checked
    // before opening the file.
    if fs::symlink_metadata(&dir).map(|now| (now.dev(), now.ino())).ok() != Some((dir_metadata.dev(), dir_metadata.ino()))
        || !same_identity(root, identity) {
        return FileRead::Ignored(ignored());
    }
    let mut bytes = Vec::new();
    if file.take(FILE_MAX as u64 + 1).read_to_end(&mut bytes).is_err() || bytes.len() > FILE_MAX {
        return FileRead::Ignored(ignored());
    }
    // Reading is side-effect free, but a directory swapped after the read must
    // still discard the bytes instead of offering them for import.
    if fs::symlink_metadata(&dir).map(|now| (now.dev(), now.ino())).ok() != Some((dir_metadata.dev(), dir_metadata.ino()))
        || !same_identity(root, identity) {
        return FileRead::Ignored(ignored());
    }
    // Malformed JSON is treated as an empty value by the caller: no import.
    FileRead::Found(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

fn exported_at(value: &Value) -> Option<u64> {
    let number = value.as_object()?.get("exportedAt")?.as_u64()?;
    (number > 0 && number <= MAX_SAFE_INTEGER as u64).then_some(number)
}

pub(crate) fn file_exported_at(value: &Value) -> Option<u64> { exported_at(value) }

fn clean(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.len()) && !value.bytes().any(|b| b.is_ascii_control())
}

fn strings(value: &Value, max_items: usize) -> Option<Vec<String>> {
    let items = value.as_array()?;
    if items.len() > max_items { return None; }
    items.iter().map(|item| item.as_str().filter(|s| clean(s, 1, 255)).map(str::to_owned)).collect()
}

fn tri_override(value: &Value) -> Option<Override> {
    match value.as_bool()? {
        true => Some(Override::Enabled),
        false => Some(Override::Disabled),
    }
}

fn issue_config(value: &Value) -> Option<Option<IssueLinkingConfig>> {
    if value.is_null() { return Some(None); }
    serde_json::from_value::<IssueLinkingConfig>(value.clone()).ok().map(Some)
}

fn pull_config(value: &Value) -> Option<Option<PullRequestConfig>> {
    if value.is_null() { return Some(None); }
    serde_json::from_value::<PullRequestConfig>(value.clone()).ok().map(Some)
}

/// Applies the fields present in the file in the order spec 3 lists them
/// (alphabetical), which the plan requires ("字段顺序与规则见 spec 第 3 节"),
/// so the first invalid field is deterministic. Unknown fields are ignored and
/// absent fields keep their current value.
pub(crate) fn apply_fields(state: &RepoState, value: &Value) -> Result<RepoState, String> {
    let Some(object) = value.as_object() else { return Ok(state.clone()) };
    let mut next = state.clone();
    if let Some(item) = object.get("commitOrdering") {
        next.commit_ordering = match item.as_str() {
            Some("date") => RepoCommitOrdering::Date,
            Some("author-date") => RepoCommitOrdering::AuthorDate,
            Some("topo") => RepoCommitOrdering::Topo,
            _ => return Err("commitOrdering".into()),
        };
    }
    if let Some(item) = object.get("fileViewType") {
        next.file_view_type = match item.as_str() {
            Some("tree") => FileViewType::Tree,
            Some("list") => FileViewType::List,
            _ => return Err("fileViewType".into()),
        };
    }
    if let Some(item) = object.get("hideRemotes") {
        next.hide_remotes = strings(item, 64).ok_or("hideRemotes")?;
    }
    if let Some(item) = object.get("includeCommitsMentionedByReflogs") {
        next.include_commits_mentioned_by_reflogs = tri_override(item).ok_or("includeCommitsMentionedByReflogs")?;
    }
    if let Some(item) = object.get("issueLinkingConfig") {
        next.issue_linking_config = issue_config(item).ok_or("issueLinkingConfig")?;
    }
    if let Some(item) = object.get("name") {
        next.name = if item.is_null() {
            None
        } else {
            let name = item.as_str().ok_or("name")?;
            if name.is_empty() {
                None
            } else if clean(name, 1, 255) {
                Some(name.to_owned())
            } else {
                return Err("name".into());
            }
        };
    }
    if let Some(item) = object.get("onlyFollowFirstParent") {
        next.only_follow_first_parent = tri_override(item).ok_or("onlyFollowFirstParent")?;
    }
    if let Some(item) = object.get("onRepoLoadShowCheckedOutBranch") {
        next.on_repo_load_show_checked_out_branch = tri_override(item).ok_or("onRepoLoadShowCheckedOutBranch")?;
    }
    if let Some(item) = object.get("onRepoLoadShowSpecificBranches") {
        next.on_repo_load_show_specific_branches =
            if item.is_null() { None } else { Some(strings(item, 64).ok_or("onRepoLoadShowSpecificBranches")?) };
    }
    if let Some(item) = object.get("pullRequestConfig") {
        next.pull_request_config = pull_config(item).ok_or("pullRequestConfig")?;
    }
    if let Some(item) = object.get("showRemoteBranches") {
        next.show_remote_branches = tri_override(item).ok_or("showRemoteBranches")?;
    }
    if let Some(item) = object.get("showStashes") {
        next.show_stashes = tri_override(item).ok_or("showStashes")?;
    }
    if let Some(item) = object.get("showTags") {
        next.show_tags = tri_override(item).ok_or("showTags")?;
    }
    // Imports are saves: canonicalize the host root exactly like the IPC update.
    Ok(crate::repo_state::normalize(next))
}

pub(crate) fn pending_import(value: &Value, last_import_at: u64) -> Option<PendingImport> {
    let exported_at = exported_at(value)?;
    if exported_at <= last_import_at {
        return None;
    }
    let invalid_field = match apply_fields(&RepoState::default(), value) {
        Ok(_) => None,
        Err(field) => Some(field),
    };
    Some(PendingImport { exported_at, invalid_field })
}

/// Serializes only the non-default fields, with four-space indentation, sorted
/// keys and exactly one trailing newline. `view` never leaves the backend.
pub(crate) fn export_bytes(state: &RepoState, exported_at: u64) -> Vec<u8> {
    let mut value = match serde_json::to_value(state) {
        Ok(value) => value,
        Err(_) => return Vec::new(),
    };
    let Some(map) = value.as_object_mut() else { return Vec::new() };
    map.remove("view");
    if state.name.is_none() { map.remove("name"); }
    if state.commit_ordering == RepoCommitOrdering::Default {
        map.remove("commitOrdering");
    } else if state.commit_ordering == RepoCommitOrdering::AuthorDate {
        map.insert("commitOrdering".into(), Value::String("author-date".into()));
    }
    if state.file_view_type == FileViewType::Default { map.remove("fileViewType"); }
    if state.hide_remotes.is_empty() { map.remove("hideRemotes"); }
    for (key, over) in [
        ("includeCommitsMentionedByReflogs", state.include_commits_mentioned_by_reflogs),
        ("onlyFollowFirstParent", state.only_follow_first_parent),
        ("onRepoLoadShowCheckedOutBranch", state.on_repo_load_show_checked_out_branch),
        ("showRemoteBranches", state.show_remote_branches),
        ("showStashes", state.show_stashes),
        ("showTags", state.show_tags),
    ] {
        match over {
            Override::Default => { map.remove(key); }
            Override::Enabled => { map.insert(key.into(), Value::Bool(true)); }
            Override::Disabled => { map.insert(key.into(), Value::Bool(false)); }
        }
    }
    if state.on_repo_load_show_specific_branches.is_none() { map.remove("onRepoLoadShowSpecificBranches"); }
    if state.issue_linking_config.is_none() { map.remove("issueLinkingConfig"); }
    if state.pull_request_config.is_none() { map.remove("pullRequestConfig"); }
    map.insert("exportedAt".into(), Value::from(exported_at));
    // `serde_json` uses either a sorted map or `IndexMap` depending on the
    // unified feature set of the workspace. The legacy file format is sorted
    // at every level; `sort_all_objects` sorts an `IndexMap` and is a no-op
    // for the sorted map, so the result does not depend on feature selection.
    value.sort_all_objects();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut bytes = Vec::new();
    let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, formatter);
    if value.serialize(&mut serializer).is_err() { return Vec::new(); }
    bytes.push(b'\n');
    bytes
}

fn ensure_dir(dir: &Path) -> Result<(bool, (u64, u64)), AppError> {
    for _ in 0..4 {
        match fs::symlink_metadata(dir) {
            Ok(metadata) => {
                if !real_dir(&metadata) {
                    return Err(invalid(".vscode 不是真实目录，已拒绝写入。"));
                }
                return Ok((false, (metadata.dev(), metadata.ino())));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match DirBuilder::new().mode(0o755).create(dir) {
                    // `mode` is filtered by the process umask; pin the exact mode.
                    Ok(()) => {
                        fs::set_permissions(dir, fs::Permissions::from_mode(0o755))
                            .map_err(|_| invalid(".vscode 目录无法创建。"))?;
                        let metadata = fs::symlink_metadata(dir).map_err(|_| invalid(".vscode 目录不可用。"))?;
                        return Ok((true, (metadata.dev(), metadata.ino())));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(invalid(".vscode 目录无法创建。")),
                }
            }
            Err(_) => return Err(invalid(".vscode 目录不可用。")),
        }
    }
    Err(invalid(".vscode 目录不可用。"))
}

/// Writes the file atomically: a `O_CREAT | O_EXCL | O_NOFOLLOW` temporary in
/// `.vscode`, `sync_all`, then `rename` over the target name. A target symlink
/// is replaced as a directory entry, never followed.
#[allow(dead_code)] // plan interface; the service uses the identity-checked variant
pub(crate) fn write_config_file(root: &Path, bytes: &[u8]) -> Result<PathBuf, AppError> {
    write_config_file_checked(root, bytes, None)
}

pub(crate) fn write_config_file_checked(root: &Path, bytes: &[u8], identity: Option<(u64, u64)>) -> Result<PathBuf, AppError> {
    if !same_identity(root, identity) { return Err(changed()); }
    let dir = root.join(DIR);
    let (created_dir, dir_identity) = ensure_dir(&dir)?;
    // Only delete entries this call created and only while the directory is
    // still the verified one: a swapped root must never lose a path in its
    // replacement directory.
    let cleanup = |path: &Path| {
        if directory_identity(&dir) == Some(dir_identity) { let _ = fs::remove_file(path); }
    };
    // Re-check after creating `.vscode` so a root swapped meanwhile is not
    // written to. The temporary file lives inside the verified directory.
    if !same_identity(root, identity) {
        if created_dir && directory_identity(&dir) == Some(dir_identity) { let _ = fs::remove_dir(&dir); }
        return Err(changed());
    }
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!(".{FILE}.tmp-{}-{sequence}", std::process::id()));
    let mut file = match OpenOptions::new().write(true).create_new(true).mode(0o644).custom_flags(O_NOFOLLOW).open(&temp) {
        Ok(file) => file,
        Err(_) => return Err(invalid("仓库配置文件无法写入。")),
    };
    if file.write_all(bytes).and_then(|_| file.sync_all()).is_err() {
        cleanup(&temp);
        return Err(invalid("仓库配置文件无法写入。"));
    }
    drop(file);
    // Detect a swapped root or a swapped `.vscode` immediately before replacing
    // the target entry: `rename` acts on the directory we verified, never on a
    // link that appeared in its place.
    let dir_now = fs::symlink_metadata(&dir).ok().filter(real_dir).map(|metadata| (metadata.dev(), metadata.ino()));
    if !same_identity(root, identity) || dir_now != Some(dir_identity) {
        cleanup(&temp);
        return Err(changed());
    }
    let target = dir.join(FILE);
    if fs::rename(&temp, &target).is_err() {
        cleanup(&temp);
        return Err(invalid("仓库配置文件无法替换。"));
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::{apply_fields, export_bytes};
    use crate::types::*;

    fn github_config() -> PullRequestConfig {
        PullRequestConfig {
            provider: PullRequestProvider::Github,
            custom: None,
            host_root_url: "https://h".into(),
            source_remote: "origin".into(),
            source_owner: "so".into(),
            source_repo: "sr".into(),
            dest_remote: None,
            dest_owner: "do".into(),
            dest_repo: "dr".into(),
            dest_project_id: String::new(),
            dest_branch: "main".into(),
        }
    }

    #[test]
    fn export_shape() {
        assert_eq!(export_bytes(&RepoState::default(), 5), b"{\n    \"exportedAt\": 5\n}\n".to_vec());

        let mut state = RepoState::default();
        state.name = Some("Fixture".into());
        state.commit_ordering = RepoCommitOrdering::AuthorDate;
        state.file_view_type = FileViewType::List;
        state.hide_remotes = vec!["x".into()];
        state.include_commits_mentioned_by_reflogs = Override::Enabled;
        state.only_follow_first_parent = Override::Disabled;
        state.on_repo_load_show_checked_out_branch = Override::Enabled;
        state.on_repo_load_show_specific_branches = Some(vec!["main".into()]);
        state.show_remote_branches = Override::Disabled;
        state.show_stashes = Override::Enabled;
        state.show_tags = Override::Disabled;
        state.issue_linking_config = Some(IssueLinkingConfig { issue: "#1".into(), url: "https://i".into() });
        state.pull_request_config = Some(github_config());
        let bytes = export_bytes(&state, 7);
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("\"commitOrdering\": \"author-date\""), "{text}");
        assert!(text.contains("\"fileViewType\": \"list\""), "{text}");
        assert!(text.contains("\"name\": \"Fixture\""), "{text}");
        assert!(text.contains("\"hideRemotes\""), "{text}");
        assert!(text.contains("\"onlyFollowFirstParent\": false"), "{text}");
        assert!(text.contains("\"includeCommitsMentionedByReflogs\": true"), "{text}");
        assert!(text.contains("\"onRepoLoadShowCheckedOutBranch\": true"), "{text}");
        assert!(text.contains("\"onRepoLoadShowSpecificBranches\""), "{text}");
        assert!(text.contains("\"showRemoteBranches\": false"), "{text}");
        assert!(text.contains("\"showStashes\": true"), "{text}");
        assert!(text.contains("\"pullRequestConfig\""), "{text}");
        assert!(text.contains("\"issueLinkingConfig\""), "{text}");
        assert!(text.contains("\"custom\": null"), "{text}");
        assert!(text.contains("\"showTags\": false"), "{text}");
        assert!(!text.contains("\"view\""), "{text}");
        assert!(text.ends_with("}\n") && !text.ends_with("}\n\n"), "{text}");
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let keys: Vec<&String> = value.as_object().unwrap().keys().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "keys must be in alphabetical order: {text}");
        let pull: Vec<&String> = value["pullRequestConfig"].as_object().unwrap().keys().collect();
        let mut pull_sorted = pull.clone();
        pull_sorted.sort();
        assert_eq!(pull, pull_sorted, "nested keys must be in alphabetical order: {text}");
        assert!(text.contains("\n    \"commitOrdering\""), "top-level keys use four spaces: {text}");
        for line in text.lines() {
            let indent = line.len() - line.trim_start().len();
            if !line.trim_start().starts_with('}') && !line.trim_start().starts_with(']') {
                assert_eq!(indent % 4, 0, "four-space indentation steps: {text}");
            }
            assert!(!line.contains('\t'), "tabs must not be used: {text}");
        }

        for (ordering, expected) in [(RepoCommitOrdering::Date, "date"), (RepoCommitOrdering::Topo, "topo")] {
            let mut state = RepoState::default();
            state.commit_ordering = ordering;
            state.file_view_type = FileViewType::List;
            let text = String::from_utf8(export_bytes(&state, 9)).unwrap();
            assert!(text.contains(&format!("\"commitOrdering\": \"{expected}\"")), "{text}");
            assert!(text.contains("\"fileViewType\": \"list\""), "{text}");
        }
    }

    #[test]
    fn apply_field_rules() {
        let base = RepoState::default();
        let applied = apply_fields(&base, &serde_json::json!({"showTags": true})).unwrap();
        assert_eq!(applied.show_tags, Override::Enabled);
        assert_eq!(applied.name, None);
        assert_eq!(applied.show_stashes, Override::Default);

        let mut named = RepoState::default();
        named.name = Some("Mine".into());
        assert_eq!(apply_fields(&named, &serde_json::json!({"name": ""})).unwrap().name, None);
        assert_eq!(
            apply_fields(&named, &serde_json::json!({"commitOrdering": "author-date"})).unwrap().commit_ordering,
            RepoCommitOrdering::AuthorDate,
        );
        assert_eq!(
            apply_fields(&base, &serde_json::json!({"onlyFollowFirstParent": "yes"})).unwrap_err(),
            "onlyFollowFirstParent",
        );
        assert_eq!(apply_fields(&base, &serde_json::json!({"hideRemotes": "no"})).unwrap_err(), "hideRemotes");
        assert_eq!(apply_fields(&base, &serde_json::json!({"name": 5})).unwrap_err(), "name");
        let unchanged = apply_fields(&named, &serde_json::json!({"unknown": 1})).unwrap();
        assert_eq!(unchanged, named);
    }
}
