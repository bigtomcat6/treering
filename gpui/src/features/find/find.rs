//! Pure search and parent/child navigation over already-loaded commits.
//!
//! The toolbar owns the query and index; this module never reads a repository,
//! a window or another panel. It mirrors the reference find implementation:
//! only rendered row
//! fields are searched, a new query selects its first result without moving the
//! graph, and an invalid or empty-matching regular expression reports an error.
//!
//! JavaScript's regex engine can backtrack catastrophically, so the Solid
//! controller hand-builds a bounded subset parser and Thompson NFA. The same
//! safety boundary is implemented here, feature-locally, without a new crate
//! dependency or an unbounded engine: parse the existing subset, compile it to
//! an NFA, and simulate it with per-position work limits.

use crate::data::{CommitRow, format_date};

/// Same maximum as the Solid controller's safe-subset parser.
pub const MAX_PATTERN_LENGTH: usize = 256;
pub const INVALID_REGEX: &str = "正则表达式无效";
pub const EMPTY_MATCH: &str = "正则不能匹配空文本";
pub const UNSAFE_REGEX: &str = "正则表达式过于复杂，无法安全执行";
pub const UNSUPPORTED_REGEX: &str = "正则表达式包含不支持的语法";
pub const TEXT_TOO_LARGE: &str = "查找文本过多，无法安全执行正则";

const MAX_NESTING: usize = 16;
const MAX_REPEAT: usize = 1_000;
const MAX_COMPILE_WORK: i64 = 8_192;
const MAX_SEARCH_WORK: i64 = 2_000_000;
const CHECK_INTERVAL: usize = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FindOptions {
    pub case_sensitive: bool,
    pub regex: bool,
}

/// The row fields the graph actually paints. Hidden author/date columns are not
/// searchable, exactly like the Solid controller's visible-row projection.
#[derive(Clone, Copy, Debug)]
pub struct FindDisplay {
    pub show_author: bool,
    pub show_date: bool,
    pub format_date: fn(i64) -> String,
}

