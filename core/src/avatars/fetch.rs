#![allow(dead_code)] // SP4 Task 7 building blocks are consumed by Task 8.
use std::{
    ffi::OsString,
    fs::{self, DirBuilder},
    io::Read,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};
use crate::{
    exec::{CancelToken, OpPolicy, OpRunner, UserEnv},
    sys::O_NOFOLLOW,
    types::ErrorCode,
};

const IMAGE_LIMIT: usize = 512 * 1024;
const HEADER_LIMIT: usize = 64 * 1024;
const CURL_STATUS_CAP: usize = 64;
const CURL_STDERR_CAP: usize = 64 * 1024;
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub struct FetchResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers.iter().find(|(header, _)| *header == name).map(|(_, value)| value.as_str())
    }
}

#[derive(Debug)]
pub enum FetchError {
    Network(String),
    TooLarge,
    Other(String),
}

pub trait Fetcher: Send + Sync {
    fn get(&self, url: &str) -> Result<FetchResponse, FetchError>;
}

pub struct CurlFetcher { tmp: PathBuf }

impl CurlFetcher {
    pub fn new(tmp: PathBuf) -> Self { Self { tmp } }
}

impl Fetcher for CurlFetcher {
    fn get(&self, url: &str) -> Result<FetchResponse, FetchError> {
        ensure_tmp(&self.tmp)?;
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let base = format!("curl-{}-{sequence}", std::process::id());
        let header = self.tmp.join(format!(".{base}.hdr"));
        let body = self.tmp.join(format!(".{base}.body"));
        let _ = fs::remove_file(&header);
        let _ = fs::remove_file(&body);
        let result = self.run(url, &header, &body);
        let _ = fs::remove_file(&header);
        let _ = fs::remove_file(&body);
        result
    }
}

impl CurlFetcher {
    fn run(&self, url: &str, header: &Path, body: &Path) -> Result<FetchResponse, FetchError> {
        self.run_with_exec(Path::new("/usr/bin/curl"), url, header, body)
    }

    fn run_with_exec(&self, exec: &Path, url: &str, header: &Path, body: &Path) -> Result<FetchResponse, FetchError> {
        let args = curl_args(url, header, body);
        let env = curl_env(&self.tmp);
        let policy = OpPolicy { timeout: Duration::from_secs(20), stdout_cap: CURL_STATUS_CAP, stderr_cap: CURL_STDERR_CAP };
        let output = OpRunner::new().run(exec, &self.tmp, &args, &env, &[], policy, &CancelToken::new())
            .map_err(|error| match error.code {
                ErrorCode::Timeout => FetchError::Network("头像下载超时".into()),
                _ => FetchError::Other(error.message),
            })?;
        if output.status != 0 { return Err(curl_status(output.status)); }
        let status = std::str::from_utf8(&output.stdout).ok()
            .and_then(|value| value.trim().parse::<u16>().ok())
            .ok_or_else(|| FetchError::Other("curl 状态码无效".into()))?;
        let raw_headers = match read_limited(header, HEADER_LIMIT) {
            Ok(bytes) => bytes,
            Err(FetchError::TooLarge) => return Err(FetchError::Other("响应头超过上限".into())),
            Err(error) => return Err(error),
        };
        let body = read_limited(body, IMAGE_LIMIT)?;
        Ok(FetchResponse { status, headers: parse_header_blocks(&raw_headers), body })
    }
}

fn ensure_tmp(dir: &Path) -> Result<(), FetchError> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            if metadata.permissions().mode() & 0o777 != 0o700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                    .map_err(|error| FetchError::Other(format!("临时目录权限无法设置：{error}")))?;
            }
            Ok(())
        }
        Ok(_) => Err(FetchError::Other("临时目录不可用".into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(dir).map_err(|error| FetchError::Other(format!("临时目录无法创建：{error}")))
        }
        Err(error) => Err(FetchError::Other(format!("临时目录不可用：{error}"))),
    }
}

fn read_limited(path: &Path, limit: usize) -> Result<Vec<u8>, FetchError> {
    let file = fs::OpenOptions::new().read(true).custom_flags(O_NOFOLLOW).open(path)
        .map_err(|error| FetchError::Other(format!("下载文件无法读取：{error}")))?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)
        .map_err(|error| FetchError::Other(format!("下载文件无法读取：{error}")))?;
    if bytes.len() > limit { return Err(FetchError::TooLarge); }
    Ok(bytes)
}

fn curl_status(status: i32) -> FetchError {
    match status {
        63 => FetchError::TooLarge,
        6 | 7 | 28 | 35 => FetchError::Network(format!("curl 退出码 {status}")),
        _ => FetchError::Other(format!("curl 退出码 {status}")),
    }
}

