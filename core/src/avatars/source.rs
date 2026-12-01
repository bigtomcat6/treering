#![allow(dead_code)] // SP4 Task 7 building blocks are consumed by Task 8.
use std::ffi::OsString;
use crate::{
    codec::sha256_hex,
    git::{config::parse_config_list, strict_failed, strict_run, Budget, GitExec, Repo, Runner},
    types::AppError,
};

const CONFIG_CAP: usize = 1024 * 1024;
const CONFIG_SECONDS: u64 = 10;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AvatarSource {
    GitHub { owner: String, repo: String },
    GitLab,
    Gravatar,
}

fn authority(rest: &str) -> Option<(&str, &str)> {
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") { return None; }
    if !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') { return None; }
    Some((host, path))
}

fn owner_repo(path: &str) -> Option<(String, String)> {
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() { return None; }
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    let valid = |part: &str| {
        !part.is_empty() && part != "." && part != ".."
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    if !valid(owner) || !valid(repo) { return None; }
    Some((owner.to_owned(), repo.to_owned()))
}

fn source_for(host: &str, path: &str) -> AvatarSource {
    let Some((owner, repo)) = owner_repo(path) else { return AvatarSource::Gravatar };
    if host.eq_ignore_ascii_case("github.com") {
        AvatarSource::GitHub { owner, repo }
    } else if host.eq_ignore_ascii_case("gitlab.com") {
        AvatarSource::GitLab
    } else {
        AvatarSource::Gravatar
    }
}

pub(crate) fn source_from_url(url: &[u8]) -> AvatarSource {
    let Ok(text) = std::str::from_utf8(url) else { return AvatarSource::Gravatar };
    if text.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) { return AvatarSource::Gravatar; }
    if let Some(rest) = text.strip_prefix("https://") {
        return authority(rest).map(|(host, path)| source_for(host, path)).unwrap_or(AvatarSource::Gravatar);
    }
    if let Some(rest) = text.strip_prefix("git@github.com:") {
        return owner_repo(rest).map(|(owner, repo)| AvatarSource::GitHub { owner, repo }).unwrap_or(AvatarSource::Gravatar);
    }
    if let Some(rest) = text.strip_prefix("git@gitlab.com:") {
        return owner_repo(rest).map(|_| AvatarSource::GitLab).unwrap_or(AvatarSource::Gravatar);
    }
    if let Some(rest) = text.strip_prefix("ssh://git@") {
        return authority(rest).map(|(host, path)| source_for(host, path)).unwrap_or(AvatarSource::Gravatar);
    }
    AvatarSource::Gravatar
}

pub(crate) fn repo_source(r: &Runner, g: &GitExec, repo: &Repo, b: &Budget) -> Result<AvatarSource, AppError> {
    let args = [
        OsString::from("config"),
        OsString::from("--local"),
        OsString::from("-z"),
        OsString::from("--get-regexp"),
        OsString::from(r"^remote\..*\.url$"),
    ];
    let out = strict_run(r, g, repo, &args, &[], CONFIG_CAP, CONFIG_SECONDS, b)?;
    if out.status == 1 && out.stdout.is_empty() && out.stderr.is_empty() { return Ok(AvatarSource::Gravatar); }
    if out.status != 0 || !out.stderr.is_empty() { return Err(strict_failed(&out)); }
    let mut remotes: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for entry in parse_config_list(&out.stdout)? {
        if entry.section != b"remote" || entry.name != b"url" { continue; }
        let Some(name) = entry.subsection else { continue };
        if remotes.iter().any(|(seen, _)| *seen == name) { continue; }
        remotes.push((name, entry.value.unwrap_or_default()));
    }
    let chosen = if let Some((_, url)) = remotes.iter().find(|(name, _)| name == b"origin") {
        url
    } else {
        remotes.sort_by(|a, b| a.0.cmp(&b.0));
        match remotes.first() { Some((_, url)) => url, None => return Ok(AvatarSource::Gravatar) }
    };
    Ok(source_from_url(chosen))
}

pub(crate) fn pick_commits(newest_first: &[String]) -> Vec<String> {
    let n = newest_first.len();
    if n < 5 { return newest_first.to_vec(); }
    (0..=4).map(|k| newest_first[(n - 1) * k / 4].clone()).collect()
}

pub(crate) fn normalize_email(email: &str) -> String { email.trim().to_lowercase() }
pub(crate) fn email_key(email: &str) -> String { sha256_hex(normalize_email(email).as_bytes()) }