impl Default for FindDisplay {
    fn default() -> Self {
        Self {
            show_author: true,
            show_date: true,
            format_date,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindResult {
    /// Row indices into the loaded graph, in graph order.
    pub matches: Vec<usize>,
    pub error: Option<String>,
}

enum Matcher {
    Text { case_sensitive: bool },
    Regex(RegexSearch),
}

enum ScanError {
    Cancelled,
    TooLarge,
}

fn checkpoint(cancelled: &impl Fn() -> bool) -> Result<(), ScanError> {
    if cancelled() { Err(ScanError::Cancelled) } else { Ok(()) }
}

/// Search the loaded commits. An empty query is not an error and yields no
/// matches; a refused regex yields no matches and one human-readable error.
/// A superseded scan returns `None`, never partial matches.
pub fn find_matches(
    commits: &[CommitRow],
    query: &str,
    options: FindOptions,
    display: FindDisplay,
    cancelled: impl Fn() -> bool,
) -> Option<FindResult> {
    checkpoint(&cancelled).ok()?;
    let result = |matches, error| Some(FindResult { matches, error });
    if query.is_empty() {
        return result(Vec::new(), None);
    }

    let mut matcher = if options.regex {
        if query.chars().nth(MAX_PATTERN_LENGTH).is_some() {
            return result(Vec::new(), Some(UNSAFE_REGEX.to_string()));
        }
        match compile_regex(query, options.case_sensitive) {
            Ok(search) => Matcher::Regex(search),
            Err(error) => return result(Vec::new(), Some(error)),
        }
    } else {
        Matcher::Text {
            case_sensitive: options.case_sensitive,
        }
    };

    let lower = (!options.case_sensitive && !options.regex).then(|| query.to_lowercase());
    let needle = lower.as_deref().unwrap_or(query);
    let mut matches = Vec::new();
    for (index, commit) in commits.iter().enumerate() {
        checkpoint(&cancelled).ok()?;
        let found = test_fields(commit, display, |field| {
            checkpoint(&cancelled)?;
            match &mut matcher {
                Matcher::Text { case_sensitive: true } => contains(field, needle, &cancelled),
                Matcher::Text { case_sensitive: false } => {
                    contains_case_insensitive(field, needle, &cancelled)
                }
                Matcher::Regex(search) => search.test(field, &cancelled),
            }
        });
        match found {
            Ok(true) => matches.push(index),
            Ok(false) => {}
            Err(ScanError::Cancelled) => return None,
            Err(ScanError::TooLarge) => {
                checkpoint(&cancelled).ok()?;
                return result(Vec::new(), Some(TEXT_TOO_LARGE.to_string()));
            }
        }
    }
    checkpoint(&cancelled).ok()?;
    result(matches, None)
}

fn test_fields(
    commit: &CommitRow,
    display: FindDisplay,
    mut test: impl FnMut(&str) -> Result<bool, ScanError>,
) -> Result<bool, ScanError> {
    let subject = commit.subject.trim();
    let subject = if subject.is_empty() { "(no subject)" } else { subject };
    if test(subject)? {
        return Ok(true);
    }
    for reference in &commit.refs {
        if test(&reference.name)? {
            return Ok(true);
        }
    }
    if display.show_author && test(commit.author.trim())? {
        return Ok(true);
    }
    if display.show_date {
        let date = (display.format_date)(commit.date);
        if test(&date)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contains(haystack: &str, needle: &str, cancelled: &impl Fn() -> bool) -> Result<bool, ScanError> {
    let boundary = |offset: usize| {
        let mut offset = offset.min(haystack.len());
        while !haystack.is_char_boundary(offset) {
            offset += 1;
        }
        offset
    };
    let mut start = 0;
    while haystack.len() - start >= needle.len() {
        checkpoint(cancelled)?;
        let next = boundary(start + CHECK_INTERVAL);
        // Overlap preserves matches that straddle a chunk boundary.
        let end = boundary(next.saturating_add(needle.len().saturating_sub(1)));
        if haystack[start..end].contains(needle) {
            return Ok(true);
        }
        if next == haystack.len() {
            break;
        }
        start = next;
    }
    Ok(false)
}

fn contains_case_insensitive(
    haystack: &str,
    needle_lower: &str,
    cancelled: &impl Fn() -> bool,
) -> Result<bool, ScanError> {
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let needle = needle_lower.as_bytes();
        for (index, window) in haystack.as_bytes().windows(needle.len()).enumerate() {
            if index % CHECK_INTERVAL == 0 {
                checkpoint(cancelled)?;
            }
            if window.eq_ignore_ascii_case(needle) {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    // Lowercase the whole field to preserve context-sensitive sigma.
    checkpoint(cancelled)?;
    contains(&haystack.to_lowercase(), needle_lower, cancelled)
}

#[derive(Clone, Debug)]
enum Expr {
    Atom(Atom),
    Assert(AssertKind),
    Sequence(Vec<Expr>),
    Choice(Vec<Expr>),
    Repeat {
        body: Box<Expr>,
        min: usize,
        max: Option<usize>,
    },
    Look {
        body: Box<Expr>,
        negative: bool,
    },
}

#[derive(Clone, Debug)]
enum Atom {
    Literal(char),
    Any,
    Class(CharClass),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

#[derive(Clone, Copy, Debug)]
enum AssertKind {
    Start,
    End,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Clone, Debug)]
struct CharClass {
    negated: bool,
    items: Vec<ClassItem>,
}

#[derive(Clone, Debug)]
enum ClassItem {
    Literal(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

impl Atom {
    fn matches(&self, character: char, case_sensitive: bool) -> bool {
        match self {
            Self::Literal(expected) => char_eq(*expected, character, case_sensitive),
            Self::Any => !matches!(character, '\n' | '\r' | '\u{2028}' | '\u{2029}'),
            Self::Class(class) => class.matches(character, case_sensitive),
            Self::Digit => character.is_ascii_digit(),
            Self::NotDigit => !character.is_ascii_digit(),
            Self::Word => is_word(character),
            Self::NotWord => !is_word(character),
            Self::Space => character.is_whitespace(),
            Self::NotSpace => !character.is_whitespace(),
        }
    }
}

impl CharClass {
    fn matches(&self, character: char, case_sensitive: bool) -> bool {
        let hit = self.items.iter().any(|item| match item {
            ClassItem::Literal(expected) => char_eq(*expected, character, case_sensitive),
            ClassItem::Range(start, end) => {
                range_contains(*start, *end, character, case_sensitive)
            }
            ClassItem::Digit => character.is_ascii_digit(),
            ClassItem::NotDigit => !character.is_ascii_digit(),
            ClassItem::Word => is_word(character),
            ClassItem::NotWord => !is_word(character),
            ClassItem::Space => character.is_whitespace(),
            ClassItem::NotSpace => !character.is_whitespace(),
        });
        if self.negated { !hit } else { hit }
    }
}

fn is_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn char_eq(expected: char, actual: char, case_sensitive: bool) -> bool {
    if expected == actual {
        return true;
    }
    if case_sensitive {
        return false;
    }
    if expected.is_ascii() && actual.is_ascii() {
        return expected.eq_ignore_ascii_case(&actual);
    }
    expected
        .to_lowercase()
        .eq(actual.to_lowercase())
}

fn range_contains(start: char, end: char, character: char, case_sensitive: bool) -> bool {
    if case_sensitive {
        return start <= character && character <= end;
    }
    let candidates = [
        character,
        character.to_ascii_lowercase(),
        character.to_ascii_uppercase(),
    ];
    candidates
        .iter()
        .any(|candidate| start <= *candidate && *candidate <= end)
        || char_eq(start, character, false)
        || char_eq(end, character, false)
}

fn at_word_boundary(text: &[char], position: usize) -> bool {
    let before = position
        .checked_sub(1)
        .and_then(|index| text.get(index))
        .is_some_and(|character| is_word(*character));
    let after = text
        .get(position)
        .is_some_and(|character| is_word(*character));
    before != after
}

enum Escape {
    Char(char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
    WordBoundary,
    NotWordBoundary,
    Backspace,
}

struct Parser<'a> {
    source: &'a [char],
    index: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(source: &'a [char]) -> Self {
        Self {
            source,
            index: 0,
            depth: 0,
        }
    }

    fn parse(mut self) -> Result<Expr, String> {
        let expression = self.alternation()?;
        if self.index != self.source.len() {
            return Err(INVALID_REGEX.to_string());
        }
        Ok(expression)
    }

    fn peek(&self) -> Option<char> {
        self.source.get(self.index).copied()
    }

    fn next(&mut self) -> Option<char> {
        let character = self.peek()?;
        self.index += 1;
        Some(character)
    }

    fn alternation(&mut self) -> Result<Expr, String> {
        let mut items = vec![self.sequence()?];
        while self.peek() == Some('|') {
            self.index += 1;
            items.push(self.sequence()?);
        }
        if items.len() == 1 {
            Ok(items.pop().expect("one item"))
        } else {
            Ok(Expr::Choice(items))
        }
    }

    fn sequence(&mut self) -> Result<Expr, String> {
        let mut items = Vec::new();
        while let Some(character) = self.peek() {
            if character == ')' || character == '|' {
                break;
            }
            let body = self.atom()?;
            let bounds = self.repeat_bounds()?;
            match bounds {
                None => items.push(body),
                Some((min, max)) => {
                    // A bare assertion cannot be repeated; a group containing
                    // one can. The parser has already distinguished them.
                    if matches!(body, Expr::Assert(_)) {
                        return Err(INVALID_REGEX.to_string());
                    }
                    if self.peek() == Some('?') {
                        self.index += 1; // lazy preference does not affect existence
                    }
                    items.push(Expr::Repeat {
                        body: Box::new(body),
                        min,
                        max,
                    });
                }
            }
        }
        if items.len() == 1 {
            Ok(items.pop().expect("one item"))
        } else if items.is_empty() {
            Ok(Expr::Sequence(Vec::new()))
        } else {
            Ok(Expr::Sequence(items))
        }
    }

    fn atom(&mut self) -> Result<Expr, String> {
        let character = self.next().ok_or_else(|| INVALID_REGEX.to_string())?;
        match character {
            '^' => Ok(Expr::Assert(AssertKind::Start)),
            '$' => Ok(Expr::Assert(AssertKind::End)),
            '.' => Ok(Expr::Atom(Atom::Any)),
            '(' => self.group(),
            '[' => self.character_class(),
            '\\' => self.escaped_atom(),
            '*' | '+' | '?' => Err(INVALID_REGEX.to_string()),
            '{' => {
                if self.counted_repeat(self.index - 1).is_some() {
                    return Err(INVALID_REGEX.to_string());
                }
                Ok(Expr::Atom(Atom::Literal('{')))
            }
            _ => Ok(Expr::Atom(Atom::Literal(character))),
        }
    }

    fn group(&mut self) -> Result<Expr, String> {
        self.depth += 1;
        if self.depth > MAX_NESTING {
            return Err(UNSAFE_REGEX.to_string());
        }
        let look = if self.peek() == Some('?') {
            self.index += 1;
            match self.next() {
                Some(':') => None,
                Some('=') => Some(false),
                Some('!') => Some(true),
                _ => return Err(UNSUPPORTED_REGEX.to_string()),
            }
        } else {
            None
        };
        let body = self.alternation()?;
        if self.next() != Some(')') {
            return Err(INVALID_REGEX.to_string());
        }
        self.depth -= 1;
        Ok(match look {
            None => body,
            Some(negative) => Expr::Look {
                body: Box::new(body),
                negative,
            },
        })
    }

    fn escaped_atom(&mut self) -> Result<Expr, String> {
        let escape = self.read_escape(false)?;
        Ok(match escape {
            Escape::Char(character) => Expr::Atom(Atom::Literal(character)),
            Escape::Digit => Expr::Atom(Atom::Digit),
            Escape::NotDigit => Expr::Atom(Atom::NotDigit),
            Escape::Word => Expr::Atom(Atom::Word),
            Escape::NotWord => Expr::Atom(Atom::NotWord),
            Escape::Space => Expr::Atom(Atom::Space),
            Escape::NotSpace => Expr::Atom(Atom::NotSpace),
            Escape::WordBoundary => Expr::Assert(AssertKind::WordBoundary),
            Escape::NotWordBoundary => Expr::Assert(AssertKind::NotWordBoundary),
            Escape::Backspace => Expr::Atom(Atom::Literal('\u{0008}')),
        })
    }

    fn character_class(&mut self) -> Result<Expr, String> {
        let negated = if self.peek() == Some('^') {
            self.index += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let character = self.next().ok_or_else(|| INVALID_REGEX.to_string())?;
            if character == ']' {
                return Ok(Expr::Atom(Atom::Class(CharClass { negated, items })));
            }
            let item = if character == '\\' {
                self.read_class_item()?
            } else if character == '-' && !first && self.peek() != Some(']') {
                items.push(ClassItem::Literal('-'));
                first = false;
                continue;
            } else {
                ClassItem::Literal(character)
            };
            first = false;
            match item {
                ClassItem::Literal(start) if self.peek() == Some('-') => {
                    self.index += 1;
                    if self.peek() == Some(']') {
                        items.push(ClassItem::Literal(start));
                        items.push(ClassItem::Literal('-'));
                        continue;
                    }
                    let end = self.next().ok_or_else(|| INVALID_REGEX.to_string())?;
                    let end_item = if end == '\\' {
                        self.read_class_item()?
                    } else {
                        ClassItem::Literal(end)
                    };
                    match end_item {
                        ClassItem::Literal(end) if start <= end => {
                            items.push(ClassItem::Range(start, end));
                        }
                        ClassItem::Literal(end) => {
                            items.push(ClassItem::Literal(start));
                            items.push(ClassItem::Literal('-'));
                            items.push(ClassItem::Literal(end));
                        }
                        other => {
                            items.push(ClassItem::Literal(start));
                            items.push(ClassItem::Literal('-'));
                            items.push(other);
                        }
                    }
                }
                other => items.push(other),
            }
        }
    }

    fn read_class_item(&mut self) -> Result<ClassItem, String> {
        match self.read_escape(true)? {
            Escape::Char(character) => Ok(ClassItem::Literal(character)),
            Escape::Digit => Ok(ClassItem::Digit),
            Escape::NotDigit => Ok(ClassItem::NotDigit),
            Escape::Word => Ok(ClassItem::Word),
            Escape::NotWord => Ok(ClassItem::NotWord),
            Escape::Space => Ok(ClassItem::Space),
            Escape::NotSpace => Ok(ClassItem::NotSpace),
            Escape::Backspace => Ok(ClassItem::Literal('\u{0008}')),
            Escape::WordBoundary | Escape::NotWordBoundary => {
                Err(UNSUPPORTED_REGEX.to_string())
            }
        }
    }

    fn read_escape(&mut self, in_class: bool) -> Result<Escape, String> {
        let character = self.next().ok_or_else(|| INVALID_REGEX.to_string())?;
        Ok(match character {
            'b' if !in_class => Escape::WordBoundary,
            'b' => Escape::Backspace,
            'B' if !in_class => Escape::NotWordBoundary,
            'B' => Escape::Char('B'),
            'd' => Escape::Digit,
            'D' => Escape::NotDigit,
            'w' => Escape::Word,
            'W' => Escape::NotWord,
            's' => Escape::Space,
            'S' => Escape::NotSpace,
            'n' => Escape::Char('\n'),
            'r' => Escape::Char('\r'),
            't' => Escape::Char('\t'),
            'f' => Escape::Char('\u{000c}'),
            'v' => Escape::Char('\u{000b}'),
            '0' if !self.peek().is_some_and(|next| next.is_ascii_digit()) => {
                Escape::Char('\0')
            }
            'x' => Escape::Char(self.read_hex(2)?),
            'u' => {
                if self.peek() == Some('{') {
                    return Err(UNSUPPORTED_REGEX.to_string());
                }
                Escape::Char(self.read_hex(4)?)
            }
            '1'..='9' => return Err(UNSUPPORTED_REGEX.to_string()),
            value if value.is_ascii_alphanumeric() => {
                return Err(UNSUPPORTED_REGEX.to_string())
            }
            value => Escape::Char(value),
        })
    }

    fn read_hex(&mut self, count: usize) -> Result<char, String> {
        if self.index + count > self.source.len() {
            return Err(UNSUPPORTED_REGEX.to_string());
        }
        let mut value = 0u32;
        for character in &self.source[self.index..self.index + count] {
            let digit = character
                .to_digit(16)
                .ok_or_else(|| UNSUPPORTED_REGEX.to_string())?;
            value = value * 16 + digit;
        }
        self.index += count;
        char::from_u32(value).ok_or_else(|| UNSUPPORTED_REGEX.to_string())
    }

    fn counted_repeat(&self, index: usize) -> Option<(usize, Option<usize>)> {
        let mut cursor = index;
        if self.source.get(cursor) != Some(&'{') {
            return None;
        }
        cursor += 1;
        let start = cursor;
        while self
            .source
            .get(cursor)
            .is_some_and(|character| character.is_ascii_digit())
        {
            cursor += 1;
        }
        if cursor == start {
            return None;
        }
        let min = self.source[start..cursor]
            .iter()
            .collect::<String>()
            .parse()
            .ok()?;
        if self.source.get(cursor) == Some(&'}') {
            return Some((min, Some(min)));
        }
        if self.source.get(cursor) != Some(&',') {
            return None;
        }
        cursor += 1;
        let max_start = cursor;
        while self
            .source
            .get(cursor)
            .is_some_and(|character| character.is_ascii_digit())
        {
            cursor += 1;
        }
        if self.source.get(cursor) != Some(&'}') {
            return None;
        }
        let max = if cursor == max_start {
            None
        } else {
            Some(
                self.source[max_start..cursor]
                    .iter()
                    .collect::<String>()
                    .parse()
                    .ok()?,
            )
        };
        Some((min, max))
    }

    fn repeat_bounds(&mut self) -> Result<Option<(usize, Option<usize>)>, String> {
        let Some(character) = self.peek() else {
            return Ok(None);
        };
        let bounds = match character {
            '*' => {
                self.index += 1;
                (0, None)
            }
            '+' => {
                self.index += 1;
                (1, None)
            }
            '?' => {
                self.index += 1;
                (0, Some(1))
            }
            '{' => {
                let Some(bounds) = self.counted_repeat(self.index) else {
                    return Ok(None);
                };
                let end = self.source[self.index..]
                    .iter()
                    .position(|character| *character == '}')
                    .expect("counted repeat is closed")
                    + self.index
                    + 1;
                self.index = end;
                bounds
            }
            _ => return Ok(None),
        };
        if bounds.0 > MAX_REPEAT || bounds.1.is_some_and(|max| max > MAX_REPEAT) {
            return Err(UNSAFE_REGEX.to_string());
        }
        if bounds.1.is_some_and(|max| max < bounds.0) {
            return Err(INVALID_REGEX.to_string());
        }
        Ok(Some(bounds))
    }
}

fn can_match_empty(expression: &Expr) -> bool {
    match expression {
        Expr::Atom(_) => false,
        Expr::Assert(_) | Expr::Look { .. } => true,
        Expr::Sequence(items) => items.iter().all(can_match_empty),
        Expr::Choice(items) => items.iter().any(can_match_empty),
        Expr::Repeat { body, min, .. } => *min == 0 || can_match_empty(body),
    }
}

#[derive(Clone)]
enum Instruction {
    Accept,
    Split { left: usize, right: usize },
    Atom { atom: usize, next: usize },
    Assert { kind: AssertKind, next: usize },
    Look {
        entry: usize,
        negative: bool,
        next: usize,
    },
}

#[derive(Clone, Copy)]
enum Step {
    Accept,
    Split(usize, usize),
    Atom(usize, usize),
    Assert(AssertKind, usize),
    Look(usize, bool, usize),
}

struct Program {
    instructions: Vec<Instruction>,
    atoms: Vec<Atom>,
    entry: usize,
}

struct Compiler {
    program: Program,
    work: i64,
}

impl Compiler {
    fn new() -> Self {
        Self {
            program: Program {
                instructions: vec![Instruction::Accept],
                atoms: Vec::new(),
                entry: 0,
            },
            work: MAX_COMPILE_WORK,
        }
    }

    fn spend(&mut self) -> Result<(), String> {
        self.work -= 1;
        if self.work < 0 {
            Err(UNSAFE_REGEX.to_string())
        } else {
            Ok(())
        }
    }

    fn push(&mut self, instruction: Instruction) -> Result<usize, String> {
        self.spend()?;
        self.program.instructions.push(instruction);
        Ok(self.program.instructions.len() - 1)
    }

    fn compile(mut self, expression: &Expr) -> Result<Program, String> {
        let entry = self.compile_expression(expression, 0)?;
        self.program.entry = entry;
        Ok(self.program)
    }

    fn compile_expression(&mut self, expression: &Expr, next: usize) -> Result<usize, String> {
        self.spend()?;
        match expression {
            Expr::Atom(atom) => {
                self.program.atoms.push(atom.clone());
                let atom = self.program.atoms.len() - 1;
                self.push(Instruction::Atom { atom, next })
            }
            Expr::Assert(kind) => self.push(Instruction::Assert {
                kind: *kind,
                next,
            }),
            Expr::Sequence(items) => {
                let mut next = next;
                for item in items.iter().rev() {
                    next = self.compile_expression(item, next)?;
                }
                Ok(next)
            }
            Expr::Choice(items) => {
                let mut start = self.compile_expression(
                    items.last().ok_or_else(|| INVALID_REGEX.to_string())?,
                    next,
                )?;
                for item in items.iter().rev().skip(1) {
                    let left = self.compile_expression(item, next)?;
                    start = self.push(Instruction::Split { left, right: start })?;
                }
                Ok(start)
            }
            Expr::Repeat { body, min, max } => {
                match max {
                    None => {
                        let loop_index = self.program.instructions.len();
                        self.program
                            .instructions
                            .push(Instruction::Split { left: 0, right: next });
                        let body_entry = self.compile_expression(body, loop_index)?;
                        self.program.instructions[loop_index] = Instruction::Split {
                            left: body_entry,
                            right: next,
                        };
                        Ok(loop_index)
                    }
                    Some(max) => {
                        let end = next;
                        let mut next = end;
                        for _ in *min..*max {
                            let body_entry = self.compile_expression(body, next)?;
                            next = self.push(Instruction::Split {
                                left: body_entry,
                                right: end,
                            })?;
                        }
                        for _ in 0..*min {
                            next = self.compile_expression(body, next)?;
                        }
                        Ok(next)
                    }
                }
            }
            Expr::Look { body, negative } => {
                let entry = self.compile_expression(body, 0)?;
                self.push(Instruction::Look {
                    entry,
                    negative: *negative,
                    next,
                })
            }
        }
    }
}

fn compile_regex(query: &str, case_sensitive: bool) -> Result<RegexSearch, String> {
    let source: Vec<char> = query.chars().collect();
    let expression = Parser::new(&source).parse()?;
    if can_match_empty(&expression) {
        return Err(EMPTY_MATCH.to_string());
    }
    let program = Compiler::new().compile(&expression)?;
    Ok(RegexSearch::new(program, case_sensitive))
}

#[derive(Default)]
struct Scratch {
    seen: Vec<u32>,
    pending: Vec<usize>,
    advanced: Vec<usize>,
}

struct RegexSearch {
    program: Program,
    case_sensitive: bool,
    work: i64,
    stamp: u32,
    scratch: Vec<Scratch>,
}

impl RegexSearch {
    fn new(program: Program, case_sensitive: bool) -> Self {
        Self {
            program,
            case_sensitive,
            work: MAX_SEARCH_WORK,
            stamp: 0,
            scratch: Vec::new(),
        }
    }

    fn spend(&mut self, units: i64, cancelled: &impl Fn() -> bool) -> Result<(), ScanError> {
        let previous = self.work;
        self.work -= units;
        if self.work < 0 {
            Err(ScanError::TooLarge)
        } else if previous as usize / CHECK_INTERVAL != self.work as usize / CHECK_INTERVAL {
            checkpoint(cancelled)
        } else {
            Ok(())
        }
    }

    fn step(&self, id: usize) -> Step {
        match &self.program.instructions[id] {
            Instruction::Accept => Step::Accept,
            Instruction::Split { left, right } => Step::Split(*left, *right),
            Instruction::Atom { atom, next } => Step::Atom(*atom, *next),
            Instruction::Assert { kind, next } => Step::Assert(*kind, *next),
            Instruction::Look {
                entry,
                negative,
                next,
            } => Step::Look(*entry, *negative, *next),
        }
    }

    fn test(&mut self, text: &str, cancelled: &impl Fn() -> bool) -> Result<bool, ScanError> {
        // A fixed per-field budget keeps every individual match attempt
        // linear and bounded even if a pathological pattern is entered. The
        // aggregate cost is still bounded by the loaded row count because the
        // whole search runs on the background job worker.
        self.work = MAX_SEARCH_WORK;
        let mut characters = Vec::new();
        for (index, character) in text.chars().enumerate() {
            if index % CHECK_INTERVAL == 0 {
                checkpoint(cancelled)?;
            }
            if index + 1 >= MAX_SEARCH_WORK as usize {
                return Err(ScanError::TooLarge);
            }
            characters.push(character);
        }
        self.spend(1 + characters.len() as i64, cancelled)?;
        self.scan(&characters, self.program.entry, 0, 0, cancelled)
    }

    fn scan(
        &mut self,
        text: &[char],
        entry: usize,
        offset: usize,
        depth: usize,
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, ScanError> {
        if self.scratch.len() <= depth {
            self.scratch.push(Scratch {
                seen: vec![0; self.program.instructions.len()],
                pending: Vec::new(),
                advanced: Vec::new(),
            });
        } else if self.scratch[depth].seen.len() < self.program.instructions.len() {
            self.scratch[depth]
                .seen
                .resize(self.program.instructions.len(), 0);
        }

        let mut pending = std::mem::take(&mut self.scratch[depth].pending);
        let mut advanced = std::mem::take(&mut self.scratch[depth].advanced);
        pending.clear();
        advanced.clear();
        pending.push(entry);

        let result = (|| {
            for position in offset..=text.len() {
                self.spend(1, cancelled)?;
                self.stamp = self.stamp.wrapping_add(1);
                if self.stamp == 0 {
                    for scratch in &mut self.scratch {
                        scratch.seen.fill(0);
                    }
                    self.stamp = 1;
                }
                let stamp = self.stamp;
                let character = text.get(position).copied();

                while let Some(id) = pending.pop() {
                    if self.scratch[depth].seen[id] == stamp {
                        continue;
                    }
                    self.scratch[depth].seen[id] = stamp;
                    self.spend(1, cancelled)?;
                    match self.step(id) {
                        Step::Accept => return Ok(true),
                        Step::Split(left, right) => {
                            pending.push(left);
                            pending.push(right);
                        }
                        Step::Atom(atom, next) => {
                            if let Some(character) = character {
                                if self.program.atoms[atom]
                                    .matches(character, self.case_sensitive)
                                {
                                    advanced.push(next);
                                }
                            }
                        }
                        Step::Assert(kind, next) => {
                            let matched = match kind {
                                AssertKind::Start => position == 0,
                                AssertKind::End => position == text.len(),
                                AssertKind::WordBoundary => at_word_boundary(text, position),
                                AssertKind::NotWordBoundary => !at_word_boundary(text, position),
                            };
                            if matched {
                                pending.push(next);
                            }
                        }
                        Step::Look(entry, negative, next) => {
                            let found = self.scan(text, entry, position, depth + 1, cancelled)?;
                            if found != negative {
                                pending.push(next);
                            }
                        }
                    }
                }

                if depth == 0 {
                    advanced.push(entry);
                } else if advanced.is_empty() {
                    return Ok(false);
                }
                std::mem::swap(&mut pending, &mut advanced);
            }
            Ok(false)
        })();

        self.scratch[depth].pending = pending;
        self.scratch[depth].advanced = advanced;
        result
    }
}

/// First or alternative parent that is already loaded, matching
/// `CommitList.tsx`'s `parentRow`.
pub fn parent_row(commits: &[CommitRow], selected: usize, alternative: bool) -> Option<usize> {
    let commit = commits.get(selected)?;
    let mut found = Vec::new();
    for parent in &commit.parents {
        if let Some(index) = commits
            .iter()
            .position(|candidate| &candidate.hash == parent)
        {
            found.push(index);
            if found.len() > usize::from(alternative) {
                break;
            }
        }
    }
    found.get(usize::from(alternative)).copied()
}

/// First or alternative loaded child in current graph order, matching
/// `CommitList.tsx`'s `childRow`.
pub fn child_row(commits: &[CommitRow], selected: usize, alternative: bool) -> Option<usize> {
    let commit = commits.get(selected)?;
    let wanted = usize::from(alternative);
    let mut count = 0usize;
    for (index, candidate) in commits.iter().enumerate() {
        if candidate
            .parents
            .iter()
            .any(|parent| parent == &commit.hash)
        {
            if count == wanted {
                return Some(index);
            }
            count += 1;
        }
    }
    None
}

/// The existing UTC date and time, kept as the default presentation so the
/// toolbar never changes #29's row text.
pub fn format_date_time(seconds: i64) -> String {
    format_date(seconds)
}

pub fn format_date_only(seconds: i64) -> String {
    let text = format_date(seconds);
    text.get(..10).unwrap_or(&text).to_string()
}

/// Existing relative-time rules from the reference implementation, evaluated against the
/// current clock. Future timestamps fall back to the absolute form.
pub fn format_relative(seconds: i64) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    relative_at(seconds, now)
}

fn relative_at(seconds: i64, now: i64) -> String {
    let delta = now.saturating_sub(seconds);
    if delta < 0 {
        return format_date(seconds);
    }
    if delta < 60 {
        return "刚刚".to_string();
    }
    let minutes = delta / 60;
    if minutes < 60 {
        return format!("{minutes} 分钟前");
    }
    let day = |value: i64| value.div_euclid(86_400);
    if day(now) == day(seconds) {
        return format!("{} 小时前", delta / 3_600);
    }
    if day(now).saturating_sub(day(seconds)) == 1 {
        let text = format_date(seconds);
        return format!("昨天 {}", text.get(11..16).unwrap_or(""));
    }
    let days = day(now).saturating_sub(day(seconds));
    if days < 7 {
        return format!("{days} 天前");
    }
    let (year, month, date) = date_parts(seconds);
    if year == date_parts(now).0 {
        return format!("{month}月{date}日");
    }
    format_date_only(seconds)
}

fn date_parts(seconds: i64) -> (i64, u32, u32) {
    let text = format_date(seconds);
    let year = text
        .get(0..4)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1970);
    let month = text
        .get(5..7)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1);
    let date = text
        .get(8..10)
        .and_then(|part| part.parse().ok())
        .unwrap_or(1);
    (year, month, date)
}

#[cfg(test)]
#[allow(dead_code)]
mod tests {
    use super::*;
    use crate::data::RefKind;
    use crate::data::RefLabel;
    use std::cell::Cell;
    use std::time::{Duration, Instant};

    fn find_matches(
        commits: &[CommitRow],
        query: &str,
        options: FindOptions,
        display: FindDisplay,
    ) -> FindResult {
        super::find_matches(commits, query, options, display, || false).unwrap()
    }

    #[test]
    fn superseded_scan_stops_inside_a_single_expensive_field() {
        let display = FindDisplay { show_author: false, show_date: false, ..FindDisplay::default() };
        for (query, options, len) in [
            ("needle", options(true, false), 131_072),
            ("needle", options(false, false), 131_072),
            ("a+z", options(true, true), 32_768),
        ] {
            let rows = [commit("1", &"a".repeat(len), &[])];
            let checks = Cell::new(0);
            let found = super::find_matches(&rows, query, options, display, || {
                checks.set(checks.get() + 1);
                // Past initial, row and field checks (and regex decoding).
                checks.get() >= 17
            });
            assert!(found.is_none(), "scan was not cancelled: {options:?}");
            assert_eq!(checks.get(), 17);
        }
    }

    fn commit(hash: &str, subject: &str, parents: &[&str]) -> CommitRow {
        CommitRow {
            hash: hash.to_string(),
            parents: parents.iter().map(|parent| (*parent).to_string()).collect(),
            subject: subject.to_string(),
            author: "Contributor".to_string(),
            date: 1_700_000_000,
            refs: vec![RefLabel {
                name: "refs/heads/main".to_string(),
                kind: RefKind::Branch,
                raw_name: Some(b"refs/heads/main".to_vec()),
            }],
        }
    }

    fn options(case_sensitive: bool, regex: bool) -> FindOptions {
        FindOptions {
            case_sensitive,
            regex,
        }
    }

    #[test]
    fn text_search_hits_loaded_subjects_and_refs_case_sensitively() {
        let rows = vec![
            commit("a", "Fix parser bug", &[]),
            commit("b", "fixture commit", &[]),
            commit("c", "", &[]),
        ];
        let hit = find_matches(
            &rows,
            "parser",
            options(false, false),
            FindDisplay::default(),
        );
        assert_eq!(hit.matches, vec![0]);
        assert_eq!(hit.error, None);

        let insensitive = find_matches(
            &rows,
            "FIXTURE",
            options(false, false),
            FindDisplay::default(),
        );
        assert_eq!(insensitive.matches, vec![1]);
        let sensitive = find_matches(
            &rows,
            "FIXTURE",
            options(true, false),
            FindDisplay::default(),
        );
        assert!(sensitive.matches.is_empty());

        let by_ref = find_matches(
            &rows,
            "refs/heads/main",
            options(false, false),
            FindDisplay::default(),
        );
        assert_eq!(by_ref.matches, vec![0, 1, 2]);

        let empty = find_matches(&rows, "", options(false, false), FindDisplay::default());
        assert!(empty.matches.is_empty());
        assert_eq!(empty.error, None);

        let missing = find_matches(
            &rows,
            "does not exist",
            options(false, false),
            FindDisplay::default(),
        );
        assert!(missing.matches.is_empty());
        assert_eq!(missing.error, None);
    }

    #[test]
    fn regex_search_reports_invalid_empty_and_unsupported_patterns() {
        let rows = vec![
            commit("a", "fixture commit 0042", &[]),
            commit("b", "other", &[]),
        ];
        let hit = find_matches(
            &rows,
            r"commit \d{4}",
            options(false, true),
            FindDisplay::default(),
        );
        assert_eq!(hit.matches, vec![0]);
        assert_eq!(hit.error, None);

        let case_sensitive = find_matches(
            &rows,
            r"FIXTURE",
            options(true, true),
            FindDisplay::default(),
        );
        assert!(case_sensitive.matches.is_empty());
        let case_insensitive = find_matches(
            &rows,
            r"FIXTURE",
            options(false, true),
            FindDisplay::default(),
        );
        assert_eq!(case_insensitive.matches, vec![0]);

        let invalid = find_matches(&rows, "(", options(false, true), FindDisplay::default());
        assert!(invalid.matches.is_empty());
        assert_eq!(invalid.error.as_deref(), Some(INVALID_REGEX));

        let empty = find_matches(&rows, "a*", options(false, true), FindDisplay::default());
        assert!(empty.matches.is_empty());
        assert_eq!(empty.error.as_deref(), Some(EMPTY_MATCH));

        let boundary = find_matches(&rows, r"\b", options(false, true), FindDisplay::default());
        assert!(boundary.matches.is_empty());
        assert_eq!(boundary.error.as_deref(), Some(EMPTY_MATCH));

        let anchor = find_matches(&rows, "^", options(false, true), FindDisplay::default());
        assert!(anchor.matches.is_empty());
        assert_eq!(anchor.error.as_deref(), Some(EMPTY_MATCH));

        for pattern in [r"(fixture)\1", r"(?<=fix)ture", r"\p{L}", r"(?i)fixture"] {
            let result = find_matches(&rows, pattern, options(false, true), FindDisplay::default());
            assert!(result.matches.is_empty(), "pattern {pattern}");
            assert_eq!(
                result.error.as_deref(),
                Some(UNSUPPORTED_REGEX),
                "pattern {pattern}"
            );
        }

        let long = "a".repeat(MAX_PATTERN_LENGTH + 1);
        let unsafe_pattern =
            find_matches(&rows, &long, options(false, true), FindDisplay::default());
        assert!(unsafe_pattern.matches.is_empty());
        assert_eq!(unsafe_pattern.error.as_deref(), Some(UNSAFE_REGEX));
    }

    #[test]
    fn regex_subset_matches_the_solid_grammar_linearly() {
        let rows = vec![
            commit("a", "fixture commit 0042", &[]),
            commit("b", "other fixture", &[]),
            commit("c", "prefix 7 suffix", &[]),
        ];
        for (pattern, expected) in [
            (r"^(fix|other)", vec![0, 1]),
            (r"[Ff]ixture", vec![0, 1]),
            (r"fixture(?= commit)", vec![0]),
            (r"fixture(?! commit)", vec![1]),
            (r"\bcommit\b", vec![0]),
            (r"commit\s\d{4}", vec![0]),
            (r"pre.*suffix", vec![2]),
            (r"(?:fix){1,2}", vec![0, 1, 2]),
        ] {
            let result = find_matches(&rows, pattern, options(true, true), FindDisplay::default());
            assert_eq!(result.matches, expected, "pattern {pattern}");
            assert_eq!(result.error, None, "pattern {pattern}");
        }
    }

    #[test]
    fn pathological_regex_is_bounded_not_backtracking() {
        let rows = vec![commit("a", &"a".repeat(20_000), &[])];
        let started = Instant::now();
        let result = find_matches(
            &rows,
            r"(a+)+a$",
            options(false, true),
            FindDisplay::default(),
        );
        assert_eq!(result.matches, vec![0]);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "bounded matcher took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn hidden_columns_are_not_searched() {
        let rows = vec![commit("a", "subject", &[])];
        let mut display = FindDisplay::default();
        assert_eq!(
            find_matches(&rows, "Contributor", options(false, false), display).matches,
            vec![0]
        );
        display.show_author = false;
        assert!(
            find_matches(&rows, "Contributor", options(false, false), display)
                .matches
                .is_empty()
        );
        display.show_date = true;
        assert_eq!(
            find_matches(&rows, "2023-11-14", options(false, false), display).matches,
            vec![0]
        );
        display.show_date = false;
        assert!(
            find_matches(&rows, "2023-11-14", options(false, false), display)
                .matches
                .is_empty()
        );
    }

    #[test]
    fn parent_and_child_jumps_follow_loaded_order() {
        let rows = vec![
            commit("tip", "tip", &["main", "side"]),
            commit("side", "side", &["base"]),
            commit("main", "main", &["base"]),
            commit("base", "base", &[]),
        ];
        assert_eq!(parent_row(&rows, 0, false), Some(2));
        assert_eq!(parent_row(&rows, 0, true), Some(1));
        assert_eq!(parent_row(&rows, 3, false), None);

        assert_eq!(child_row(&rows, 3, false), Some(1));
        assert_eq!(child_row(&rows, 3, true), Some(2));
        assert_eq!(child_row(&rows, 0, false), None);
    }

    #[test]
    fn search_stays_responsive_at_one_hundred_thousand_loaded_commits() {
        let mut rows = Vec::with_capacity(100_000);
        for index in 0..100_000 {
            rows.push(CommitRow {
                hash: format!("{index:040x}"),
                parents: if index + 1 < 100_000 {
                    vec![format!("{:040x}", index + 1)]
                } else {
                    Vec::new()
                },
                subject: format!("fixture commit {index:05}"),
                author: "Fixture".to_string(),
                date: 1_700_000_000 + index as i64,
                refs: Vec::new(),
            });
        }

        let started = Instant::now();
        let text = find_matches(
            &rows,
            "99999",
            options(false, false),
            FindDisplay::default(),
        );
        assert_eq!(text.matches, vec![99_999]);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "plain search took {:?}",
            started.elapsed()
        );

        let started = Instant::now();
        let regex = find_matches(
            &rows,
            r"^fixture commit 99999$",
            options(false, true),
            FindDisplay::default(),
        );
        assert_eq!(regex.matches, vec![99_999]);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "regex search took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn date_presentations_keep_the_existing_default() {
        assert_eq!(format_date_time(1_700_000_000), "2023-11-14 22:13");
        assert_eq!(format_date_only(1_700_000_000), "2023-11-14");
        assert_eq!(relative_at(1_700_000_000, 1_700_000_030), "刚刚");
        assert_eq!(relative_at(1_700_000_000, 1_700_000_300), "5 分钟前");
        assert_eq!(relative_at(1_700_000_000, 1_700_003_600), "1 小时前");
        assert_eq!(relative_at(1_700_000_000, 1_700_090_000), "昨天 22:13");
        assert_eq!(relative_at(1_700_000_000, 1_700_259_200), "3 天前");
        assert_eq!(relative_at(1_700_000_000, 1_701_000_000), "11月14日");
        assert_eq!(relative_at(1_700_000_000, 1_740_000_000), "2023-11-14");
    }
}
