//! Archive save-target selection, naming and format helpers.

use std::ffi::OsString;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use crate::session::error;
use crate::types::{AppError, ErrorCode};

/// Native save dialog used by the desktop layer. Blocking; the service calls
/// it without holding the session lock or the action slot.
pub trait SavePicker: Send + Sync {
    fn pick_archive(&self, suggested_name: &str) -> Result<Option<PathBuf>, AppError>;
}

pub(crate) fn suggested_name(short: &str) -> String {
    short.replace('/', "-") + ".tar"
}

fn invalid_target() -> AppError { error(ErrorCode::InvalidFile, "只支持 .tar 与 .zip") }

pub(crate) fn archive_format(path: &Path) -> Result<&'static str, AppError> {
    if !path.is_absolute() { return Err(invalid_target()); }
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case("tar") => Ok("tar"),
        Some(extension) if extension.eq_ignore_ascii_case("zip") => Ok("zip"),
        _ => Err(invalid_target()),
    }
}

pub(crate) fn temp_target(path: &Path) -> Result<PathBuf, AppError> {
    let parent = path.parent().ok_or_else(|| error(ErrorCode::InvalidFile, "归档目标路径不合法"))?;
    let name = path.file_name().filter(|name| !name.is_empty())
        .ok_or_else(|| error(ErrorCode::InvalidFile, "归档目标路径不合法"))?;
    for _ in 0..8 {
        let random = crate::sys::random_hex(8)
            .map_err(|_| error(ErrorCode::StorageFailed, "无法生成归档临时文件名"))?;
        let mut bytes = Vec::with_capacity(name.as_bytes().len() + 1 + 9 + random.len());
        bytes.push(b'.');
        bytes.extend_from_slice(name.as_bytes());
        bytes.extend_from_slice(b".treering-tmp-");
        bytes.extend_from_slice(random.as_bytes());
        let candidate = parent.join(OsString::from_vec(bytes));
        match std::fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(_) => return Err(error(ErrorCode::StorageFailed, "无法检查归档临时文件")),
        }
    }
    Err(error(ErrorCode::StorageFailed, "无法生成归档临时文件名"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;

    #[test]
    fn suggested_name_replaces_slashes_and_adds_tar() {
        assert_eq!(suggested_name("release/1.0"), "release-1.0.tar");
        assert_eq!(suggested_name("main"), "main.tar");
    }

    #[test]
    fn archive_format_rules() {
        for (path, expected) in [
            ("/x/a.tar", "tar"), ("/x/a.TAR", "tar"), ("/x/a.zip", "zip"), ("/x/a.ZIP", "zip"),
        ] {
            assert_eq!(archive_format(Path::new(path)).unwrap(), expected, "{path}");
        }
        for path in ["relative.tar", "/x/a.tgz", "/x/a", "/x/a.tar.gz"] {
            let error = archive_format(Path::new(path)).unwrap_err();
            assert_eq!(error.code, ErrorCode::InvalidFile, "{path}");
            assert_eq!(error.message, "只支持 .tar 与 .zip");
        }
    }

    #[test]
    fn temp_target_is_a_unique_sibling() {
        let t = TestRepo::empty();
        let target = t.root.join("release.tar");
        let first = temp_target(&target).unwrap();
        let second = temp_target(&target).unwrap();
        assert_eq!(first.parent(), target.parent());
        assert_eq!(second.parent(), target.parent());
        assert_ne!(first, second);
        for path in [&first, &second] {
            let name = path.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with(".release.tar.treering-tmp-"), "{name}");
            let suffix = name.strip_prefix(".release.tar.treering-tmp-").unwrap();
            assert_eq!(suffix.len(), 16, "{name}");
            assert!(suffix.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)), "{name}");
            assert!(!path.exists(), "temp target must not overwrite an existing collision: {path:?}");
        }
    }
}
