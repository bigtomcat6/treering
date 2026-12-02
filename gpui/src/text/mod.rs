//! Safe inline formatting for commit messages.
//!
//! [`InlineText::parse`] turns a commit message into plain text plus styled
//! spans for GPUI's [`StyledText`]. Supported formatting is deliberately
//! small: bold (`**x**`, `__x__`), italic (`*x*`, `_x_`), inline code
//! (`` `x` ``), `http`/`https` links, and known emoji shortcodes (`:smile:`).
//!
//! The formatter is not a Markdown or HTML interpreter. Unknown shortcodes,
//! unclosed markers and HTML-looking text are shown literally. Content inside
//! an inline code span is never reinterpreted. C0 controls, DEL, C1 controls and
//! Unicode bidirectional formatting characters are replaced with visible
//! characters (newlines are kept as line breaks and tabs become four spaces) so
//! a message cannot inject terminal escapes, reorder the display, or hide text.
//!
//! Parsing is capped at [`MAX_INPUT_BYTES`] and is linear in the input length.
//! A URL candidate cut by the cap is shown as plain text; it becomes a link only
//! when the full input proves the candidate ends at the cap. Links are opened
//! only through [`open_link`], which accepts `http` and `https` URLs without
//! whitespace, controls or bidi formatting controls.

use std::ops::Range;

use gpui::{
    App, ElementId, FontStyle, FontWeight, HighlightStyle, Hsla, InteractiveText, StyledText,
    TextStyle, UnderlineStyle, px, rgba,
};

mod emoji;

/// Maximum number of UTF-8 bytes parsed from an input message.
pub const MAX_INPUT_BYTES: usize = 64 * 1024;

const MAX_SHORTCODE_ALIAS_BYTES: usize = 64;
/// Longest run of trailing punctuation examined past the input cap when deciding
/// whether a URL candidate really ended there. Bounds work outside the capped
/// input while covering ordinary prose punctuation.
const MAX_URL_BOUNDARY_PUNCTUATION: usize = 32;
const CODE_BACKGROUND: u32 = 0x80808024;
const LINK_COLOR: u32 = 0x3b82f6ff;

/// The formatting applied to one span.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub struct InlineFormat {
    /// Strong emphasis, from `**` or `__`.
    pub bold: bool,
    /// Emphasis, from `*` or `_`.
    pub italic: bool,
    /// Inline code, from backticks.
    pub code: bool,
}

/// A contiguous run of rendered text with one format and optional link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InlineSpan {
    /// Byte range in [`InlineText::text`].
    pub range: Range<usize>,
    /// Formatting applied to the whole range.
    pub format: InlineFormat,
    /// The `http`/`https` URL when this span is a link.
    pub link: Option<String>,
}

/// A parsed commit message ready for GPUI text rendering.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct InlineText {
    text: String,
    spans: Vec<InlineSpan>,
}

impl InlineText {
    /// Format at most [`MAX_INPUT_BYTES`] of `source`.
    pub fn parse(source: &str) -> Self {
        let cut = truncate_to_char_boundary(source, MAX_INPUT_BYTES);
        // The text just past the cap decides whether a URL candidate that
        // reaches the cap is complete or was cut in half.
        let remainder = (cut.len() < source.len()).then(|| &source[cut.len()..]);
        let tokens = tokenize(cut, remainder);
        build(tokens)
    }

    /// The rendered text, with markers removed and controls made visible.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// The styled runs covering [`Self::text`].
    pub fn spans(&self) -> &[InlineSpan] {
        &self.spans
    }

    /// Whether the rendered text is empty.
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Build a [`StyledText`] element using `default_style` for plain runs.
    pub fn styled_text(&self, default_style: &TextStyle) -> StyledText {
        StyledText::new(self.text.clone()).with_default_highlights(default_style, self.highlights())
    }