fn curl_env(tmp: &Path) -> UserEnv {
    let home = std::env::var_os("HOME").filter(|value| !value.is_empty()).unwrap_or_else(|| tmp.as_os_str().to_owned());
    let temp = std::env::var_os("TMPDIR").filter(|value| !value.is_empty()).unwrap_or_else(|| tmp.as_os_str().to_owned());
    UserEnv::exact(vec![
        (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
        (OsString::from("HOME"), home),
        (OsString::from("TMPDIR"), temp),
    ])
}

pub(crate) fn curl_args(url: &str, header_file: &Path, body_file: &Path) -> Vec<OsString> {
    let parts: [&str; 19] = [
        "--proto", "=https",
        "--proto-redir", "=https",
        "--max-redirs", "3",
        "--max-time", "15",
        "--max-filesize", "524288",
        "-sS",
        "-D", "",
        "-o", "",
        "-w", "%{http_code}",
        "--", "",
    ];
    let mut args = parts.iter().map(|part| OsString::from(*part)).collect::<Vec<_>>();
    args[12] = header_file.as_os_str().to_owned();
    args[14] = body_file.as_os_str().to_owned();
    args[18] = OsString::from(url);
    args
}

pub(crate) fn parse_header_blocks(raw: &[u8]) -> Vec<(String, String)> {
    let mut blocks: Vec<Vec<&[u8]>> = Vec::new();
    let mut current: Vec<&[u8]> = Vec::new();
    for line in raw.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            if !current.is_empty() { blocks.push(std::mem::take(&mut current)); }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() { blocks.push(current); }
    let Some(block) = blocks.last() else { return Vec::new() };
    let mut headers = Vec::new();
    for (index, line) in block.iter().enumerate() {
        if index == 0 && line.starts_with(b"HTTP/") { continue; }
        let Some(split) = line.iter().position(|byte| *byte == b':') else { continue };
        let name = String::from_utf8_lossy(&line[..split]).trim().to_ascii_lowercase();
        let value = String::from_utf8_lossy(&line[split + 1..]).trim().to_owned();
        if !name.is_empty() { headers.push((name, value)); }
    }
    headers
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::TestRepo;

    #[test]
    fn curl_args_exact() {
        let header = Path::new("/tmp/header");
        let body = Path::new("/tmp/body");
        let want = [
            "--proto", "=https",
            "--proto-redir", "=https",
            "--max-redirs", "3",
            "--max-time", "15",
            "--max-filesize", "524288",
            "-sS",
            "-D", "/tmp/header",
            "-o", "/tmp/body",
            "-w", "%{http_code}",
            "--", "https://secure.gravatar.com/avatar/abc?s=162&d=404",
        ].map(OsString::from);
        assert_eq!(curl_args("https://secure.gravatar.com/avatar/abc?s=162&d=404", header, body), want);
    }

    #[test]
    fn curl_process_receives_args_without_program_path() {
        let t = TestRepo::empty();
        let tmp = t.root.join("tmp");
        fs::create_dir_all(&tmp).unwrap();
        let log = t.root.join("argv");
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{}'\nheader=\nbody=\nwhile [ $# -gt 0 ]; do\n case \"$1\" in\n  -D) header=$2; shift 2 ;;\n  -o) body=$2; shift 2 ;;\n  --) shift; break ;;\n  *) shift ;;\n esac\ndone\nprintf 'HTTP/1.1 200 OK\\r\\nContent-Type: image/png\\r\\n\\r\\n' > \"$header\"\nprintf 'PNGDATA' > \"$body\"\nprintf '200'\n",
            log.display()
        );
        let exec = t.executable(b"fake-curl", script.as_bytes());
        let header = tmp.join("response.hdr");
        let body = tmp.join("response.body");
        let url = "https://secure.gravatar.com/avatar/abc?s=162&d=404";
        let response = CurlFetcher::new(tmp.clone()).run_with_exec(&exec, url, &header, &body).unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, b"PNGDATA");
        assert_eq!(response.header("Content-Type"), Some("image/png"));
        let actual = fs::read_to_string(&log).unwrap().lines().map(str::to_owned).collect::<Vec<_>>();
        let expected = curl_args(url, &header, &body).iter().map(|arg| arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert!(!actual.iter().any(|arg| arg == "/usr/bin/curl"), "program path leaked into argv: {actual:?}");
        assert_eq!(actual.first().map(String::as_str), Some("--proto"));
    }

    #[test]
    fn header_blocks_last_wins() {
        let raw = b"HTTP/1.1 302 Found\r\nLocation: https://x\r\nSet-Cookie: a\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: image/png\r\nX-RateLimit-Remaining: 0\r\n\r\n";
        assert_eq!(parse_header_blocks(raw), vec![
            ("content-type".into(), "image/png".into()),
            ("x-ratelimit-remaining".into(), "0".into()),
        ]);
        let response = FetchResponse { status: 200, headers: parse_header_blocks(raw), body: Vec::new() };
        assert_eq!(response.header("Content-Type"), Some("image/png"));
        assert_eq!(response.header("content-type"), Some("image/png"));
        assert_eq!(response.header("missing"), None);
    }
}
