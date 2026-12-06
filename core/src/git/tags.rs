//! Annotated tag details through exact ref selection and one bounded raw read.
use std::{ffi::OsString, os::unix::ffi::OsStringExt};

use super::{process::error, signature::SigKind, strict_failed, strict_run, Budget, GitExec, Repo, Runner};
use crate::{session::ResolvedRef, types::*};

const DETAILS_CAP: usize = 1024 * 1024;
const DETAILS_SECONDS: u64 = 10;
const MESSAGE_CAP: usize = 65_536;
const RECORD_FORMAT: &str = "--format=%(refname)%00%(objecttype)%00%(objectname)%00%(*objectname)%00%(*objecttype)%00%(taggername)%00%(taggeremail)%00%(taggerdate:unix)";
const SIGNATURES: [(&[u8], &[u8]); 3] = [
    (b"-----BEGIN PGP SIGNATURE-----", b"-----END PGP SIGNATURE-----"),
    (b"-----BEGIN SSH SIGNATURE-----", b"-----END SSH SIGNATURE-----"),
    (b"-----BEGIN SIGNED MESSAGE-----", b"-----END SIGNED MESSAGE-----"),
];

fn malformed(message: &str) -> AppError { error(ErrorCode::ParseError, message) }

fn oid(bytes: &[u8], format: ObjectFormat) -> Result<String, AppError> {
    let text = std::str::from_utf8(bytes).map_err(|_| malformed("Non-ASCII object ID"))?;
    validate_oid(text, format).map_err(|_| malformed("Invalid full object ID"))?;
    Ok(text.to_ascii_lowercase())
}

fn tagger_date(bytes: &[u8]) -> Result<i64, AppError> {
    let text = std::str::from_utf8(bytes).ok().filter(|text| {
        let digits = text.strip_prefix('-').unwrap_or(text);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    }).ok_or_else(|| malformed("Invalid tagger date"))?;
    text.parse::<i64>().ok().filter(|value| value.unsigned_abs() <= 8_640_000_000_000)
        .ok_or_else(|| malformed("Invalid tagger date"))
}

/// One exact `refs/tags/...` record. The pattern passed to `for-each-ref` is a
/// prefix, so a record is usable only when its raw refname matches every byte
/// selected by the session; a prefix child is never a substitute.
#[derive(Debug)]
struct TagRecord { object: String, annotated: bool, tagger: Vec<u8>, email: Vec<u8>, date: i64 }

fn select_record(bytes: &[u8], tag: &ResolvedRef, format: ObjectFormat) -> Result<TagRecord, AppError> {
    let mut selected = None;
    for line in bytes.split(|b| *b == b'\n') {
        if line.is_empty() { continue; }
        let name = line.split(|b| *b == 0).next().unwrap_or(line);
        if name != tag.raw.as_slice() { continue; }
        if selected.replace(line).is_some() { return Err(malformed("Duplicate tag record")); }
    }
    let line = selected.ok_or_else(|| error(ErrorCode::RepositoryChanged, "标签已在快照后删除"))?;
    let fields = line.split(|b| *b == 0).collect::<Vec<_>>();
    if fields.len() != 8 { return Err(malformed("Invalid tag record framing")); }
    let object = oid(fields[2], format)?;
    match fields[1] {
        // A lightweight tag stores the commit directly; it has no tagger or
        // message, but it is still a selectable tag with a target commit.
        b"commit" => {
            if object != tag.oid || tag.object_oid != tag.oid {
                return Err(error(ErrorCode::RepositoryChanged, "标签已在快照后移动"));
            }
            return Ok(TagRecord { object, annotated: false, tagger: Vec::new(), email: Vec::new(), date: 0 });
        }
        b"tag" => {}
        _ => return Err(error(ErrorCode::InvalidRef, "标签不指向提交")),
    }
    if fields[3].is_empty() || fields[4] != b"commit" { return Err(error(ErrorCode::InvalidRef, "标签不指向提交")); }
    if oid(fields[3], format)? != tag.oid { return Err(error(ErrorCode::RepositoryChanged, "标签已在快照后移动")); }
    // The peeled commit alone cannot identify an annotated tag: re-annotating
    // the same commit produces a different tag object with new metadata or a
    // signature. The retained unpeeled object OID must still be the live one
    // before any annotation/message/signature is read or verified.
    if object != tag.object_oid { return Err(error(ErrorCode::RepositoryChanged, "标签对象已在快照后替换")); }
    Ok(TagRecord { object, annotated: true, tagger: fields[5].to_vec(), email: fields[6].to_vec(), date: tagger_date(fields[7])? })
}

fn raw_message(object: &[u8]) -> Result<&[u8], AppError> {
    let boundary = object.windows(2).position(|window| window == b"\n\n")
        .ok_or_else(|| malformed("Missing tag object header delimiter"))?;
    Ok(&object[boundary + 2..])
}