    /// Build a clickable text element. Clicking a link calls [`open_link`].
    pub fn element(&self, id: impl Into<ElementId>, default_style: &TextStyle) -> InteractiveText {
        let mut ranges = Vec::new();
        let mut links = Vec::new();
        for span in &self.spans {
            if let Some(link) = &span.link {
                ranges.push(span.range.clone());
                links.push(link.clone());
            }
        }
        InteractiveText::new(id, self.styled_text(default_style)).on_click(
            ranges,
            move |index, _window, cx| {
                if let Some(url) = links.get(index) {
                    open_link(cx, url);
                }
            },
        )
    }

    fn highlights(&self) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut highlights = Vec::new();
        for span in &self.spans {
            let mut style = HighlightStyle::default();
            let mut styled = false;
            if span.format.bold {
                style.font_weight = Some(FontWeight::BOLD);
                styled = true;
            }
            if span.format.italic {
                style.font_style = Some(FontStyle::Italic);
                styled = true;
            }
            if span.format.code {
                style.background_color = Some(Hsla::from(rgba(CODE_BACKGROUND)));
                styled = true;
            }
            if span.link.is_some() {
                let color = Hsla::from(rgba(LINK_COLOR));
                style.color = Some(color);
                style.underline = Some(UnderlineStyle {
                    thickness: px(1.0),
                    color: Some(color),
                    wavy: false,
                });
                styled = true;
            }
            if styled {
                highlights.push((span.range.clone(), style));
            }
        }
        highlights
    }
}

/// Open a link with GPUI, accepting only `http` and `https`.
///
/// Returns `false` without opening anything for every other scheme. The parser
/// never produces those links; this check also protects callers that build a
/// link span themselves.
pub fn open_link(cx: &mut App, url: &str) -> bool {
    if !is_http_url(url) {
        return false;
    }
    cx.open_url(url);
    true
}

/// Whether `url` is a non-empty `http://` or `https://` URL without whitespace,
/// C0/C1 controls or Unicode bidirectional formatting characters.
///
/// Bidi controls (U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069) are
/// rejected even though they are not ASCII controls, because they can visually
/// reorder a displayed URL and make the activated destination differ from what
/// the user reads. The parser already replaces them with visible symbols in
/// rendered text; this check keeps the activation path consistent.
pub fn is_http_url(url: &str) -> bool {
    if url.chars().any(|character| {
        character.is_whitespace() || character.is_control() || is_bidi_control(character)
    }) {
        return false;
    }
    let rest = if url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    {
        &url[7..]
    } else if url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        &url[8..]
    } else {
        return false;
    };
    !rest.is_empty()
}

fn is_bidi_control(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'   // ARABIC LETTER MARK
        | '\u{200E}' // LEFT-TO-RIGHT MARK
        | '\u{200F}' // RIGHT-TO-LEFT MARK
        | '\u{202A}' // LEFT-TO-RIGHT EMBEDDING
        | '\u{202B}' // RIGHT-TO-LEFT EMBEDDING
        | '\u{202C}' // POP DIRECTIONAL FORMATTING
        | '\u{202D}' // LEFT-TO-RIGHT OVERRIDE
        | '\u{202E}' // RIGHT-TO-LEFT OVERRIDE
        | '\u{2066}' // LEFT-TO-RIGHT ISOLATE
        | '\u{2067}' // RIGHT-TO-LEFT ISOLATE
        | '\u{2068}' // FIRST STRONG ISOLATE
        | '\u{2069}' // POP DIRECTIONAL ISOLATE
    )
}

fn truncate_to_char_boundary(source: &str, limit: usize) -> &str {
    if source.len() <= limit {
        return source;
    }
    let mut end = limit;
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    &source[..end]
}

#[derive(Clone, Copy, Debug)]
struct Delimiter {
    character: char,
    len: usize,
    can_open: bool,
    can_close: bool,
    open_bold: usize,
    open_italic: usize,
    close_bold: usize,
    close_italic: usize,
}

