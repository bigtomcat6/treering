//! Behavioural coverage for the inline commit-message formatter.
//!
//! These tests render and click through the public `treering::text` API, not
//! through its tokenizer, so they describe what a reader sees.

use std::time::{Duration, Instant};

use gpui::{
    Context, IntoElement, Modifiers, Render, TestAppContext, TextStyle, Window, div, point,
    prelude::*, px,
};
use treering::text::{InlineFormat, InlineText, MAX_INPUT_BYTES, is_http_url, open_link};

fn format(bold: bool, italic: bool, code: bool) -> InlineFormat {
    InlineFormat { bold, italic, code }
}

const PLAIN: InlineFormat = InlineFormat {
    bold: false,
    italic: false,
    code: false,
};

fn runs(input: &str) -> Vec<(String, InlineFormat, Option<String>)> {
    let inline = InlineText::parse(input);
    inline
        .spans()
        .iter()
        .map(|span| {
            (
                inline.text()[span.range.clone()].to_string(),
                span.format,
                span.link.clone(),
            )
        })
        .collect()
}

fn rendered(input: &str) -> String {
    InlineText::parse(input).text().to_string()
}

#[test]
fn plain_text_and_html_look_alike_are_literal() {
    let input = "plain <b>not bold</b> & text";
    let inline = InlineText::parse(input);
    assert_eq!(inline.text(), input);
    assert_eq!(inline.spans(), &[span(0..input.len(), PLAIN, None)]);
}

#[test]
fn bold_italic_and_nested_emphasis_keep_their_ranges() {
    let input = "**bold *both*** and __strong _em___";
    assert_eq!(rendered(input), "bold both and strong em");
    assert_eq!(
        runs(input),
        vec![
            ("bold ".to_string(), format(true, false, false), None),
            ("both".to_string(), format(true, true, false), None),
            (" and ".to_string(), PLAIN, None),
            ("strong ".to_string(), format(true, false, false), None),
            ("em".to_string(), format(true, true, false), None),
        ]
    );
}

#[test]
fn unclosed_markers_stay_visible() {
    assert_eq!(rendered("**bold _italic"), "**bold _italic");
    assert_eq!(
        runs("**bold _italic"),
        vec![("**bold _italic".to_string(), PLAIN, None)]
    );

    assert_eq!(rendered("**bold *italic*"), "**bold italic");
    assert_eq!(
        runs("**bold *italic*"),
        vec![
            ("**bold ".to_string(), PLAIN, None),
            ("italic".to_string(), format(false, true, false), None),
        ]
    );

    assert_eq!(rendered("`unclosed"), "`unclosed");
    assert_eq!(
        runs("`unclosed"),
        vec![("`unclosed".to_string(), PLAIN, None)]
    );
}

#[test]
fn inline_code_suppresses_formatting_links_and_shortcodes() {
    let input = "`**not bold** https://example.com :smile:` and **bold**";
    assert_eq!(
        rendered(input),
        "**not bold** https://example.com :smile: and bold"
    );
    assert_eq!(
        runs(input),
        vec![
            (
                "**not bold** https://example.com :smile:".to_string(),
                format(false, false, true),
                None,
            ),
            (" and ".to_string(), PLAIN, None),
            ("bold".to_string(), format(true, false, false), None),
        ]
    );
}

#[test]
fn links_are_http_only_and_drop_trailing_punctuation() {
    let input = "See https://example.com/docs, (https://example.com/a_(b)).";
    assert_eq!(
        rendered(input),
        "See https://example.com/docs, (https://example.com/a_(b))."
    );
    assert_eq!(
        runs(input),
        vec![
            ("See ".to_string(), PLAIN, None),
            (
                "https://example.com/docs".to_string(),
                PLAIN,
                Some("https://example.com/docs".to_string()),
            ),
            (", (".to_string(), PLAIN, None),
            (
                "https://example.com/a_(b)".to_string(),
                PLAIN,
                Some("https://example.com/a_(b)".to_string()),
            ),
            (").".to_string(), PLAIN, None),
        ]
    );

    assert_eq!(
        runs("ftp://example.com javascript:alert(1) mailto:a@b http://ok.example"),
        vec![
            (
                "ftp://example.com javascript:alert(1) mailto:a@b ".to_string(),
                PLAIN,
                None,
            ),
            (
                "http://ok.example".to_string(),
                PLAIN,
                Some("http://ok.example".to_string()),
            ),
        ]
    );
}

#[test]
fn links_inside_emphasis_keep_their_format() {
    let url = "https://example.com/path";
    assert_eq!(
        runs(&format!("_{url}_ and **{url}**")),
        vec![
            (
                url.to_string(),
                format(false, true, false),
                Some(url.to_string()),
            ),
            (" and ".to_string(), PLAIN, None),
            (
                url.to_string(),
                format(true, false, false),
                Some(url.to_string()),
            ),
        ]
    );
}

