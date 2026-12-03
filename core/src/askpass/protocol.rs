use crate::types::{AppError, ErrorCode, SecretAnswer};

pub(crate) const MAX_LINE: usize = 8192;
pub(crate) const MAX_TEXT: usize = 4096;
/// Largest reply JSON, without the trailing newline. Six bytes per original
/// answer byte is the worst case for serde_json control-character escaping
/// (`\u0001`); the envelope `{"answer":""}` adds 13 bytes.
pub(crate) const MAX_REPLY_BYTES: usize = MAX_TEXT * 6 + 13;
/// Read budget covering `MAX_REPLY_BYTES` plus a CRLF terminator, so the
/// reader and `decode` agree on which lines are acceptable.
pub(crate) const MAX_REPLY_LINE: usize = MAX_REPLY_BYTES + 2;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct HelperRequest { pub token: String, pub prompt: String }

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct HelperWire { token: String, prompt: String }

/// Forces inbound JSON through `deserialize_map` so a sequence can never be
/// mistaken for a struct, while passing `MapAccess` through unchanged so
/// serde's duplicate/unknown field checks still run.
struct ObjectOnly<T>(T);

impl<'de, T: serde::Deserialize<'de>> serde::Deserialize<'de> for ObjectOnly<T> {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct MapOnly<T>(std::marker::PhantomData<T>);
        impl<'de, T: serde::Deserialize<'de>> serde::de::Visitor<'de> for MapOnly<T> {
            type Value = T;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<M: serde::de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(serde::de::value::MapAccessDeserializer::new(map))
            }
        }
        d.deserialize_map(MapOnly(std::marker::PhantomData)).map(ObjectOnly)
    }
}

impl<'de> serde::Deserialize<'de> for HelperRequest {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let wire = ObjectOnly::<HelperWire>::deserialize(d)?.0;
        Ok(Self { token: wire.token, prompt: wire.prompt })
    }
}

#[derive(PartialEq, Eq)]
pub(crate) enum BrokerReply { Answer(SecretAnswer), Cancel }

impl std::fmt::Debug for BrokerReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answer(_) => f.write_str("Answer(<redacted>)"),
            Self::Cancel => f.write_str("Cancel"),
        }
    }
}

#[derive(serde::Serialize)]
struct AnswerWire<'a> { answer: &'a str }
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AnswerIn {
    #[serde(deserialize_with = "decode_secret")]
    answer: SecretAnswer,
}

fn decode_secret<'de, D: serde::Deserializer<'de>>(d: D) -> Result<SecretAnswer, D::Error> {
    serde::Deserialize::deserialize(d).map(SecretAnswer::new)
}
#[derive(serde::Serialize)]
struct CancelWire { cancel: bool }
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CancelIn { cancel: bool }