#[derive(Debug)]
enum Token {
    Text(String),
    Link { url: String },
    Code(String),
    Delimiter(Delimiter),
}

fn tokenize(source: &str, remainder: Option<&str>) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut position = 0;
    while position < source.len() {
        let character = source[position..].chars().next().expect("valid position");
        match character {
            '`' => position = tokenize_code(source, position, &mut tokens),
            ':' => position = tokenize_shortcode(source, position, &mut tokens),
            '*' | '_' => position = tokenize_delimiter(source, position, &mut tokens),
            'h' | 'H' => {
                if let Some(scan) = scan_url(source, position) {
                    // A URL candidate that contains a bidi control is never a
                    // link: its destination would hide behind the visible text.
                    // The byte cap can also land inside a URL candidate. Only
                    // link a candidate that is proven complete: either it ended
                    // inside the cut, or the character just past the cap
                    // terminates a URL (whitespace, control, or quote).
                    // Otherwise show the whole raw candidate literally instead
                    // of opening a destination that differs from the input.
                    let cut_inside_candidate = scan.raw_end == source.len()
                        && remainder.is_some_and(|remainder| !starts_url_terminator(remainder));
                    if scan.has_bidi_control || cut_inside_candidate {
                        append_text(&mut tokens, &clean_text(&source[position..scan.raw_end]));
                        position = scan.raw_end;
                    } else {
                        let url = source[position..scan.end].to_string();
                        tokens.push(Token::Link { url });
                        position = scan.end;
                    }
                } else {
                    position = tokenize_literal_char(source, position, &mut tokens);
                }
            }
            _ => position = tokenize_literal_char(source, position, &mut tokens),
        }
    }
    tokens
}

/// Whether the text just past the byte cap proves that a URL candidate ended at
/// the cap. Whitespace, controls and quotes terminate a candidate outright;
/// trailing punctuation that would be trimmed from a candidate also proves it
/// is complete when followed by one of those or by the end of input. Bidi
/// controls are intentionally not a terminator here: a candidate containing one
/// is rejected rather than linked. The punctuation lookahead is bounded because
/// the byte cap must also bound the work.
fn starts_url_terminator(remainder: &str) -> bool {
    let mut characters = remainder.chars();
    for _ in 0..=MAX_URL_BOUNDARY_PUNCTUATION {
        match characters.next() {
            None => return true,
            Some(character)
                if character.is_whitespace()
                    || character.is_control()
                    || matches!(character, '<' | '>' | '"' | '\'' | '`') =>
            {
                return true;
            }
            Some(character) if is_url_trailing_punctuation(character) => {}
            Some(_) => return false,
        }
    }
    false
}

/// Punctuation that [`scan_url`] always removes from the end of a candidate.
fn is_url_trailing_punctuation(character: char) -> bool {
    matches!(
        character,
        '.' | ','
            | ';'
            | ':'
            | '!'
            | '?'
            | '*'
            | '_'
            | '~'
            | '\''
            | '"'
            | '`'
            | '。'
            | '、'
            | '，'
            | '．'
            | '…'
            | '！'
            | '？'
            | '；'
            | '：'
    )
}

fn tokenize_literal_char(source: &str, position: usize, tokens: &mut Vec<Token>) -> usize {
    let character = source[position..].chars().next().expect("valid position");
    let next = source[position + character.len_utf8()..].chars().next();
    let mut literal = String::new();
    push_visible(&mut literal, character, next);
    append_text(tokens, &literal);
    position + character.len_utf8()
}

fn tokenize_code(source: &str, position: usize, tokens: &mut Vec<Token>) -> usize {
    let content_start = position + 1;
    if let Some(offset) = source[content_start..].find('`') {
        let content_end = content_start + offset;
        tokens.push(Token::Code(clean_text(&source[content_start..content_end])));
        content_end + 1
    } else {
        append_text(tokens, "`");
        position + 1
    }
}