fn line_ending_at(bytes: &[u8], end: usize) -> (usize, usize) {
    let mut start = end;
    while start > 0 && bytes[start - 1] != b'\n' { start -= 1; }
    (start, end)
}

/// The signature is the complete block ending the message, not the first
/// marker in prose. Git may drop NUL and truncate `%(contents)` at it, so the
/// raw object is the only authoritative message source.
fn signature_kind(begin: &[u8]) -> SigKind {
    if begin == b"-----BEGIN SSH SIGNATURE-----" { SigKind::Ssh } else { SigKind::Other }
}

fn strip_trailing_signature(message: &[u8]) -> (&[u8], Option<SigKind>) {
    let end = message.iter().rposition(|b| *b != b'\n' && *b != b'\r').map(|i| i + 1).unwrap_or(0);
    if end == 0 { return (message, None); }
    let (last_start, _) = line_ending_at(message, end);
    let Some((begin, _)) = SIGNATURES.iter().find(|(_, finish)| &message[last_start..end] == *finish) else {
        return (message, None);
    };
    let mut cursor = last_start;
    while cursor > 0 {
        let previous_end = cursor - 1;
        let (previous_start, _) = line_ending_at(message, previous_end);
        let line = &message[previous_start..previous_end];
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line == *begin { return (&message[..previous_start], Some(signature_kind(begin))); }
        if previous_start == 0 { break; }
        cursor = previous_start;
    }
    (message, None)
}

/// Removes trailing blank lines and normalises line endings to LF, matching the
/// external contract even when Git stored CRLF bytes.
fn message_bytes(bytes: &[u8]) -> Vec<u8> {
    let mut lines = bytes.split(|b| *b == b'\n').collect::<Vec<_>>();
    while lines.last().is_some_and(|line| line.is_empty() || *line == b"\r") { lines.pop(); }
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index > 0 { out.push(b'\n'); }
        out.extend_from_slice(line.strip_suffix(b"\r").unwrap_or(line));
    }
    out
}

fn parse_message(object: &[u8]) -> Result<(Vec<u8>, Option<SigKind>), AppError> {
    let (content, signature) = strip_trailing_signature(raw_message(object)?);
    Ok((message_bytes(content), signature))
}

pub fn read_tag_details(r: &Runner, g: &GitExec, repo: &Repo, tag: &ResolvedRef, b: &Budget) -> Result<TagDetails, AppError> {
    read_tag_details_with_sig(r, g, repo, tag, b).map(|(details, _)| details)
}

