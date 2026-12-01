use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use crate::exec::{CancelToken,OpPolicy,OpRunner,UserEnv};

const ICONV: &str = "/usr/bin/iconv";
const TIMEOUT: Duration = Duration::from_secs(5);
const STDOUT_CAP: usize = 8 * 1024 * 1024;
const STDERR_CAP: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub(crate) struct TextDecoder { label: Option<String> }

pub(crate) fn iconv_args(label: &str) -> Vec<OsString> {
    vec![OsString::from("-f"), OsString::from(label), OsString::from("-t"), OsString::from("UTF-8")]
}

impl TextDecoder {
    #[allow(dead_code)] // consumed by SP2/SP5 call sites that must force strict UTF-8
    pub(crate) fn utf8() -> Self { Self { label: None } }

    /// `utf8`/`utf-8` (case-insensitive) mean strict UTF-8 only; any other
    /// setting is tried after UTF-8 with the system `iconv`.
    pub(crate) fn from_setting(value: &str) -> Self {
        let utf8 = value.eq_ignore_ascii_case("utf8") || value.eq_ignore_ascii_case("utf-8");
        Self { label: if utf8 { None } else { Some(value.to_owned()) } }
    }

    pub(crate) fn has_label(&self) -> bool { self.label.is_some() }

    pub(crate) fn decode(&self, bytes: Vec<u8>) -> Option<String> {
        let bytes = match String::from_utf8(bytes) {
            Ok(text) => return Some(text),
            Err(error) => error.into_bytes(),
        };
        let label = self.label.as_deref()?;
        self.run(label, bytes).and_then(|output| String::from_utf8(output).ok())
    }

    fn run(&self, label: &str, bytes: Vec<u8>) -> Option<Vec<u8>> {
        let env = UserEnv::exact(vec![
            (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
            (OsString::from("LC_ALL"), OsString::from("C")),
        ]);
        let policy = OpPolicy { timeout: TIMEOUT, stdout_cap: STDOUT_CAP, stderr_cap: STDERR_CAP };
        let output = OpRunner::new().run(Path::new(ICONV), Path::new("/"), &iconv_args(label), &env, &bytes, policy, &CancelToken::new()).ok()?;
        if output.status != 0 { return None; }
        Some(output.stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_labels() {
        assert_eq!(TextDecoder::from_setting("UTF-8").label, None);
        assert_eq!(TextDecoder::from_setting("utf8").label, None);
        assert_eq!(TextDecoder::from_setting("latin1").label.as_deref(), Some("latin1"));
    }

    #[test]
    fn iconv_args_exact() {
        assert_eq!(iconv_args("latin1"), vec![OsString::from("-f"), OsString::from("latin1"), OsString::from("-t"), OsString::from("UTF-8")]);
    }

    #[test]
    fn latin1_decoded() {
        assert_eq!(TextDecoder::from_setting("latin1").decode(vec![0x63, 0x61, 0x66, 0xe9]), Some("café".into()));
    }

    #[test]
    fn strict_utf8_rejects() {
        assert_eq!(TextDecoder::utf8().decode(vec![0xe9]), None);
    }

    #[test]
    fn unknown_label_is_none() {
        assert_eq!(TextDecoder::from_setting("no-such-enc").decode(vec![0xe9]), None);
    }

    #[test]
    fn utf8_wins_over_configured_encoding() {
        assert_eq!(TextDecoder::from_setting("latin1").decode("é".as_bytes().to_vec()), Some("é".into()));
    }
}
