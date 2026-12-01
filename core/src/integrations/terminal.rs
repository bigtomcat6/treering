//! Terminal script generation and stale launch-directory cleanup.

use std::ffi::OsStr;
use std::fs::{self, DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::opener::Opener;
use crate::session::error;
use crate::types::{AppError, ErrorCode};

const NAME_PREFIX: &[u8] = b"treering-term-";
const STALE_AGE: Duration = Duration::from_secs(60 * 60);
pub(crate) const LINUX_UNSUPPORTED: &str = "Linux 暂不支持终端功能（包括交互式变基与终端 diff）";

/// Linux has no `.command` launcher equivalent here, so terminal integration
/// is rejected before any script directory is created.
fn ensure_supported_on(linux: bool) -> Result<(), AppError> {
    if linux { Err(error(ErrorCode::NotConfigured, LINUX_UNSUPPORTED)) } else { Ok(()) }
}

pub(crate) fn ensure_supported() -> Result<(), AppError> {
    ensure_supported_on(cfg!(target_os = "linux"))
}

pub(crate) enum ScriptCommand {
    Shell,
    Rebase { sign: bool, target: Vec<u8> },
    #[allow(dead_code)] // Consumed by the Task 8 terminal difftool path.
    DirDiff { from: String, to: Option<String> },
}

pub(crate) fn sh_quote(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(value.len() + 2);
    out.push(b'\'');
    for byte in value {
        if *byte == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(*byte);
        }
    }
    out.push(b'\'');
    out
}

fn quote_path(out: &mut Vec<u8>, path: &Path) {
    out.extend_from_slice(&sh_quote(path.as_os_str().as_bytes()));
}

pub(crate) fn render_script(script: &Path, dir: &Path, root: &Path, git: &Path, cmd: &ScriptCommand) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"#!/bin/sh\n");
    out.extend_from_slice(b"rm -f -- ");
    quote_path(&mut out, script);
    out.extend_from_slice(b"; rmdir -- ");
    quote_path(&mut out, dir);
    out.extend_from_slice(b" 2>/dev/null\n");
    out.extend_from_slice(b"cd -- ");
    quote_path(&mut out, root);
    out.extend_from_slice(b" || exit 1\n");
    out.extend_from_slice(b"PATH=");
    quote_path(&mut out, git.parent().unwrap_or_else(|| Path::new("/")));
    out.extend_from_slice(b":\"$PATH\"; export PATH\n");
    match cmd {
        ScriptCommand::Shell => {}
        ScriptCommand::Rebase { sign, target } => {
            quote_path(&mut out, git);
            out.extend_from_slice(b" rebase --interactive");
            if *sign {
                out.extend_from_slice(b" -S");
            }
            out.extend_from_slice(b" --end-of-options ");
            out.extend_from_slice(&sh_quote(target));
            out.push(b'\n');
        }
        ScriptCommand::DirDiff { from, to } => {
            quote_path(&mut out, git);
            out.extend_from_slice(b" difftool --dir-diff ");
            out.extend_from_slice(&sh_quote(from.as_bytes()));
            if let Some(to) = to {
                out.push(b' ');
                out.extend_from_slice(&sh_quote(to.as_bytes()));
            }
            out.extend_from_slice(b" --\n");
        }
    }
    out.extend_from_slice(b"exec \"${SHELL:-/bin/zsh}\" -l\n");
    out
}

fn stale_name(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.len() == NAME_PREFIX.len() + 16
        && bytes.starts_with(NAME_PREFIX)
        && bytes[NAME_PREFIX.len()..].iter().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
}

