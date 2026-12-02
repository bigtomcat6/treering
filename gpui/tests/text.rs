//! Behavioural coverage for the inline commit-message formatter.
//!
//! These tests render and click through the public `treering::text` API, not
//! through its tokenizer, so they describe what a reader sees.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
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

const FRESH_ENV_CHILD: &str = "TREERING_TEXT_FRESH_ENV_CHILD";
const FRESH_ENV_TEST: &str = "parsing_needs_no_saved_environment_state";

/// Run the fresh-environment test only in a child process started with an
/// isolated HOME, XDG_DATA_HOME and TMPDIR. The parent process acts only as a
/// launcher so parallel tests cannot observe the changed environment.
fn fresh_environment_child() -> bool {
    if std::env::var_os(FRESH_ENV_CHILD).is_some() {
        return true;
    }

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let root = loop {
        let path = std::env::temp_dir().join(format!(
            "treering-inline-text-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => break path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create isolated formatting root: {error}"),
        }
    };
    let home = root.join("home");
    let data = root.join("data");
    let tmp = root.join("tmp");
    for directory in [&home, &data, &tmp] {
        std::fs::create_dir(directory).expect("create isolated formatting directory");
    }

    let output = Command::new(std::env::current_exe().expect("current test executable"))
        .args(["--exact", FRESH_ENV_TEST, "--test-threads=1", "--nocapture"])
        .env(FRESH_ENV_CHILD, "1")
        .env("HOME", &home)
        .env("XDG_DATA_HOME", &data)
        .env("TMPDIR", &tmp)
        .env_remove("TREERING_DATA_DIR")
        .output()
        .expect("spawn isolated formatting test");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = std::fs::remove_dir_all(&root);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "isolated formatting test failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    false
}

/// The application data directory the child process would actually use, so the
/// fresh-environment case checks the real saved-data location and not an
/// unused scratch directory.
fn app_data_dir(home: &Path, data: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let _ = data;
        home.join("Library")
            .join("Application Support")
            .join("io.github.bigtomcat6.treering")
    }
    #[cfg(target_os = "linux")]
    {
        let _ = home;
        data.join("io.github.bigtomcat6.treering")
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (home, data);
        PathBuf::new()
    }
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
fn bidi_controls_are_visible_and_never_become_a_link() {
    let input = "a\u{202E}b\u{2066}c\u{200F}d";
    let inline = InlineText::parse(input);
    assert_eq!(inline.text(), "a�b�c�d");
    assert!(
        !inline.text().chars().any(|character| matches!(
            character,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        )),
        "hidden directional controls must not survive rendering: {:?}",
        inline.text()
    );

    let code = InlineText::parse("`a\u{202D}b`");
    assert_eq!(code.text(), "a�b");
    assert_eq!(
        code.spans(),
        &[span(0..code.text().len(), format(false, false, true), None)]
    );

    let url = "https://example.com/\u{202E}evil.example";
    let inline = InlineText::parse(url);
    assert_eq!(inline.text(), "https://example.com/�evil.example");
    assert!(
        inline.spans().iter().all(|span| span.link.is_none()),
        "a URL containing a bidi control must stay plain: {:?}",
        inline.spans()
    );
    assert!(!is_http_url(url));
}

