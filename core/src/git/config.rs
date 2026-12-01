//! Repository configuration reads. Strict reads only: no config helper runs
//! and only explicitly supplied global files are consulted.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

use crate::types::{
    AppError, BranchConfig, ErrorCode, RemoteConfig, RepoConfig, ScopedValue, UserConfig, Warning,
};

use super::{process::error, strict_failed, strict_run, Budget, GitExec, Repo, Runner};

const CONFIG_CAP: usize = 1024 * 1024;
const CONFIG_SECONDS: u64 = 10;
const MAX_REMOTES: usize = 1000;
const MAX_BRANCHES: usize = 5000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigEntry {
    pub section: Vec<u8>,
    pub subsection: Option<Vec<u8>>,
    pub name: Vec<u8>,
    pub value: Option<Vec<u8>>,
}

fn malformed(message: &str) -> AppError { error(ErrorCode::ParseError, message) }

/// Parses `git config --list -z` output. A record is NUL terminated; the first
/// LF separates the key from the value, and a record without LF has no value.
/// Section and variable names are matched case-insensitively, while the
/// subsection keeps its original bytes.
pub fn parse_config_list(bytes: &[u8]) -> Result<Vec<ConfigEntry>, AppError> {
    if bytes.is_empty() { return Ok(Vec::new()); }
    let body = bytes.strip_suffix(b"\0").ok_or_else(|| malformed("Missing config NUL terminator"))?;
    let mut entries = Vec::new();
    for record in body.split(|b| *b == 0) {
        if record.is_empty() { return Err(malformed("Empty config record")); }
        let (key, value) = match record.iter().position(|b| *b == b'\n') {
            Some(index) => (&record[..index], Some(record[index + 1..].to_vec())),
            None => (record, None),
        };
        let first = key.iter().position(|b| *b == b'.').ok_or_else(|| malformed("Config key has no section"))?;
        let last = key.iter().rposition(|b| *b == b'.').unwrap();
        if first == 0 { return Err(malformed("Config key has an empty section")); }
        if last + 1 == key.len() { return Err(malformed("Config key has an empty name")); }
        let section = key[..first].to_ascii_lowercase();
        let subsection = if last == first { None } else { Some(key[first + 1..last].to_vec()) };
        let name = key[last + 1..].to_ascii_lowercase();
        entries.push(ConfigEntry { section, subsection, name, value });
    }
    Ok(entries)
}

fn list_file(r: &Runner, g: &GitExec, repo: &Repo, args: &[OsString], b: &Budget) -> Result<Vec<ConfigEntry>, AppError> {
    let output = strict_run(r, g, repo, args, &[], CONFIG_CAP, CONFIG_SECONDS, b)?;
    if output.status != 0 || !output.stderr.is_empty() { return Err(strict_failed(&output)); }
    parse_config_list(&output.stdout)
}

fn local_entries(r: &Runner, g: &GitExec, repo: &Repo, b: &Budget) -> Result<Vec<ConfigEntry>, AppError> {
    list_file(r, g, repo, &[
        OsString::from("config"),
        OsString::from("--local"),
        OsString::from("--includes"),
        OsString::from("--list"),
        OsString::from("-z"),
    ], b)
}

fn global_entries(r: &Runner, g: &GitExec, repo: &Repo, path: &Path, b: &Budget) -> Result<Vec<ConfigEntry>, AppError> {
    list_file(r, g, repo, &[
        OsString::from("config"),
        OsString::from("--file"),
        path.as_os_str().to_owned(),
        OsString::from("--includes"),
        OsString::from("--list"),
        OsString::from("-z"),
    ], b)
}

fn text(bytes: &[u8], encoding: &mut bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(value) => value.to_owned(),
        Err(_) => {
            *encoding = true;
            String::from_utf8_lossy(bytes).into_owned()
        }
    }
}

fn value(entry: &ConfigEntry, encoding: &mut bool) -> Option<String> {
    entry.value.as_deref().map(|bytes| text(bytes, encoding))
}

fn scoped(entries: &[ConfigEntry], section: &[u8], name: &[u8], encoding: &mut bool) -> Option<String> {
    entries.iter().rev()
        .find(|entry| entry.section == section && entry.subsection.is_none() && entry.name == name)
        .and_then(|entry| value(entry, encoding))
}

fn merged(global: &[ConfigEntry], local: &[ConfigEntry], section: &[u8], name: &[u8], encoding: &mut bool) -> Option<String> {
    if let Some(entry) = local.iter().rev()
        .find(|entry| entry.section == section && entry.subsection.is_none() && entry.name == name)
    {
        return value(entry, encoding);
    }
    scoped(global, section, name, encoding)
}

fn local_names(entries: &[ConfigEntry], section: &[u8], names: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut result: Vec<Vec<u8>> = Vec::new();
    for entry in entries {
        let Some(subsection) = &entry.subsection else { continue };
        if entry.section == section && names.iter().any(|name| entry.name == *name)
            && !result.iter().any(|seen| seen == subsection)
        {
            result.push(subsection.clone());
        }
    }
    result
}