pub(crate) fn cleanup_stale(base: &Path, now: SystemTime) {
    let Some(cutoff) = now.checked_sub(STALE_AGE) else { return; };
    let Ok(entries) = fs::read_dir(base) else { return; };
    for entry in entries.flatten() {
        if !stale_name(&entry.file_name()) {
            continue;
        }
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else { continue; };
        if !metadata.file_type().is_dir() || metadata.file_type().is_symlink() || metadata.uid() != crate::sys::current_uid() {
            continue;
        }
        let Ok(modified) = metadata.modified() else { continue; };
        if modified < cutoff {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn storage_error(message: &str) -> AppError { error(ErrorCode::StorageFailed, message) }

fn create_layout(base: &Path) -> Result<(PathBuf, PathBuf), AppError> {
    for _ in 0..8 {
        let random = crate::sys::random_hex(8).map_err(|_| storage_error("无法生成终端脚本目录"))?;
        let dir = base.join(format!("treering-term-{random}"));
        let mut builder = DirBuilder::new();
        builder.mode(0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok((dir.clone(), dir.join("terminal.command"))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(storage_error("无法创建终端脚本目录")),
        }
    }
    Err(storage_error("无法创建终端脚本目录"))
}

fn write_script(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true).mode(0o700);
    let mut file = options.open(path).map_err(|_| storage_error("无法创建终端脚本"))?;
    file.write_all(bytes).map_err(|_| storage_error("无法写入终端脚本"))
}

pub(crate) fn launch(base: &Path, opener: &dyn Opener, app: &str, root: &Path, git: &Path, cmd: &ScriptCommand, now: SystemTime) -> Result<(), AppError> {
    ensure_supported()?;
    cleanup_stale(base, now);
    let (dir, script) = create_layout(base)?;
    let bytes = render_script(&script, &dir, root, git, cmd);
    if let Err(error) = write_script(&script, &bytes) {
        let _ = fs::remove_dir_all(&dir);
        return Err(error);
    }
    if let Err(error) = opener.open_path(&script, Some(app)) {
        let _ = fs::remove_dir_all(&dir);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    use std::process::Command;

    fn quoted(value: &[u8]) -> Vec<u8> { sh_quote(value) }

    fn body(script: &[u8]) -> Vec<&[u8]> {
        let mut lines: Vec<&[u8]> = script.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.first().copied(), Some(b"#!/bin/sh".as_slice()));
        lines.remove(0);
        lines
    }

    #[test]
    fn sh_quote_rules() {
        assert_eq!(quoted(b"abc"), b"'abc'");
        assert_eq!(quoted(b"a'b"), b"'a'\\''b'");
        assert_eq!(quoted(b""), b"''");
    }

    #[test]
    fn linux_terminal_is_unsupported() {
        let error = ensure_supported_on(true).unwrap_err();
        assert_eq!(error.code, ErrorCode::NotConfigured);
        assert_eq!(error.message, LINUX_UNSUPPORTED);
        assert!(!error.retryable);
        assert!(ensure_supported_on(false).is_ok());
    }

    #[test]
    fn script_quotes_newline_and_non_utf8_bytes() {
        let value = b"a\nb\xff";
        let quoted = quoted(value);
        assert_eq!(quoted, b"'a\nb\xff'");
        let mut source = b"printf %s ".to_vec();
        source.extend_from_slice(&quoted);
        let output = Command::new("/bin/sh")
            .arg("-c")
            .arg(OsString::from_vec(source))
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, value, "shell expansion must preserve every byte");
    }

    #[test]
    fn render_rebase_script() {
        let script = Path::new("/tmp/treering-term-0123456789abcdef/terminal.command");
        let dir = Path::new("/tmp/treering-term-0123456789abcdef");
        let root = Path::new("/tmp/repos/my repo");
        let git = Path::new("/opt/homebrew/bin/git");
        let signed = render_script(script, dir, root, git, &ScriptCommand::Rebase { sign: true, target: b"refs/heads/main".to_vec() });
        let lines = body(&signed);
        assert_eq!(lines.len(), 5);
        assert_eq!(lines[0], b"rm -f -- '/tmp/treering-term-0123456789abcdef/terminal.command'; rmdir -- '/tmp/treering-term-0123456789abcdef' 2>/dev/null");
        assert_eq!(lines[1], b"cd -- '/tmp/repos/my repo' || exit 1");
        assert_eq!(lines[2], b"PATH='/opt/homebrew/bin':\"$PATH\"; export PATH");
        assert_eq!(lines[3], b"'/opt/homebrew/bin/git' rebase --interactive -S --end-of-options 'refs/heads/main'");
        assert_eq!(lines[4], b"exec \"${SHELL:-/bin/zsh}\" -l");

        let unsigned = render_script(script, dir, root, git, &ScriptCommand::Rebase { sign: false, target: b"refs/heads/main".to_vec() });
        assert_eq!(body(&unsigned)[3], b"'/opt/homebrew/bin/git' rebase --interactive --end-of-options 'refs/heads/main'");

        let shell = render_script(script, dir, root, git, &ScriptCommand::Shell);
        let shell = body(&shell);
        assert_eq!(shell.len(), 4);
        assert_eq!(shell[3], b"exec \"${SHELL:-/bin/zsh}\" -l");

        let diff = render_script(script, dir, root, git, &ScriptCommand::DirDiff { from: "a".into(), to: Some("b".into()) });
        assert_eq!(body(&diff)[3], b"'/opt/homebrew/bin/git' difftool --dir-diff 'a' 'b' --");
    }
}