fn tokenize_shortcode(source: &str, position: usize, tokens: &mut Vec<Token>) -> usize {
    match scan_shortcode(source, position) {
        Some(Shortcode::Known(glyph, end)) => {
            append_text(tokens, glyph);
            end
        }
        Some(Shortcode::Unknown(end)) => {
            append_text(tokens, &source[position..end]);
            end
        }
        None => {
            append_text(tokens, ":");
            position + 1
        }
    }
}

enum Shortcode {
    Known(&'static str, usize),
    Unknown(usize),
}

fn scan_shortcode(source: &str, position: usize) -> Option<Shortcode> {
    let start = position + 1;
    let mut end = start;
    while end < source.len() && end - start <= MAX_SHORTCODE_ALIAS_BYTES {
        let character = source[end..].chars().next().expect("valid position");
        if character == ':' {
            let alias = &source[start..end];
            if alias.is_empty() {
                return Some(Shortcode::Unknown(end + 1));
            }
            return match emoji::lookup(alias) {
                Some(glyph) => Some(Shortcode::Known(glyph, end + 1)),
                None => Some(Shortcode::Unknown(end + 1)),
            };
        }
        if !(character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '+')) {
            return None;
        }
        end += character.len_utf8();
    }
    None
}

fn tokenize_delimiter(source: &str, position: usize, tokens: &mut Vec<Token>) -> usize {
    let character = source[position..].chars().next().expect("valid position");
    let mut end = position + character.len_utf8();
    while end < source.len() {
        let next = source[end..].chars().next().expect("valid position");
        if next != character {
            break;
        }
        end += next.len_utf8();
    }

    let previous = source[..position].chars().next_back();
    let next = source[end..].chars().next();
    let can_open = next.is_some_and(|next| !next.is_whitespace());
    let can_close = previous.is_some_and(|previous| !previous.is_whitespace());
    let intraword_underscore = character == '_'
        && can_open
        && can_close
        && previous.is_some_and(char::is_alphanumeric)
        && next.is_some_and(char::is_alphanumeric);

    if intraword_underscore || (!can_open && !can_close) {
        append_text(tokens, &source[position..end]);
    } else {
        tokens.push(Token::Delimiter(Delimiter {
            character,
            len: end - position,
            can_open,
            can_close,
            open_bold: 0,
            open_italic: 0,
            close_bold: 0,
            close_italic: 0,
        }));
    }
    end
}

fn append_text(tokens: &mut Vec<Token>, value: &str) {
    if value.is_empty() {
        return;
    }
    match tokens.last_mut() {
        Some(Token::Text(text)) => text.push_str(value),
        _ => tokens.push(Token::Text(value.to_string())),
    }
}

fn clean_text(source: &str) -> String {
    let mut cleaned = String::with_capacity(source.len());
    let mut characters = source.chars().peekable();
    while let Some(character) = characters.next() {
        push_visible(&mut cleaned, character, characters.peek().copied());
    }
    cleaned
}

fn push_visible(output: &mut String, character: char, next: Option<char>) {
    match character {
        '\n' => output.push('\n'),
        '\r' if next == Some('\n') => {}
        '\r' => output.push('\n'),
        '\t' => output.push_str("    "),
        character if character.is_control() => {
            let code = character as u32;
            if code < 0x20 {
                output.push(char::from_u32(0x2400 + code).expect("control picture"));
            } else if code == 0x7f {
                output.push('\u{2421}');
            } else {
                output.push('\u{fffd}');
            }
        }
        // Bidi formatting characters are not ASCII controls but can reorder
        // displayed text and hide a URL's true destination. Show them as the
        // replacement character so they remain visible in every rendered path.
        character if is_bidi_control(character) => output.push('\u{fffd}'),
        character => output.push(character),
    }
}

