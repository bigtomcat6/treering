//! Display-only splitter for the unified patches returned by core.
//!
//! This mirrors the reference TypeScript diff implementation: hunk membership
//! is driven by the header
//! counts, so a multi-section patch (a type change is a delete section followed
//! by a create section) keeps later headers as metadata, while content that
//! merely starts with `---`/`+++` stays content. The parser never interprets a
//! path or asks Git anything.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LineKind {
    Meta,
    Hunk,
    Context,
    Add,
    Del,
    NoNewline,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffLine {
    pub kind: LineKind,
    pub text: String,
    pub old_no: Option<u64>,
    pub new_no: Option<u64>,
}

fn count(value: &str) -> Option<u64> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// Parses the `@@ -old[,count] +new[,count] @@` header. An omitted count is 1.
fn hunk_header(text: &str) -> Option<(u64, u64, u64, u64)> {
    if !text.starts_with("@@") {
        return None;
    }
    let rest = text.strip_prefix("@@ -")?;
    let (old, rest) = rest.split_once(' ')?;
    let rest = rest.strip_prefix('+')?;
    let (new, rest) = rest.split_once(' ')?;
    if !rest.starts_with("@@") {
        return None;
    }
    let split_count = |value: &str| -> Option<(u64, u64)> {
        match value.split_once(',') {
            Some((start, value)) => Some((count(start)?, count(value)?)),
            None => Some((count(value)?, 1)),
        }
    };
    let (old_start, old_count) = split_count(old)?;
    let (new_start, new_count) = split_count(new)?;
    Some((old_start, old_count, new_start, new_count))
}

pub(super) fn parse_patch(patch: &str) -> Vec<DiffLine> {
    if patch.is_empty() {
        return Vec::new();
    }
    let mut raw = patch.split('\n').collect::<Vec<_>>();
    if raw.last() == Some(&"") {
        raw.pop();
    }
    let mut out = Vec::new();
    let mut old_no = 0u64;
    let mut new_no = 0u64;
    let mut old_left = 0u64;
    let mut new_left = 0u64;
    let mut after_content = false;
    fn push(
        out: &mut Vec<DiffLine>,
        after: &mut bool,
        kind: LineKind,
        text: &str,
        old: Option<u64>,
        next: Option<u64>,
    ) {
        out.push(DiffLine {
            kind,
            text: text.to_string(),
            old_no: old,
            new_no: next,
        });
        *after = matches!(
            kind,
            LineKind::Context | LineKind::Add | LineKind::Del | LineKind::NoNewline
        );
    }
    for text in raw {
        if text.starts_with('\\') && (old_left > 0 || new_left > 0 || after_content) {
            push(
                &mut out,
                &mut after_content,
                LineKind::NoNewline,
                text,
                None,
                None,
            );
            continue;
        }
        if old_left > 0 || new_left > 0 {
            // `diff.suppressBlankEmpty=true` prints a blank context line without
            // the leading space; it still consumes one old and one new line.
            if (text.starts_with(' ') || text.is_empty()) && old_left > 0 && new_left > 0 {
                old_left -= 1;
                new_left -= 1;
                push(
                    &mut out,
                    &mut after_content,
                    LineKind::Context,
                    text,
                    Some(old_no),
                    Some(new_no),
                );
                old_no = old_no.saturating_add(1);
                new_no = new_no.saturating_add(1);
                continue;
            }
            if text.starts_with('-') && old_left > 0 {
                old_left -= 1;
                push(
                    &mut out,
                    &mut after_content,
                    LineKind::Del,
                    text,
                    Some(old_no),
                    None,
                );
                old_no = old_no.saturating_add(1);
                continue;
            }
            if text.starts_with('+') && new_left > 0 {
                new_left -= 1;
                push(
                    &mut out,
                    &mut after_content,
                    LineKind::Add,
                    text,
                    None,
                    Some(new_no),
                );
                new_no = new_no.saturating_add(1);
                continue;
            }
            // A new header (or a truncated section) ends the hunk.
            old_left = 0;
            new_left = 0;
        }
        if let Some((old_start, old_count, new_start, new_count)) = hunk_header(text) {
            old_no = old_start;
            new_no = new_start;
            old_left = old_count;
            new_left = new_count;
            push(
                &mut out,
                &mut after_content,
                LineKind::Hunk,
                text,
                None,
                None,
            );
        } else {
            push(
                &mut out,
                &mut after_content,
                LineKind::Meta,
                text,
                None,
                None,
            );
        }
    }
    out
}