fn first_value(entries: &[ConfigEntry], section: &[u8], subsection: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    entries.iter()
        .find(|entry| entry.section == section && entry.subsection.as_deref() == Some(subsection) && entry.name == name)
        .and_then(|entry| entry.value.clone())
}

fn last_value(entries: &[ConfigEntry], section: &[u8], subsection: &[u8], name: &[u8]) -> Option<Vec<u8>> {
    entries.iter().rev()
        .find(|entry| entry.section == section && entry.subsection.as_deref() == Some(subsection) && entry.name == name)
        .and_then(|entry| entry.value.clone())
}

/// Reads the repository's local configuration plus the explicitly supplied
/// global files (in increasing precedence). Only local remotes and branches are
/// reported. Each file output is capped at 1 MiB; item counts are bounded.
pub fn read_repo_config(
    r: &Runner,
    g: &GitExec,
    repo: &Repo,
    global: &[PathBuf],
    b: &Budget,
) -> Result<RepoConfig, AppError> {
    let local = local_entries(r, g, repo, b)?;
    let mut globals = Vec::new();
    for path in global {
        match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => globals.extend(global_entries(r, g, repo, path, b)?),
            Ok(_) => return Err(error(ErrorCode::GitFailed, "全局 Git 配置路径不是文件")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(error(ErrorCode::RepoUnavailable, &format!("无法读取全局 Git 配置：{e}"))),
        }
    }

    let mut encoding = false;
    let remote_names = local_names(&local, b"remote", &[b"url", b"fetch"]);
    if remote_names.len() > MAX_REMOTES {
        return Err(error(ErrorCode::OutputLimit, "远程数量超过上限"));
    }
    let mut remotes = Vec::with_capacity(remote_names.len());
    for name in &remote_names {
        let url = first_value(&local, b"remote", name, b"url").map(|bytes| text(&bytes, &mut encoding));
        let push_url = first_value(&local, b"remote", name, b"pushurl").map(|bytes| text(&bytes, &mut encoding));
        remotes.push(RemoteConfig { name: text(name, &mut encoding), revision: None, url, push_url });
    }

    let branch_names = local_names(&local, b"branch", &[b"remote", b"pushremote"]);
    if branch_names.len() > MAX_BRANCHES {
        return Err(error(ErrorCode::OutputLimit, "分支数量超过上限"));
    }
    let mut branches = Vec::with_capacity(branch_names.len());
    for name in &branch_names {
        let remote = last_value(&local, b"branch", name, b"remote").map(|bytes| text(&bytes, &mut encoding));
        let push_remote = last_value(&local, b"branch", name, b"pushremote").map(|bytes| text(&bytes, &mut encoding));
        branches.push(BranchConfig { name: text(name, &mut encoding), remote, push_remote });
    }

    let push_default = merged(&globals, &local, b"remote", b"pushdefault", &mut encoding);
    let diff_tool = merged(&globals, &local, b"diff", b"tool", &mut encoding);
    let gui_diff_tool = merged(&globals, &local, b"diff", b"guitool", &mut encoding);
    let user = UserConfig {
        name: ScopedValue {
            local: scoped(&local, b"user", b"name", &mut encoding),
            global: scoped(&globals, b"user", b"name", &mut encoding),
        },
        email: ScopedValue {
            local: scoped(&local, b"user", b"email", &mut encoding),
            global: scoped(&globals, b"user", b"email", &mut encoding),
        },
    };

    let mut warnings = Vec::new();
    if encoding {
        warnings.push(Warning { code: "configEncoding".into(), message: "配置包含非 UTF-8 字节，已以替换字符显示".into() });
    }
    Ok(RepoConfig { remotes, branches, push_default, user, diff_tool, gui_diff_tool, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_config_list_rules() {
        let entries = parse_config_list(
            b"REMOTE.Origin.URL\nx\0core.bare\0branch.a.b.Remote\norigin\0core.note\nline one\nline two\0",
        ).unwrap();
        assert_eq!(entries[0], ConfigEntry {
            section: b"remote".to_vec(), subsection: Some(b"Origin".to_vec()),
            name: b"url".to_vec(), value: Some(b"x".to_vec()),
        });
        assert_eq!(entries[1], ConfigEntry {
            section: b"core".to_vec(), subsection: None,
            name: b"bare".to_vec(), value: None,
        });
        assert_eq!(entries[2], ConfigEntry {
            section: b"branch".to_vec(), subsection: Some(b"a.b".to_vec()),
            name: b"remote".to_vec(), value: Some(b"origin".to_vec()),
        });
        assert_eq!(entries[3].value, Some(b"line one\nline two".to_vec()));
        assert!(parse_config_list(b"").unwrap().is_empty());
        for malformed in [b"bare\0".as_slice(), b".section.name\0", b"section.\0", b"section.name".as_slice()] {
            assert_eq!(parse_config_list(malformed).unwrap_err().code, ErrorCode::ParseError);
        }
    }
}
