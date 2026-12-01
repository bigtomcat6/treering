use crate::session::error;
use crate::types::{AppError, ErrorCode};

fn scheme(url: &str) -> Option<&'static str> {
    let bytes = url.as_bytes();
    if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
        Some("http")
    } else if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
        Some("https")
    } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"mailto:") {
        Some("mailto")
    } else {
        None
    }
}

fn host_part(rest: &str) -> &str {
    let end = rest.bytes().position(|b| matches!(b, b'/' | b'?' | b'#')).unwrap_or(rest.len());
    let authority = &rest[..end];
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    if let Some(inner) = host_port.strip_prefix('[') {
        &inner[..inner.find(']').unwrap_or(inner.len())]
    } else {
        &host_port[..host_port.find(':').unwrap_or(host_port.len())]
    }
}

pub fn validate_url(url: &str) -> Result<(), AppError> {
    let valid = (1..=2048).contains(&url.len())
        && !url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        && match scheme(url) {
            Some("http") => !host_part(&url[7..]).is_empty(),
            Some("https") => !host_part(&url[8..]).is_empty(),
            Some("mailto") => url.len() > 7,
            _ => false,
        };
    if valid { Ok(()) } else { Err(error(ErrorCode::InvalidRequest, "URL 不合法")) }
}

pub fn is_http_url(url: &str) -> bool {
    validate_url(url).is_ok() && matches!(scheme(url), Some("http") | Some("https"))
}

pub(crate) fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for &byte in value.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_rules() {
        for url in ["https://h", "HTTP://h/x?a=1", "mailto:a@b"] {
            assert!(validate_url(url).is_ok(), "valid URL rejected: {url}");
        }
        let url_2048 = format!("https://h/{}", "a".repeat(2048 - 10));
        assert_eq!(url_2048.len(), 2048);
        assert!(validate_url(&url_2048).is_ok());
        for url in [
            "https://", "https:///x", "mailto:", "ftp://h", "javascript:alert(1)",
            "file:///etc/passwd", "https://h/a b", "https://h/a\tb",
        ] {
            assert_eq!(validate_url(url).unwrap_err().code, ErrorCode::InvalidRequest, "invalid URL accepted: {url:?}");
        }
        let url_2049 = format!("https://h/{}", "a".repeat(2049 - 10));
        assert_eq!(url_2049.len(), 2049);
        assert_eq!(validate_url(&url_2049).unwrap_err().code, ErrorCode::InvalidRequest);
        assert!(is_http_url("https://h"));
        assert!(!is_http_url("mailto:a@b"));
        assert!(!is_http_url("javascript:alert(1)"));
    }

    #[test]
    fn empty_host_urls_rejected() {
        for url in [
            "https://:443/path", "https://user@/path", "http://:80", "https://user@:443/x", "https://user@",
        ] {
            assert_eq!(validate_url(url).unwrap_err().code, ErrorCode::InvalidRequest, "empty-host URL accepted by validate_url: {url:?}");
            assert!(!is_http_url(url), "empty-host URL accepted by is_http_url: {url:?}");
        }
    }

    #[test]
    fn non_empty_host_urls_accepted() {
        for url in [
            "https://user@h/path", "https://h:443/path", "https://user:pw@h:443/path",
            "https://[::1]/path", "https://[::1]:443/path", "https://user@[::1]:443/path",
        ] {
            assert!(validate_url(url).is_ok(), "valid URL rejected: {url}");
            assert!(is_http_url(url), "valid http URL rejected: {url}");
        }
    }

    #[test]
    fn percent_rules() {
        assert_eq!(percent_encode("a-b._~/c"), "a-b._~/c");
        assert_eq!(percent_encode("#&% "), "%23%26%25%20");
    }
}