#[derive(Clone, Copy)]
struct UrlScan {
    /// The end of the link after trailing punctuation is removed.
    end: usize,
    /// The end of the raw candidate before trailing punctuation is removed.
    raw_end: usize,
    /// A bidi control appeared inside the candidate. The text still renders,
    /// but it must never become a link whose destination contains hidden
    /// directional formatting.
    has_bidi_control: bool,
}

fn scan_url(source: &str, position: usize) -> Option<UrlScan> {
    let previous = source[..position].chars().next_back();
    if previous.is_some_and(char::is_alphanumeric) {
        return None;
    }

    let scheme_len = if source[position..]
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        8
    } else if source[position..]
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    {
        7
    } else {
        return None;
    };

    let mut raw_end = position + scheme_len;
    let mut has_bidi_control = false;
    while raw_end < source.len() {
        let character = source[raw_end..].chars().next().expect("valid position");
        if character.is_whitespace()
            || character.is_control()
            || matches!(character, '<' | '>' | '"' | '\'' | '`')
        {
            break;
        }
        has_bidi_control |= is_bidi_control(character);
        raw_end += character.len_utf8();
    }
    let mut end = raw_end;

    let mut parentheses = 0i32;
    let mut brackets = 0i32;
    let mut braces = 0i32;
    for character in source[position..end].chars() {
        match character {
            '(' => parentheses += 1,
            ')' => parentheses -= 1,
            '（' => parentheses += 1,
            '）' => parentheses -= 1,
            '[' => brackets += 1,
            ']' => brackets -= 1,
            '［' => brackets += 1,
            '］' => brackets -= 1,
            '{' => braces += 1,
            '}' => braces -= 1,
            '｛' => braces += 1,
            '｝' => braces -= 1,
            _ => {}
        }
    }

    loop {
        let Some(last) = source[..end].chars().next_back() else {
            break;
        };
        let trim = match last {
            character if is_url_trailing_punctuation(character) => true,
            ')' if parentheses < 0 => {
                parentheses += 1;
                true
            }
            '）' if parentheses < 0 => {
                parentheses += 1;
                true
            }
            ']' if brackets < 0 => {
                brackets += 1;
                true
            }
            '］' if brackets < 0 => {
                brackets += 1;
                true
            }
            '}' if braces < 0 => {
                braces += 1;
                true
            }
            '｝' if braces < 0 => {
                braces += 1;
                true
            }
            _ => false,
        };
        if !trim {
            break;
        }
        end -= last.len_utf8();
    }

    let rest = &source[position + scheme_len..end];
    if rest.is_empty() || !rest.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(UrlScan {
        end,
        raw_end,
        has_bidi_control,
    })
}

#[derive(Clone, Copy)]
struct OpenRun {
    token: usize,
    remaining: usize,
}