impl BrokerReply {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut bytes = match self {
            Self::Answer(answer) => serde_json::to_vec(&AnswerWire { answer: answer.as_str() }).unwrap_or_else(|_| b"{\"cancel\":true}".to_vec()),
            Self::Cancel => serde_json::to_vec(&CancelWire { cancel: true }).unwrap_or_else(|_| b"{\"cancel\":true}".to_vec()),
        };
        bytes.push(b'\n');
        bytes
    }

    pub(crate) fn decode(line: &[u8]) -> Option<BrokerReply> {
        let line = line.strip_suffix(b"\n").unwrap_or(line);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() > MAX_REPLY_BYTES { return None; }
        if let Ok(ObjectOnly(response)) = serde_json::from_slice::<ObjectOnly<AnswerIn>>(line) {
            validate_answer(response.answer.as_str()).ok()?;
            return Some(Self::Answer(response.answer));
        }
        match serde_json::from_slice::<ObjectOnly<CancelIn>>(line) {
            Ok(ObjectOnly(CancelIn { cancel: true })) => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// Overwrite a byte buffer that carried a plaintext answer after its socket or
/// helper write completes. The wire copy is unavoidable; the retained copy is
/// not.
pub(crate) fn zeroize_bytes(bytes: &mut Vec<u8>) {
    if bytes.capacity() > 0 {
        unsafe {
            let data = bytes.as_mut_ptr();
            for index in 0..bytes.capacity() { std::ptr::write_volatile(data.add(index), 0u8); }
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// A prompt asks for a secret when its text names a password, passphrase,
/// token or PIN, case-insensitively.
pub(crate) fn is_secret(prompt: &str) -> bool {
    let prompt = prompt.to_ascii_lowercase();
    ["password", "passphrase", "token", "pin"].iter().any(|word| prompt.contains(word))
}

/// Compares tokens without an early exit on the first differing byte. The
/// length check itself leaks only the length, which is public protocol shape.
pub(crate) fn tokens_equal(a: &str, b: &str) -> bool {
    if a.len() != b.len() { return false; }
    let mut difference = 0u8;
    for (a, b) in a.bytes().zip(b.bytes()) { difference |= a ^ b; }
    difference == 0
}

pub(crate) fn validate_answer(answer: &str) -> Result<(), AppError> {
    if answer.len() > MAX_TEXT || answer.bytes().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
        return Err(AppError::new("", ErrorCode::InvalidRequest, "凭据答案无效", false));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_detection() {
        for prompt in ["Password for 'https://x':", "Enter passphrase for key '/k':", "Enter PIN", "token:"] {
            assert!(is_secret(prompt), "{prompt}");
        }
        for prompt in ["Username for 'https://x':", "Are you sure you want to continue connecting (yes/no/[fingerprint])?"] {
            assert!(!is_secret(prompt), "{prompt}");
        }
    }

    #[test]
    fn tokens_equal_rules() {
        assert!(tokens_equal("abc", "abc"));
        assert!(!tokens_equal("abc", "abd"));
        assert!(!tokens_equal("abc", "ab"));
        assert!(!tokens_equal("", "0"));
        assert!(tokens_equal("", ""));
    }

    #[test]
    fn reply_codec() {
        assert_eq!(BrokerReply::Answer(SecretAnswer::new("p w".into())).encode(), b"{\"answer\":\"p w\"}\n");
        assert_eq!(BrokerReply::Cancel.encode(), b"{\"cancel\":true}\n");
        assert_eq!(BrokerReply::decode(b"{\"cancel\":true}"), Some(BrokerReply::Cancel));
        assert_eq!(BrokerReply::decode(b"{\"answer\":\"x\"}\n"), Some(BrokerReply::Answer(SecretAnswer::new("x".into()))));
        assert_eq!(BrokerReply::decode(b"{\"cancel\":true,\"extra\":1}"), None);
        assert_eq!(BrokerReply::decode(b"{\"answer\":\"x\",\"extra\":1}"), None);
        assert_eq!(BrokerReply::decode(b"not json"), None);
        assert_eq!(BrokerReply::decode(b"{\"cancel\":false}"), None);
    }

    #[test]
    fn reply_debug_never_echoes_the_answer() {
        let reply = BrokerReply::Answer(SecretAnswer::new("hidden-answer".into()));
        let debug = format!("{reply:?}");
        assert!(!debug.contains("hidden-answer"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn reply_codec_rejects_arrays_duplicates_and_trailing_data() {
        assert_eq!(BrokerReply::decode(b"[\"secret\"]"), None);
        assert_eq!(BrokerReply::decode(b"[true]"), None);
        assert_eq!(BrokerReply::decode(b"{\"answer\":\"a\",\"answer\":\"b\"}"), None);
        assert_eq!(BrokerReply::decode(b"{\"cancel\":true,\"cancel\":true}"), None);
        assert_eq!(BrokerReply::decode(b"{\"answer\":\"a\"} trailing"), None);
    }

    #[test]
    fn reply_codec_covers_worst_case_escaped_answer_and_limit() {
        for answer in ["\\".repeat(MAX_TEXT), "\u{1}".repeat(MAX_TEXT)] {
            let line = BrokerReply::Answer(SecretAnswer::new(answer.clone())).encode();
            assert!(line.len() <= MAX_REPLY_BYTES + 1, "{}", line.len());
            assert_eq!(BrokerReply::decode(&line), Some(BrokerReply::Answer(SecretAnswer::new(answer))));
        }
        let worst = "\u{1}".repeat(MAX_TEXT);
        let escaped = BrokerReply::Answer(SecretAnswer::new(worst.clone())).encode();
        assert_eq!(escaped.len(), MAX_REPLY_BYTES + 1);
        let mut crlf = escaped.clone();
        crlf.pop();
        crlf.extend_from_slice(b"\r\n");
        assert_eq!(crlf.len(), MAX_REPLY_LINE);
        assert_eq!(BrokerReply::decode(&crlf), Some(BrokerReply::Answer(SecretAnswer::new(worst))));
        let mut over = escaped;
        over.pop();
        over.push(b' ');
        over.push(b'\n');
        assert_eq!(over.len(), MAX_REPLY_BYTES + 2);
        assert_eq!(BrokerReply::decode(&over), None);
    }

    #[test]
    fn helper_request_is_object_only_and_strict() {
        let decoded: HelperRequest = serde_json::from_str(r#"{"token":"t","prompt":"p"}"#).unwrap();
        assert_eq!(decoded, HelperRequest { token: "t".into(), prompt: "p".into() });
        for bad in [r#"["t","p"]"#, r#"{"token":"t","prompt":"p","extra":1}"#, r#"{"token":"t","token":"u","prompt":"p"}"#] {
            assert!(serde_json::from_str::<HelperRequest>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn answer_validation() {
        assert!(validate_answer("").is_ok());
        assert!(validate_answer(&"x".repeat(MAX_TEXT)).is_ok());
        for bad in ["\0", "\r", "\n", "a\nb"] {
            assert_eq!(validate_answer(bad).unwrap_err().code, ErrorCode::InvalidRequest, "{bad:?}");
        }
        assert_eq!(validate_answer(&"x".repeat(MAX_TEXT + 1)).unwrap_err().code, ErrorCode::InvalidRequest);
    }
}