pub(crate) fn read_tag_details_with_sig(r: &Runner, g: &GitExec, repo: &Repo, tag: &ResolvedRef, b: &Budget) -> Result<(TagDetails, Option<SigKind>), AppError> {
    let list = strict_run(r, g, repo, &[
        OsString::from("for-each-ref"),
        OsString::from(RECORD_FORMAT),
        OsString::from_vec(tag.raw.clone()),
    ], &[], DETAILS_CAP, DETAILS_SECONDS, b)?;
    if list.status != 0 || !list.stderr.is_empty() { return Err(strict_failed(&list)); }
    let record = select_record(&list.stdout, tag, repo.format)?;
    let mut warnings = Vec::new();
    let (message, signature) = if record.annotated {
        // Bind the read to the exact object selected above. Reading by refname
        // again could follow a tag move to a different object between the calls.
        let object = strict_run(r, g, repo, &[
            OsString::from("cat-file"),
            OsString::from("tag"),
            OsString::from(record.object.clone()),
        ], &[], DETAILS_CAP, DETAILS_SECONDS, b)?;
        if object.status != 0 || !object.stderr.is_empty() { return Err(strict_failed(&object)); }
        parse_message(&object.stdout)?
    } else {
        // A lightweight tag has no stored message or signature.
        (Vec::new(), None)
    };
    let mut message = String::from_utf8_lossy(&message).into_owned();
    if message.len() > MESSAGE_CAP {
        let mut end = MESSAGE_CAP;
        while !message.is_char_boundary(end) { end -= 1; }
        message.truncate(end);
        warnings.push(Warning { code: "messageTruncated".into(), message: "Tag message truncated to 64 KiB".into() });
    }
    let tagger_email = record.email.strip_prefix(b"<").and_then(|value| value.strip_suffix(b">")).unwrap_or(&record.email);
    let signed = signature.is_some();
    Ok((TagDetails {
        name: super::display_bytes(tag.short.as_encoded_bytes()).0,
        tag_oid: record.object,
        commit_oid: tag.oid.clone(),
        tagger: String::from_utf8_lossy(&record.tagger).into_owned(),
        tagger_email: String::from_utf8_lossy(tagger_email).into_owned(),
        tagger_date: record.date,
        message,
        signed,
        signature: None,
        warnings,
    }, signature))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::RefType;

    fn tag(commit: &str, object: &str) -> ResolvedRef {
        ResolvedRef { raw: b"refs/tags/v1".to_vec(), short: OsString::from("v1"), kind: RefType::Tag, oid: commit.into(), object_oid: object.into() }
    }

    fn record(name: &[u8], object_type: &[u8], object: &str, peeled: Option<&str>) -> Vec<u8> {
        let mut bytes = Vec::new();
        for field in [name, object_type, object.as_bytes()] { bytes.extend_from_slice(field); bytes.push(0); }
        bytes.extend_from_slice(peeled.unwrap_or("").as_bytes()); bytes.push(0);
        bytes.extend_from_slice(if peeled.is_some() { b"commit" } else { b"" }); bytes.push(0);
        bytes.extend_from_slice(b"Fixture\0<fixture@example.invalid>\01700000000\n");
        bytes
    }

    #[test]
    fn exact_ref_record_is_selected_instead_of_a_prefix_child() {
        let commit = "a".repeat(40);
        let tag_oid = "b".repeat(40);
        let mut bytes = record(b"refs/tags/v1/child", b"tag", &"c".repeat(40), Some(&commit));
        bytes.extend_from_slice(&record(b"refs/tags/v1", b"tag", &tag_oid, Some(&commit)));
        let selected = select_record(&bytes, &tag(&commit, &tag_oid), ObjectFormat::Sha1).unwrap();
        assert_eq!(selected.object, tag_oid);
    }

    #[test]
    fn missing_exact_ref_and_wrong_targets_are_rejected() {
        let commit = "a".repeat(40);
        let tag_oid = "b".repeat(40);
        let child = record(b"refs/tags/v1/child", b"tag", &tag_oid, Some(&commit));
        assert_eq!(select_record(&child, &tag(&commit, &tag_oid), ObjectFormat::Sha1).unwrap_err().code, ErrorCode::RepositoryChanged);
        // A lightweight tag stores the commit directly and is a valid record.
        let light = record(b"refs/tags/v1", b"commit", &commit, None);
        assert!(!select_record(&light, &tag(&commit, &commit), ObjectFormat::Sha1).unwrap().annotated);
        let moved_light = record(b"refs/tags/v1", b"commit", &tag_oid, None);
        assert_eq!(select_record(&moved_light, &tag(&commit, &commit), ObjectFormat::Sha1).unwrap_err().code, ErrorCode::RepositoryChanged);
        let moved = record(b"refs/tags/v1", b"tag", &tag_oid, Some(&"c".repeat(40)));
        assert_eq!(select_record(&moved, &tag(&commit, &tag_oid), ObjectFormat::Sha1).unwrap_err().code, ErrorCode::RepositoryChanged);
        let reannotated = record(b"refs/tags/v1", b"tag", &"d".repeat(40), Some(&commit));
        assert_eq!(select_record(&reannotated, &tag(&commit, &tag_oid), ObjectFormat::Sha1).unwrap_err().code, ErrorCode::RepositoryChanged);
    }

    #[test]
    fn raw_message_preserves_nul_and_strips_only_a_trailing_signature() {
        let object = b"object aaaa\ntype commit\ntag v1\ntagger Fixture <f@example.invalid> 1 +0000\n\nbefore\0after\n";
        let (message, signature) = parse_message(object).unwrap();
        assert_eq!(message, b"before\0after");
        assert!(signature.is_none());
        let object = b"object aaaa\ntype commit\ntag v1\ntagger Fixture <f@example.invalid> 1 +0000\n\nprose -----BEGIN PGP SIGNATURE----- line\n\nbody\n\n-----BEGIN PGP SIGNATURE-----\n\nfake\n-----END PGP SIGNATURE-----\n";
        let (message, signature) = parse_message(object).unwrap();
        assert_eq!(message, b"prose -----BEGIN PGP SIGNATURE----- line\n\nbody");
        assert_eq!(signature, Some(SigKind::Other));
    }

    #[test]
    fn ssh_signature_block_is_classified_separately() {
        let object = b"object aaaa\ntype commit\ntag v1\ntagger Fixture <f@example.invalid> 1 +0000\n\nbody\n-----BEGIN SSH SIGNATURE-----\n\nfake\n-----END SSH SIGNATURE-----\n";
        let (message, signature) = parse_message(object).unwrap();
        assert_eq!(message, b"body");
        assert_eq!(signature, Some(SigKind::Ssh));
    }

    #[test]
    fn literal_signature_marker_without_a_trailing_block_is_not_signed() {
        let object = b"object aaaa\ntype commit\ntag v1\ntagger Fixture <f@example.invalid> 1 +0000\n\nprose -----BEGIN PGP SIGNATURE----- line\n";
        let (message, signature) = parse_message(object).unwrap();
        assert_eq!(message, b"prose -----BEGIN PGP SIGNATURE----- line");
        assert!(signature.is_none());
    }
}