#[test]
fn unsafe_urls_keep_surrounding_emphasis_without_linking_any_part() {
    assert_eq!(
        runs(
            "**https://example.com/\u{202e}https://example.org** and _https://example.com/\u{2066}path_"
        ),
        vec![
            (
                "https://example.com/�https://example.org".to_string(),
                format(true, false, false),
                None,
            ),
            (" and ".to_string(), PLAIN, None),
            (
                "https://example.com/�path".to_string(),
                format(false, true, false),
                None,
            ),
        ]
    );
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
fn byte_cap_never_changes_a_url_destination() {
    let url = "https://example.com/docs";
    let prefix = " ".repeat(MAX_INPUT_BYTES - url.len());

    // The URL ends exactly at the cap and the full input resumes with a space,
    // so the destination is proven complete and must stay a link.
    let input = format!("{prefix}{url} tail");
    let inline = InlineText::parse(&input);
    assert_eq!(inline.text(), format!("{prefix}{url}"));
    assert_eq!(
        inline.spans().last().and_then(|span| span.link.clone()),
        Some(url.to_string()),
        "a complete URL ending at the cap must remain a link"
    );

    // The same bytes reach the cap, but the full input continues the URL.
    // Opening the cut prefix would change the destination, so it stays plain.
    let input = format!("{prefix}{url}suffix");
    let inline = InlineText::parse(&input);
    assert_eq!(inline.text().len(), MAX_INPUT_BYTES);
    assert!(
        inline.spans().iter().all(|span| span.link.is_none()),
        "a URL cut by the cap must stay plain: {:?}",
        inline.spans()
    );
    assert!(inline.text().ends_with(url));

    // Trailing punctuation just past the cap is trimmed by a full parse, so
    // the URL itself is still proven complete at the boundary.
    let input = format!("{prefix}{url}, tail");
    let inline = InlineText::parse(&input);
    assert_eq!(
        inline.spans().last().and_then(|span| span.link.clone()),
        Some(url.to_string()),
        "trailing punctuation past the cap must not hide a complete URL"
    );

    // A URL that ends before the cap always keeps its link.
    let short = format!(
        "{url} and more text to pass the cap {}",
        "y".repeat(MAX_INPUT_BYTES)
    );
    let inline = InlineText::parse(&short);
    assert_eq!(
        inline.spans().first().and_then(|span| span.link.clone()),
        Some(url.to_string()),
        "a URL fully inside the cap must remain a link"
    );
}

#[test]
fn byte_cap_uses_the_same_bracket_balance_as_a_complete_url() {
    for (url_at_cap, omitted, should_link) in [
        ("https://example.com/docs", ").", true),
        ("https://example.com/a_(b)", "). tail", true),
        ("https://example.com/a_[b]{c}", "]}。", true),
        ("https://example.com/a_(b", ").", false),
        ("https://example.com/docs", ").html", false),
        ("https://example.com/docs", ").\u{202e}", false),
    ] {
        let prefix = " ".repeat(MAX_INPUT_BYTES - url_at_cap.len());
        let inline = InlineText::parse(&format!("{prefix}{url_at_cap}{omitted}"));
        assert_eq!(&inline.text()[prefix.len()..], url_at_cap);
        let links: Vec<_> = inline
            .spans()
            .iter()
            .filter_map(|span| span.link.as_deref())
            .collect();
        assert_eq!(
            links,
            should_link.then_some(url_at_cap).as_slice(),
            "wrong link for {url_at_cap:?} followed by {omitted:?}"
        );
    }
}

#[test]
fn an_unproven_url_boundary_beyond_the_lookahead_stays_plain() {
    let url = "https://example.com/docs";
    let prefix = " ".repeat(MAX_INPUT_BYTES - url.len());
    let inline = InlineText::parse(&format!("{prefix}{url}{}", ").".repeat(100)));
    assert_eq!(&inline.text()[prefix.len()..], url);
    assert!(inline.spans().iter().all(|span| span.link.is_none()));
}

#[test]
fn trailing_unicode_sentence_punctuation_is_not_part_of_a_link() {
    let input = "见 https://example.com/路径。 and https://example.com/文档？";
    assert_eq!(
        runs(input),
        vec![
            ("见 ".to_string(), PLAIN, None),
            (
                "https://example.com/路径".to_string(),
                PLAIN,
                Some("https://example.com/路径".to_string()),
            ),
            ("。 and ".to_string(), PLAIN, None),
            (
                "https://example.com/文档".to_string(),
                PLAIN,
                Some("https://example.com/文档".to_string()),
            ),
            ("？".to_string(), PLAIN, None),
        ]
    );

    // Unicode stays part of a valid path, including sentence punctuation that
    // is not at the end of the URL.
    let url = "https://example.com/路径/文書。次";
    assert_eq!(
        runs(url),
        vec![(url.to_string(), PLAIN, Some(url.to_string()))]
    );
}

#[test]
fn unmatched_single_marker_inside_bold_stays_literal() {
    let input = "**Fix typo* today**";
    assert_eq!(rendered(input), "Fix typo* today");
    assert_eq!(
        runs(input),
        vec![(
            "Fix typo* today".to_string(),
            format(true, false, false),
            None,
        )]
    );

    assert_eq!(rendered("***bold italic***"), "bold italic");
    assert_eq!(
        runs("***bold italic***"),
        vec![("bold italic".to_string(), format(true, true, false), None,)]
    );
}

#[test]
fn a_single_closer_can_end_italic_inside_a_triple_opener() {
    for input in ["***both* bold**", "___both_ bold__"] {
        assert_eq!(
            runs(input),
            vec![
                ("both".to_string(), format(true, true, false), None),
                (" bold".to_string(), format(true, false, false), None),
            ]
        );
    }
}

#[test]
fn parsing_needs_no_saved_environment_state() {
    if !fresh_environment_child() {
        return;
    }

    let home = PathBuf::from(std::env::var_os("HOME").expect("child HOME"));
    let data = PathBuf::from(std::env::var_os("XDG_DATA_HOME").expect("child XDG_DATA_HOME"));
    let app_data = app_data_dir(&home, &data);
    assert!(
        !app_data.exists(),
        "formatting must not create saved application data at {}",
        app_data.display()
    );

    let inline = InlineText::parse("**:smile:**");
    assert_eq!(inline.text(), "😄");
    assert_eq!(
        inline.spans(),
        &[span(0.."😄".len(), format(true, false, false), None)]
    );

    assert_eq!(
        std::fs::read_dir(&home)
            .expect("read isolated HOME")
            .count(),
        0,
        "the formatter must not write to the isolated HOME"
    );
    assert_eq!(
        std::fs::read_dir(&data)
            .expect("read isolated data directory")
            .count(),
        0,
        "the formatter must not write to the isolated data directory"
    );
}

#[test]
fn only_http_urls_are_allowed_for_activation() {
    assert!(is_http_url("https://example.com"));
    assert!(is_http_url("HTTP://example.com"));
    assert!(!is_http_url("javascript:alert(1)"));
    assert!(!is_http_url("file:///tmp/example"));
    assert!(!is_http_url("https://example.com/\nnext"));
    assert!(!is_http_url("https://example.com/\u{202E}evil.example"));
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
    assert!(!cx.update(|cx| open_link(cx, "https://example.com/\u{202E}evil.example")));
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