#[test]
fn control_characters_become_visible_and_line_breaks_survive() {
    let input = "a\u{0}b\u{1b}[31m\tc\r\nnext\rlast\u{85}";
    let inline = InlineText::parse(input);
    assert_eq!(inline.text(), "a␀b␛[31m    c\nnext\nlast�");
    assert!(
        !inline
            .text()
            .chars()
            .any(|character| character.is_control() && character != '\n'),
        "only the line break may remain as a control character: {:?}",
        inline.text()
    );
    assert_eq!(inline.spans(), &[span(0..inline.text().len(), PLAIN, None)]);
}

#[test]
fn known_shortcodes_expand_and_unknown_ones_stay_literal() {
    assert_eq!(rendered(":unknown: :smile: :+1:"), ":unknown: 😄 👍");
    assert_eq!(rendered(":unknown:smile:"), ":unknown:smile:");
    assert_eq!(runs(":smile:"), vec![("😄".to_string(), PLAIN, None)]);
}

#[test]
fn input_is_capped_at_64_kib_without_splitting_utf8() {
    let ascii = "a".repeat(MAX_INPUT_BYTES + 100);
    assert_eq!(InlineText::parse(&ascii).text().len(), MAX_INPUT_BYTES);

    let unicode = "é".repeat(MAX_INPUT_BYTES);
    let parsed = InlineText::parse(&unicode);
    assert!(parsed.text().len() <= MAX_INPUT_BYTES);
    assert!(parsed.text().is_char_boundary(parsed.text().len()));
}

#[test]
fn sixty_four_kib_inputs_finish_in_linear_time() {
    let patterns = [
        "**a** ".to_string(),
        "**bold `code` https://example.com/x, :smile: ".to_string(),
        "*".to_string(),
    ];
    let mut inputs = Vec::new();
    for pattern in patterns {
        let mut input = pattern.repeat(MAX_INPUT_BYTES / pattern.len() + 1);
        input.truncate(MAX_INPUT_BYTES);
        inputs.push(input);
    }

    let started = Instant::now();
    for input in &inputs {
        let parsed = InlineText::parse(input);
        assert!(!parsed.text().is_empty());
        let _ = parsed.styled_text(&TextStyle::default());
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "three capped inputs took {:?}",
        started.elapsed()
    );
}

#[test]
fn parsing_needs_no_saved_environment_state() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = std::env::temp_dir().join(format!(
        "treering-inline-text-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("create fresh directory");

    let inline = InlineText::parse("**:smile:**");
    assert_eq!(inline.text(), "😄");
    assert_eq!(
        inline.spans(),
        &[span(0.."😄".len(), format(true, false, false), None)]
    );
    assert_eq!(
        std::fs::read_dir(&root)
            .expect("read fresh directory")
            .count(),
        0,
        "formatting must not write saved data"
    );

    std::fs::remove_dir_all(root).expect("remove fresh directory");
}

#[test]
fn only_http_urls_are_allowed_for_activation() {
    assert!(is_http_url("https://example.com"));
    assert!(is_http_url("HTTP://example.com"));
    assert!(!is_http_url("javascript:alert(1)"));
    assert!(!is_http_url("file:///tmp/example"));
    assert!(!is_http_url("https://example.com/\nnext"));
    assert!(!is_http_url("https://"));
}

struct InlineTextView {
    inline: InlineText,
}

impl Render for InlineTextView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .debug_selector(|| "inline-text-fixture".to_string())
            .w(px(420.0))
            .h(px(24.0))
            .child(
                self.inline
                    .element("inline-text-link", &TextStyle::default()),
            )
    }
}

#[gpui::test]
fn clicking_a_link_uses_cx_open_url(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| InlineTextView {
        inline: InlineText::parse("https://example.com/docs"),
    });
    assert_eq!(
        view.read_with(cx, |view, _| view.inline.text().to_string()),
        "https://example.com/docs"
    );
    let bounds = cx
        .debug_bounds("inline-text-fixture")
        .expect("inline text must render");
    cx.simulate_click(
        point(bounds.origin.x + px(8.0), bounds.origin.y + px(10.0)),
        Modifiers::none(),
    );
    cx.run_until_parked();
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/docs"));
}

#[gpui::test]
fn non_http_links_are_never_opened(cx: &mut TestAppContext) {
    assert!(!cx.update(|cx| open_link(cx, "javascript:alert(1)")));
    assert_eq!(cx.opened_url(), None);
    assert!(cx.update(|cx| open_link(cx, "https://example.com")));
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com"));
}

fn span(
    range: std::ops::Range<usize>,
    format: InlineFormat,
    link: Option<String>,
) -> treering::text::InlineSpan {
    treering::text::InlineSpan {
        range,
        format,
        link,
    }
}