pub(crate) fn allowed_host(url: &str) -> bool {
    if url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()) { return false; }
    let Some(rest) = url.strip_prefix("https://") else { return false };
    let Some((host, _)) = authority(rest) else { return false };
    matches!(host.to_ascii_lowercase().as_str(),
        "api.github.com" | "avatars.githubusercontent.com" | "gitlab.com" | "secure.gravatar.com")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::{Budget, GitExec, Runner};
    use crate::test_common::TestRepo;
    use crate::types::ObjectFormat;

    fn github(owner: &str, repo: &str) -> AvatarSource {
        AvatarSource::GitHub { owner: owner.into(), repo: repo.into() }
    }

    fn fixture(remotes: &[(&str, &str)]) -> (TestRepo, Runner, GitExec, Repo) {
        let t = TestRepo::new(ObjectFormat::Sha1);
        for (name, url) in remotes {
            t.git(&["remote", "add", name, url]);
        }
        let r = Runner::new();
        let g = GitExec { path: crate::test_common::git_binary(), version: "test".into() };
        let repo = t.repo(&r, &g);
        (t, r, g, repo)
    }

    #[test]
    fn source_rules() {
        for url in [
            "https://github.com/o/r.git",
            "https://github.com/o/r",
            "git@github.com:o/r.git",
            "ssh://git@github.com/o/r",
        ] {
            assert_eq!(source_from_url(url.as_bytes()), github("o", "r"), "{url}");
        }
        for url in [
            "https://gitlab.com/o/r.git",
            "https://gitlab.com/o/r",
            "git@gitlab.com:o/r.git",
            "ssh://git@gitlab.com/o/r",
        ] {
            assert_eq!(source_from_url(url.as_bytes()), AvatarSource::GitLab, "{url}");
        }
        for url in [
            "https://github.com/o/r/extra",
            "https://github.com/o w/r",
            "https://example.com/o/r",
            "https://alice@github.com/o/r",
            "https://github.com/o/r?x",
            "git@github.com:o/r/extra",
        ] {
            assert_eq!(source_from_url(url.as_bytes()), AvatarSource::Gravatar, "{url}");
        }
    }

    #[test]
    fn pick_rules() {
        let all = (0..3).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_commits(&all), all);
        let nine = (0..9).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_commits(&nine), ["0", "2", "4", "6", "8"].map(String::from));
        let six = (0..6).map(|i| i.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_commits(&six), ["0", "1", "2", "3", "5"].map(String::from));
    }

    #[test]
    fn email_key_normalizes() {
        assert_eq!(email_key(" Alice@Example.COM "), email_key("alice@example.com"));
        assert_eq!(normalize_email(" Alice@Example.COM "), "alice@example.com");
        assert_eq!(email_key("alice@example.com"), crate::codec::sha256_hex(b"alice@example.com"));
    }

    #[test]
    fn host_rules() {
        for url in [
            "https://api.github.com/repos/o/r/commits/x",
            "https://avatars.githubusercontent.com/u/1?v=4",
            "https://gitlab.com/api/v4/avatar?email=x",
            "https://secure.gravatar.com/avatar/x",
            "https://API.GITHUB.COM/x",
        ] {
            assert!(allowed_host(url), "{url}");
        }
        for url in [
            "http://secure.gravatar.com/x",
            "https://evil.example/x",
            "https://avatars.githubusercontent.com.evil.example/x",
            "https://api.github.com@evil.example/x",
            "https://alice@api.github.com/x",
            "https://api.github.com:443/x",
            "https://api.github.com./x",
            "api.github.com/x",
            "ftp://api.github.com/x",
            "https:///x",
            "https://api.github.com/x\nInjected: 1",
            "https://api.github.com/x y",
        ] {
            assert!(!allowed_host(url), "{url}");
        }
    }

    #[test]
    fn repo_source_rules() {
        let (_t, r, g, repo) = fixture(&[]);
        assert_eq!(repo_source(&r, &g, &repo, &Budget::rpc()).unwrap(), AvatarSource::Gravatar);

        let (_t, r, g, repo) = fixture(&[
            ("zeta", "https://github.com/z/r.git"),
            ("alpha", "https://gitlab.com/a/r.git"),
        ]);
        assert_eq!(repo_source(&r, &g, &repo, &Budget::rpc()).unwrap(), AvatarSource::GitLab);

        let (_t, r, g, repo) = fixture(&[
            ("alpha", "https://gitlab.com/a/r.git"),
            ("origin", "https://github.com/o/r.git"),
        ]);
        assert_eq!(repo_source(&r, &g, &repo, &Budget::rpc()).unwrap(), github("o", "r"));

        let t = TestRepo::new(ObjectFormat::Sha1);
        t.git(&["remote", "add", "origin", "https://github.com/first/r.git"]);
        t.git(&["config", "--add", "remote.origin.url", "https://gitlab.com/second/r.git"]);
        let r = Runner::new();
        let g = GitExec { path: crate::test_common::git_binary(), version: "test".into() };
        let repo = t.repo(&r, &g);
        assert_eq!(repo_source(&r, &g, &repo, &Budget::rpc()).unwrap(), github("first", "r"));
    }
}
