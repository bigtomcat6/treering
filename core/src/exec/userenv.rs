use std::{ffi::{OsStr,OsString},os::unix::ffi::{OsStrExt,OsStringExt},path::{Path,PathBuf},process::Command};

/// Environment for write operations. Only whitelisted inherited variables
/// survive; everything else is either a fixed value or absent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UserEnv { vars: Vec<(OsString, OsString)> }

const WHITELIST: &[&str] = &["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "XDG_CONFIG_HOME", "SSH_AUTH_SOCK", "__CF_USER_TEXT_ENCODING"];
const FIXED: &[(&str, &str)] = &[("LC_ALL", "C"), ("GIT_TERMINAL_PROMPT", "0"), ("GIT_EDITOR", ":"), ("GIT_SEQUENCE_EDITOR", ":"), ("GIT_MERGE_AUTOEDIT", "no")];
const PATH_HEAD: &[&str] = &["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"];
const PATH_TAIL: &[&str] = &["/usr/bin", "/bin", "/usr/sbin", "/sbin"];

fn fixed_vars() -> impl Iterator<Item = (OsString, OsString)> {
    FIXED.iter().map(|(k, v)| (OsString::from(*k), OsString::from(*v)))
}

/// Joins entries with `:` (macOS separator) after dropping empty and duplicate ones.
fn path_value<I: IntoIterator<Item = OsString>>(entries: I) -> OsString {
    let mut out = OsString::new();
    let mut seen: Vec<Vec<u8>> = Vec::new();
    for entry in entries {
        let bytes = entry.as_bytes();
        if bytes.is_empty() || seen.iter().any(|s| s == bytes) { continue; }
        if !out.is_empty() { out.push(":"); }
        out.push(&entry);
        seen.push(bytes.to_vec());
    }
    out
}

fn inherited_path(inherited: &[(OsString, OsString)]) -> Option<&OsStr> {
    inherited.iter().find(|(k, _)| k == "PATH").map(|(_, v)| v.as_os_str())
}

impl UserEnv {
    /// Production environment: whitelisted process variables plus `extra_path`
    /// ahead of the built-in search path. Never loads a shell profile.
    pub fn from_process(extra_path: &[PathBuf]) -> Self { Self::from_vars(std::env::vars_os(), extra_path) }

    pub(crate) fn from_vars(source: impl IntoIterator<Item = (OsString, OsString)>, extra_path: &[PathBuf]) -> Self {
        let mut inherited: Vec<(OsString, OsString)> = Vec::new();
        for (name, value) in source {
            if !inherited.iter().any(|(seen, _)| *seen == name) { inherited.push((name, value)); }
        }
        let mut vars = Vec::new();
        for (name, value) in &inherited {
            if value.is_empty() || name.as_bytes() == b"PATH" { continue; }
            if name.as_bytes().starts_with(b"GIT_") { continue; }
            if WHITELIST.iter().any(|allowed| name.as_bytes() == allowed.as_bytes()) { vars.push((name.clone(), value.clone())); }
        }
        let mut path: Vec<OsString> = extra_path.iter().filter(|p| !p.as_os_str().is_empty() && p.is_absolute()).map(|p| p.as_os_str().to_owned()).collect();
        path.extend(PATH_HEAD.iter().map(OsString::from));
        if let Some(inherited) = inherited_path(&inherited) {
            path.extend(inherited.as_bytes().split(|b| *b == b':').filter(|item| !item.is_empty()).filter(|item| item.first() == Some(&b'/')).map(|item| OsString::from_vec(item.to_vec())));
        }
        path.extend(PATH_TAIL.iter().map(OsString::from));
        vars.push((OsString::from("PATH"), path_value(path)));
        vars.extend(fixed_vars());
        Self { vars }
    }

    /// Exactly the supplied variables: no whitelist filtering, no fixed values.
    pub fn exact(vars: Vec<(OsString, OsString)>) -> Self { Self { vars } }

    /// Fully isolated fixture environment: only the fixture home, the fixture
    /// Git directory, and one explicit global config file are visible.
    pub fn for_test(home: &Path, global_config: &Path, git: &Path) -> Self {
        let mut vars = vec![(OsString::from("HOME"), home.as_os_str().to_owned())];
        let mut path: Vec<OsString> = git.parent().map(|p| p.as_os_str().to_owned()).into_iter().collect();
        path.extend(PATH_TAIL.iter().map(OsString::from));
        vars.push((OsString::from("PATH"), path_value(path)));
        vars.push((OsString::from("GIT_CONFIG_GLOBAL"), global_config.as_os_str().to_owned()));
        vars.push((OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")));
        vars.extend(fixed_vars());
        Self { vars }
    }

    /// Returns a copy with the one-shot askpass variables of `grant` added.
    /// Existing values are replaced in place so the base environment keeps its
    /// shape and `GIT_TERMINAL_PROMPT=0` remains fixed.
    pub fn with_askpass(&self, grant: &crate::askpass::AskpassGrant) -> UserEnv {
        let mut vars = self.vars.clone();
        for (name, value) in grant.env() {
            match vars.iter().position(|(seen, _)| seen == name) {
                Some(index) => vars[index] = (name.clone(), value.clone()),
                None => vars.push((name.clone(), value.clone())),
            }
        }
        Self { vars }
    }

    /// Returns a copy with one environment variable replaced or appended.
    /// Existing values keep their position so the base environment keeps its
    /// shape for every other consumer.
    pub(crate) fn with_var(&self, name: &str, value: &str) -> UserEnv {
        let mut vars = self.vars.clone();
        match vars.iter().position(|(seen, _)| seen == name) {
            Some(index) => vars[index] = (OsString::from(name), OsString::from(value)),
            None => vars.push((OsString::from(name), OsString::from(value))),
        }
        Self { vars }
    }

    pub fn vars(&self) -> &[(OsString, OsString)] { &self.vars }

    pub fn var(&self, name: &str) -> Option<&OsStr> { self.vars.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_os_str()) }

    /// Files that may hold the user's global config, in increasing precedence.
    /// Values come only from this struct so a test environment never leaks the
    /// developer's real Git configuration.
    pub fn global_config_files(&self) -> Vec<PathBuf> {
        if let Some(global) = self.var("GIT_CONFIG_GLOBAL") { return vec![PathBuf::from(global)]; }
        let mut files = Vec::new();
        let base = match self.var("XDG_CONFIG_HOME") { Some(xdg) if !xdg.is_empty() => PathBuf::from(xdg), _ => match self.var("HOME") { Some(home) if !home.is_empty() => PathBuf::from(home).join(".config"), _ => return files } };
        files.push(base.join("git").join("config"));
        if let Some(home) = self.var("HOME") { if !home.is_empty() { files.push(PathBuf::from(home).join(".gitconfig")); } }
        files
    }

    pub fn apply(&self, cmd: &mut Command) {
        cmd.env_clear();
        for (name, value) in &self.vars { cmd.env(name, value); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn kv(name:&str,value:impl AsRef<OsStr>)->(OsString,OsString) {(name.into(),value.as_ref().to_owned())}
    fn fixed()->Vec<(OsString,OsString)> {vec![kv("LC_ALL","C"),kv("GIT_TERMINAL_PROMPT","0"),kv("GIT_EDITOR",":"),kv("GIT_SEQUENCE_EDITOR",":"),kv("GIT_MERGE_AUTOEDIT","no")]}
    fn sample(pairs:&[(&str,&str)],extra:&[&str])->UserEnv {
        UserEnv::from_vars(pairs.iter().map(|(k,v)|(OsString::from(*k),OsString::from(*v))).collect::<Vec<_>>(),&extra.iter().map(PathBuf::from).collect::<Vec<_>>())
    }

    #[test]
    fn from_vars_keeps_only_whitelist_and_fixed() {
        let env=sample(&[("HOME","/h"),("FOO","1"),("GIT_DIR","/x"),("GIT_CONFIG_GLOBAL","/y"),("SSH_AUTH_SOCK","/s"),("PATH","/usr/bin")],&[]);
        let mut want=vec![kv("HOME","/h"),kv("SSH_AUTH_SOCK","/s"),kv("PATH","/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")];
        want.extend(fixed());
        assert_eq!(env.vars().to_vec(),want);
    }

    #[test]
    fn path_order_and_dedupe() {
        let env=sample(&[("PATH","/usr/bin:relative:/y/bin:/opt/homebrew/bin"),("HOME","/h")],&["/x/bin"]);
        assert_eq!(env.var("PATH"),Some(OsStr::new("/x/bin:/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/y/bin:/bin:/usr/sbin:/sbin")));
    }

    #[test]
    fn empty_values_skipped() {
        let env=sample(&[("HOME",""),("SSH_AUTH_SOCK",""),("PATH","")],&[]);
        assert_eq!(env.var("HOME"),None);
        assert_eq!(env.var("SSH_AUTH_SOCK"),None);
        let mut want=vec![kv("PATH","/opt/homebrew/bin:/opt/homebrew/sbin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin")];
        want.extend(fixed());
        assert_eq!(env.vars().to_vec(),want);
    }

    #[test]
    fn for_test_shape() {
        let env=UserEnv::for_test(Path::new("/h"),Path::new("/cfg/gitconfig"),Path::new("/opt/homebrew/bin/git"));
        let mut want=vec![kv("HOME","/h"),kv("PATH","/opt/homebrew/bin:/usr/bin:/bin:/usr/sbin:/sbin"),kv("GIT_CONFIG_GLOBAL","/cfg/gitconfig"),kv("GIT_CONFIG_NOSYSTEM","1")];
        want.extend(fixed());
        assert_eq!(env.vars().to_vec(),want);
    }

    #[test]
    fn global_config_files_rules() {
        let test=UserEnv::for_test(Path::new("/h"),Path::new("/cfg/gitconfig"),Path::new("/opt/homebrew/bin/git"));
        assert_eq!(test.global_config_files(),vec![PathBuf::from("/cfg/gitconfig")]);
        let both=sample(&[("HOME","/h"),("XDG_CONFIG_HOME","/x")],&[]);
        assert_eq!(both.global_config_files(),vec![PathBuf::from("/x/git/config"),PathBuf::from("/h/.gitconfig")]);
        let home=sample(&[("HOME","/h")],&[]);
        assert_eq!(home.global_config_files(),vec![PathBuf::from("/h/.config/git/config"),PathBuf::from("/h/.gitconfig")]);
        let none=sample(&[("FOO","1")],&[]);
        assert!(none.global_config_files().is_empty());
    }

    #[test]
    fn exact_env_has_only_given_vars() {
        let env=UserEnv::exact(vec![kv("PATH","/usr/bin:/bin"),kv("HOME","/h"),kv("TMPDIR","/t")]);
        assert_eq!(env.vars(),&[kv("PATH","/usr/bin:/bin"),kv("HOME","/h"),kv("TMPDIR","/t")][..]);
        assert_eq!(env.var("LC_ALL"),None);
        assert_eq!(env.var("GIT_TERMINAL_PROMPT"),None);
    }

    #[test]
    fn apply_replaces_environment() {
        let env=UserEnv::for_test(Path::new("/h"),Path::new("/cfg/gitconfig"),Path::new("/opt/homebrew/bin/git"));
        let mut cmd=Command::new("/usr/bin/env");
        cmd.env("TREERING_TEST_LEAK","1");
        env.apply(&mut cmd);
        let output=cmd.output().unwrap();
        assert!(output.status.success());
        let mut actual:Vec<Vec<u8>>=output.stdout.split(|b|*b==b'\n').filter(|line|!line.is_empty()).map(|line|line.to_vec()).collect();
        let mut want:Vec<Vec<u8>>=env.vars().iter().map(|(name,value)|{let mut line=name.clone().into_vec();line.push(b'=');line.extend_from_slice(value.as_bytes());line}).collect();
        actual.sort();want.sort();
        assert_eq!(actual,want);
    }
}