fn match_delimiters(tokens: &mut [Token]) {
    let mut asterisks: Vec<OpenRun> = Vec::new();
    let mut underscores: Vec<OpenRun> = Vec::new();

    for index in 0..tokens.len() {
        let delimiter = match &tokens[index] {
            Token::Delimiter(delimiter) => *delimiter,
            _ => continue,
        };
        let mut remaining = delimiter.len;

        if delimiter.can_close {
            while remaining > 0 {
                // The nearest opener of this character is always the top of
                // that character's stack.
                let opener = if delimiter.character == '*' {
                    asterisks.last()
                } else {
                    underscores.last()
                };
                let Some(opener) = opener else {
                    break;
                };
                // Pair two markers as bold when both runs can supply two.
                // A single remaining marker may close a single-marker run, but
                // it must not take one marker out of a `**` run: that would
                // turn `**Fix typo* today**` into broken italic and leave the
                // intended bold unclosed. Leaving it literal keeps the outer
                // bold pair intact. Triple-marker runs still pair both bold
                // and italic because the two-marker step runs first.
                if remaining == 1 && opener.remaining >= 2 {
                    break;
                }
                let open_token = opener.token;
                let opener_remaining = opener.remaining;

                // Openers nested inside the matched one cannot pair with a
                // later closer without crossing it, so discard them. This is
                // the same rule as the previous single-stack matcher and keeps
                // the match linear: each run is popped at most once.
                let other = if delimiter.character == '*' {
                    &mut underscores
                } else {
                    &mut asterisks
                };
                while other.last().is_some_and(|run| run.token > open_token) {
                    other.pop();
                }

                let used = if remaining >= 2 && opener_remaining >= 2 {
                    2
                } else {
                    1
                };
                if let Token::Delimiter(opening) = &mut tokens[open_token] {
                    if used == 2 {
                        opening.open_bold += 1;
                    } else {
                        opening.open_italic += 1;
                    }
                }
                if let Token::Delimiter(closing) = &mut tokens[index] {
                    if used == 2 {
                        closing.close_bold += 1;
                    } else {
                        closing.close_italic += 1;
                    }
                }
                let open = if delimiter.character == '*' {
                    &mut asterisks
                } else {
                    &mut underscores
                };
                let opener = open.last_mut().expect("opener matched above");
                opener.remaining -= used;
                remaining -= used;
                if opener.remaining == 0 {
                    open.pop();
                }
            }
        }

        if remaining > 0 && delimiter.can_open {
            if delimiter.character == '*' {
                asterisks.push(OpenRun {
                    token: index,
                    remaining,
                });
            } else {
                underscores.push(OpenRun {
                    token: index,
                    remaining,
                });
            }
        }
    }
}

fn build(mut tokens: Vec<Token>) -> InlineText {
    match_delimiters(&mut tokens);

    let mut text = String::new();
    let mut spans = Vec::new();
    let mut bold_depth = 0usize;
    let mut italic_depth = 0usize;

    for token in tokens {
        match token {
            Token::Delimiter(delimiter) => {
                bold_depth = bold_depth.saturating_sub(delimiter.close_bold);
                italic_depth = italic_depth.saturating_sub(delimiter.close_italic);

                let used = 2 * delimiter.open_bold
                    + delimiter.open_italic
                    + 2 * delimiter.close_bold
                    + delimiter.close_italic;
                let literal = delimiter.len.saturating_sub(used);
                if literal > 0 {
                    let markers: String =
                        std::iter::repeat_n(delimiter.character, literal).collect();
                    push_span(
                        &mut text,
                        &mut spans,
                        &markers,
                        format(bold_depth, italic_depth, false),
                        None,
                    );
                }

                bold_depth += delimiter.open_bold;
                italic_depth += delimiter.open_italic;
            }
            Token::Text(value) => push_span(
                &mut text,
                &mut spans,
                &value,
                format(bold_depth, italic_depth, false),
                None,
            ),
            Token::Code(value) => push_span(
                &mut text,
                &mut spans,
                &value,
                format(bold_depth, italic_depth, true),
                None,
            ),
            Token::Link { url } => push_span(
                &mut text,
                &mut spans,
                &url,
                format(bold_depth, italic_depth, false),
                Some(url.clone()),
            ),
        }
    }

    InlineText { text, spans }
}

fn format(bold: usize, italic: usize, code: bool) -> InlineFormat {
    InlineFormat {
        bold: bold > 0,
        italic: italic > 0,
        code,
    }
}

fn push_span(
    text: &mut String,
    spans: &mut Vec<InlineSpan>,
    value: &str,
    format: InlineFormat,
    link: Option<String>,
) {
    if value.is_empty() {
        return;
    }
    let start = text.len();
    text.push_str(value);
    let end = text.len();
    if let Some(previous) = spans.last_mut()
        && previous.range.end == start
        && previous.format == format
        && previous.link == link
    {
        previous.range.end = end;
        return;
    }
    spans.push(InlineSpan {
        range: start..end,
        format,
        link,
    });
}
