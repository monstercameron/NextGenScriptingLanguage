//! Pure zero-dependency bounded linear-time Thompson NFA (Pike VM) regex engine
//! and linear-time shell-style glob matcher.
//!
//! Dialect (RE2-like, no backreferences, no lookaround):
//! - Literals (full Unicode scalar values)
//! - `.` (any char except `\n`, or any char with flag `s`)
//! - Anchors: `^`, `$` (line-aware with flag `m`), `\A`, `\z`, `\b`, `\B`
//! - Quantifiers: `*`, `+`, `?`, `{m}`, `{m,}`, `{m,n}` (greedy and lazy `*?`, `+?`, `??`, `{m,n}?`)
//! - Alternation `|`, groups `(...)`, `(?:...)`, named `(?P<name>...)` / `(?<name>...)`
//! - Inline flags: `(?i)`, `(?m)`, `(?s)`, `(?-ims)`, scoped `(?ims-ims:...)`
//! - Character classes: `[...]`, `[^...]`, ranges `a-z`, literal leading `]` / edge `-`
//! - Escapes: `\d`, `\D`, `\w`, `\W`, `\s`, `\S`, `\n`, `\r`, `\t`, `\f`, `\v`, `\0`,
//!   `\xHH`, `\uHHHH`, `\u{H...}`, and escaped literals
//! - `\d` = `[0-9]`, `\w` = `[A-Za-z0-9_]`, `\s` = `[ \t\n\r\x0b\x0c]` (RE2/ASCII semantics)
//!
//! Safety budgets prevent ReDoS, stack overflow, and memory amplification.

use super::{failed, invalid, AppletError};

pub(super) const MAX_PATTERN_BYTES: usize = 16 * 1024;
pub(super) const MAX_GROUPS: usize = 100;
pub(super) const MAX_REPETITIONS: usize = 1_000;
pub(super) const MAX_INSTRUCTIONS: usize = 8_192;
pub(super) const MAX_NESTING_DEPTH: usize = 64;
pub(super) const MAX_STEPS: usize = 50_000_000;
const CHECKPOINT_INTERVAL: usize = 256;
const UNSET: usize = usize::MAX;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Flags {
    pub case_insensitive: bool,
    pub multiline: bool,
    pub dot_all: bool,
}

pub(super) fn parse_flags(raw: &str) -> Result<Flags, String> {
    let mut flags = Flags::default();
    for ch in raw.chars() {
        match ch {
            'i' => flags.case_insensitive = true,
            'm' => flags.multiline = true,
            's' => flags.dot_all = true,
            other => {
                return Err(format!(
                    "unsupported regex flag {other:?}; expected combinations of i, m, s"
                ));
            }
        }
    }
    Ok(flags)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Match {
    pub start: usize,
    pub end: usize,
    pub groups: Vec<Option<(usize, usize)>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shorthand {
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

impl Shorthand {
    fn matches(self, ch: char) -> bool {
        match self {
            Self::Digit => ch.is_ascii_digit(),
            Self::NotDigit => !ch.is_ascii_digit(),
            Self::Word => is_word_char(ch),
            Self::NotWord => !is_word_char(ch),
            Self::Space => is_ascii_space(ch),
            Self::NotSpace => !is_ascii_space(ch),
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_ascii_space(ch: char) -> bool {
    matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn chars_match(actual: char, expected: char, case_insensitive: bool) -> bool {
    if actual == expected {
        return true;
    }
    if !case_insensitive {
        return false;
    }
    if actual.is_ascii() && expected.is_ascii() {
        return actual.eq_ignore_ascii_case(&expected);
    }
    actual.to_lowercase().eq(expected.to_lowercase())
}

fn range_matches(actual: char, low: char, high: char, case_insensitive: bool) -> bool {
    if low <= actual && actual <= high {
        return true;
    }
    if !case_insensitive {
        return false;
    }
    if actual.is_ascii_alphabetic() && low.is_ascii() && high.is_ascii() {
        let lower = actual.to_ascii_lowercase();
        let upper = actual.to_ascii_uppercase();
        return (low <= lower && lower <= high) || (low <= upper && upper <= high);
    }
    if low == high {
        return chars_match(actual, low, true);
    }
    let mut a_it = actual.to_lowercase();
    let mut l_it = low.to_lowercase();
    let mut h_it = high.to_lowercase();
    if let (Some(a), Some(l), Some(h)) = (a_it.next(), l_it.next(), h_it.next()) {
        if a_it.next().is_none() && l_it.next().is_none() && h_it.next().is_none() {
            return l <= a && a <= h;
        }
    }
    false
}

#[derive(Debug, Clone)]
struct CharClass {
    negated: bool,
    ranges: Vec<(char, char)>,
    shorthands: Vec<Shorthand>,
}

impl CharClass {
    fn matches(&self, ch: char, case_insensitive: bool) -> bool {
        let inside = self
            .ranges
            .iter()
            .any(|&(low, high)| range_matches(ch, low, high, case_insensitive))
            || self.shorthands.iter().any(|&kind| kind.matches(ch));
        inside != self.negated
    }
}

#[derive(Debug, Clone, Copy)]
enum AssertKind {
    StartText,
    EndText,
    StartLine,
    EndLine,
    WordBoundary,
    NotWordBoundary,
}

impl AssertKind {
    fn matches(
        self,
        text_len: usize,
        byte_pos: usize,
        prev_char: Option<char>,
        next_char: Option<char>,
    ) -> bool {
        match self {
            Self::StartText => byte_pos == 0,
            Self::EndText => byte_pos == text_len,
            Self::StartLine => byte_pos == 0 || prev_char == Some('\n'),
            Self::EndLine => byte_pos == text_len || next_char == Some('\n'),
            Self::WordBoundary => {
                let prev_word = prev_char.is_some_and(is_word_char);
                let next_word = next_char.is_some_and(is_word_char);
                prev_word != next_word
            }
            Self::NotWordBoundary => {
                let prev_word = prev_char.is_some_and(is_word_char);
                let next_word = next_char.is_some_and(is_word_char);
                prev_word == next_word
            }
        }
    }
}

#[derive(Debug, Clone)]
enum Ast {
    Empty,
    Literal {
        ch: char,
        case_insensitive: bool,
    },
    Any {
        dot_all: bool,
    },
    Class {
        class: CharClass,
        case_insensitive: bool,
    },
    Shorthand(Shorthand),
    Assert(AssertKind),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Group {
        index: usize,
        inner: Box<Ast>,
    },
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    flags: Flags,
    group_names: Vec<Option<String>>,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(src: &'a str, flags: Flags) -> Self {
        Self {
            src,
            pos: 0,
            flags,
            group_names: vec![None], // group 0 is the full match
            depth: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn consume_char(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn enter_depth(&mut self) -> Result<(), String> {
        self.depth += 1;
        if self.depth > MAX_NESTING_DEPTH {
            return Err(format!(
                "regex nesting exceeds the {MAX_NESTING_DEPTH}-level limit"
            ));
        }
        Ok(())
    }

    fn exit_depth(&mut self) {
        self.depth -= 1;
    }

    fn parse_alt(&mut self) -> Result<Ast, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.consume_char('|') {
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap_or(Ast::Empty))
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Ast, String> {
        let saved_flags = self.flags;
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, ')' | '|') {
                break;
            }
            if let Some(node) = self.parse_atom_or_directive()? {
                let quantified = self.parse_quantifier(node)?;
                items.push(quantified);
            }
        }
        // Wait: bare inline flags like `(?i)a` affect the rest of the enclosing
        // group (`parse_group` restores flags), NOT just a single concat branch
        // before `|`. Keep flags until enclosing group/pattern ends!
        let _ = saved_flags;
        match items.len() {
            0 => Ok(Ast::Empty),
            1 => Ok(items.pop().unwrap_or(Ast::Empty)),
            _ => Ok(Ast::Concat(items)),
        }
    }

    fn parse_atom_or_directive(&mut self) -> Result<Option<Ast>, String> {
        let ch = match self.peek() {
            Some(ch) => ch,
            None => return Ok(None),
        };
        match ch {
            '*' | '+' | '?' => Err(format!(
                "unexpected quantifier {ch:?} with nothing to repeat"
            )),
            '{' => {
                // Only treat `{` as a stray quantifier if it forms a valid `{m...}` repetition;
                // otherwise match literal `{` (RE2 / Rust regex compatibility).
                if self.peek_quantifier_brace().is_some() {
                    Err("unexpected quantifier '{' with nothing to repeat".to_owned())
                } else {
                    self.bump();
                    Ok(Some(Ast::Literal {
                        ch: '{',
                        case_insensitive: self.flags.case_insensitive,
                    }))
                }
            }
            '(' => self.parse_group(),
            '[' => {
                self.bump();
                let class = self.parse_class()?;
                Ok(Some(Ast::Class {
                    class,
                    case_insensitive: self.flags.case_insensitive,
                }))
            }
            '.' => {
                self.bump();
                Ok(Some(Ast::Any {
                    dot_all: self.flags.dot_all,
                }))
            }
            '^' => {
                self.bump();
                Ok(Some(Ast::Assert(if self.flags.multiline {
                    AssertKind::StartLine
                } else {
                    AssertKind::StartText
                })))
            }
            '$' => {
                self.bump();
                Ok(Some(Ast::Assert(if self.flags.multiline {
                    AssertKind::EndLine
                } else {
                    AssertKind::EndText
                })))
            }
            '\\' => {
                self.bump();
                Ok(Some(self.parse_escape()?))
            }
            literal => {
                self.bump();
                Ok(Some(Ast::Literal {
                    ch: literal,
                    case_insensitive: self.flags.case_insensitive,
                }))
            }
        }
    }

    fn parse_group(&mut self) -> Result<Option<Ast>, String> {
        self.bump(); // '('
        self.enter_depth()?;
        let saved_flags = self.flags;
        let result = self.parse_group_body(saved_flags);
        self.exit_depth();
        result
    }

    fn parse_group_body(&mut self, saved_flags: Flags) -> Result<Option<Ast>, String> {
        if self.consume_char('?') {
            match self.peek() {
                Some(':') => {
                    self.bump();
                    let inner = self.parse_alt()?;
                    if !self.consume_char(')') {
                        return Err("unclosed non-capturing group '(?:'".to_owned());
                    }
                    self.flags = saved_flags;
                    return Ok(Some(inner));
                }
                Some('=') | Some('!') => {
                    return Err(
                        "lookaround assertions are not supported by the linear-time regex engine"
                            .to_owned(),
                    );
                }
                Some('>') => {
                    return Err(
                        "atomic groups are not supported by the linear-time regex engine"
                            .to_owned(),
                    );
                }
                Some('<') => {
                    self.bump();
                    if matches!(self.peek(), Some('=' | '!')) {
                        return Err(
                            "lookbehind assertions are not supported by the linear-time regex engine"
                                .to_owned(),
                        );
                    }
                    let name = self.parse_group_name('>')?;
                    let index = self.alloc_group(Some(name))?;
                    let inner = self.parse_alt()?;
                    if !self.consume_char(')') {
                        return Err("unclosed named capture group".to_owned());
                    }
                    self.flags = saved_flags;
                    return Ok(Some(Ast::Group {
                        index,
                        inner: Box::new(inner),
                    }));
                }
                Some('P') => {
                    self.bump();
                    if !self.consume_char('<') {
                        return Err("expected '<' after '(?P' in named capture group".to_owned());
                    }
                    let name = self.parse_group_name('>')?;
                    let index = self.alloc_group(Some(name))?;
                    let inner = self.parse_alt()?;
                    if !self.consume_char(')') {
                        return Err("unclosed named capture group".to_owned());
                    }
                    self.flags = saved_flags;
                    return Ok(Some(Ast::Group {
                        index,
                        inner: Box::new(inner),
                    }));
                }
                Some('i' | 'm' | 's' | '-') => {
                    let mut next_flags = self.flags;
                    let mut negating = false;
                    let mut saw_flag = false;
                    while let Some(ch) = self.peek() {
                        match ch {
                            'i' => {
                                next_flags.case_insensitive = !negating;
                                saw_flag = true;
                                self.bump();
                            }
                            'm' => {
                                next_flags.multiline = !negating;
                                saw_flag = true;
                                self.bump();
                            }
                            's' => {
                                next_flags.dot_all = !negating;
                                saw_flag = true;
                                self.bump();
                            }
                            '-' if !negating => {
                                negating = true;
                                self.bump();
                            }
                            ')' => {
                                if !saw_flag {
                                    return Err("empty inline flag directive".to_owned());
                                }
                                self.bump();
                                self.flags = next_flags;
                                return Ok(None);
                            }
                            ':' => {
                                if !saw_flag {
                                    return Err("empty scoped inline flag directive".to_owned());
                                }
                                self.bump();
                                self.flags = next_flags;
                                let inner = self.parse_alt()?;
                                if !self.consume_char(')') {
                                    return Err("unclosed scoped flag group".to_owned());
                                }
                                self.flags = saved_flags;
                                return Ok(Some(inner));
                            }
                            other => {
                                return Err(format!("unsupported inline regex flag {other:?}"));
                            }
                        }
                    }
                    return Err("unclosed inline flag directive".to_owned());
                }
                Some(other) => {
                    return Err(format!("unsupported group modifier '(?{other}'"));
                }
                None => return Err("unterminated group modifier '(?'".to_owned()),
            }
        }
        let index = self.alloc_group(None)?;
        let inner = self.parse_alt()?;
        if !self.consume_char(')') {
            return Err("unclosed capture group '('".to_owned());
        }
        self.flags = saved_flags;
        Ok(Some(Ast::Group {
            index,
            inner: Box::new(inner),
        }))
    }

    fn alloc_group(&mut self, name: Option<String>) -> Result<usize, String> {
        let index = self.group_names.len();
        if index >= MAX_GROUPS {
            return Err(format!(
                "regex exceeds the {MAX_GROUPS}-group limit (including group 0)"
            ));
        }
        if let Some(ref candidate) = name {
            if self
                .group_names
                .iter()
                .any(|existing| existing.as_deref() == Some(candidate.as_str()))
            {
                return Err(format!("duplicate capture group name {candidate:?}"));
            }
        }
        self.group_names.push(name);
        Ok(index)
    }

    fn parse_group_name(&mut self, terminator: char) -> Result<String, String> {
        let mut name = String::new();
        while let Some(ch) = self.peek() {
            if ch == terminator {
                self.bump();
                if name.is_empty() {
                    return Err("capture group name cannot be empty".to_owned());
                }
                return Ok(name);
            }
            let valid = if name.is_empty() {
                ch.is_ascii_alphabetic() || ch == '_'
            } else {
                ch.is_ascii_alphanumeric() || ch == '_'
            };
            if !valid {
                return Err(format!("invalid character {ch:?} in capture group name"));
            }
            name.push(ch);
            self.bump();
        }
        Err("unterminated capture group name".to_owned())
    }

    fn parse_quantifier(&mut self, atom: Ast) -> Result<Ast, String> {
        let (min, max) = match self.peek() {
            Some('*') => {
                self.bump();
                (0, None)
            }
            Some('+') => {
                self.bump();
                (1, None)
            }
            Some('?') => {
                self.bump();
                (0, Some(1))
            }
            Some('{') => match self.parse_brace_quantifier()? {
                Some(bounds) => bounds,
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        // Reject zero-width-only assertions with quantifiers? RE2 allows them;
        // our Pike VM handles epsilon loops cleanly, so accept them safely.
        let greedy = !self.consume_char('?');
        Ok(Ast::Repeat {
            inner: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    fn peek_quantifier_brace(&self) -> Option<(usize, Option<usize>, usize)> {
        let rest = &self.src[self.pos..];
        let after_open = rest.strip_prefix('{')?;
        let bytes = after_open.as_bytes();
        let mut i = 0;
        let min_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == min_start {
            return None;
        }
        let min: usize = after_open[min_start..i].parse().ok()?;
        if i < bytes.len() && bytes[i] == b'}' {
            return Some((min, Some(min), 1 + i + 1));
        }
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
            let max_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'}' {
                let max = if i == max_start {
                    None
                } else {
                    Some(after_open[max_start..i].parse().ok()?)
                };
                return Some((min, max, 1 + i + 1));
            }
        }
        None
    }

    fn parse_brace_quantifier(&mut self) -> Result<Option<(usize, Option<usize>)>, String> {
        let Some((min, max, len)) = self.peek_quantifier_brace() else {
            return Ok(None);
        };
        if min > MAX_REPETITIONS || max.is_some_and(|m| m > MAX_REPETITIONS) {
            return Err(format!(
                "quantifier repetition count exceeds the {MAX_REPETITIONS} limit"
            ));
        }
        if let Some(m) = max {
            if m < min {
                return Err(format!("invalid repetition range {{{min},{m}}}"));
            }
        }
        self.pos += len;
        Ok(Some((min, max)))
    }

    fn parse_escape(&mut self) -> Result<Ast, String> {
        let ch = self
            .bump()
            .ok_or_else(|| "trailing backslash in regex".to_owned())?;
        match ch {
            'd' => Ok(Ast::Shorthand(Shorthand::Digit)),
            'D' => Ok(Ast::Shorthand(Shorthand::NotDigit)),
            'w' => Ok(Ast::Shorthand(Shorthand::Word)),
            'W' => Ok(Ast::Shorthand(Shorthand::NotWord)),
            's' => Ok(Ast::Shorthand(Shorthand::Space)),
            'S' => Ok(Ast::Shorthand(Shorthand::NotSpace)),
            'A' => Ok(Ast::Assert(AssertKind::StartText)),
            'z' => Ok(Ast::Assert(AssertKind::EndText)),
            'b' => Ok(Ast::Assert(AssertKind::WordBoundary)),
            'B' => Ok(Ast::Assert(AssertKind::NotWordBoundary)),
            '1'..='9' => {
                Err("backreferences are not supported by the linear-time regex engine".to_owned())
            }
            other => {
                let lit = self.finish_char_escape(other)?;
                Ok(Ast::Literal {
                    ch: lit,
                    case_insensitive: self.flags.case_insensitive,
                })
            }
        }
    }

    fn finish_char_escape(&mut self, ch: char) -> Result<char, String> {
        match ch {
            'n' => Ok('\n'),
            'r' => Ok('\r'),
            't' => Ok('\t'),
            'f' => Ok('\x0c'),
            'v' => Ok('\x0b'),
            '0' => Ok('\0'),
            'x' => self.parse_hex_escape(2),
            'u' => {
                if self.consume_char('{') {
                    let mut hex = String::new();
                    while let Some(digit) = self.peek() {
                        if digit == '}' {
                            self.bump();
                            if hex.is_empty() || hex.len() > 6 {
                                return Err("invalid \\u{...} escape length".to_owned());
                            }
                            let code = u32::from_str_radix(&hex, 16)
                                .map_err(|_| format!("invalid hex escape \\u{{{hex}}}"))?;
                            return char::from_u32(code)
                                .ok_or_else(|| format!("invalid Unicode scalar \\u{{{hex}}}"));
                        }
                        if !digit.is_ascii_hexdigit() {
                            return Err(format!("invalid hex digit {digit:?} in \\u{{...}}"));
                        }
                        hex.push(digit);
                        self.bump();
                    }
                    Err("unterminated \\u{...} escape".to_owned())
                } else {
                    self.parse_hex_escape(4)
                }
            }
            literal => Ok(literal),
        }
    }

    fn parse_hex_escape(&mut self, digits: usize) -> Result<char, String> {
        let mut hex = String::with_capacity(digits);
        for _ in 0..digits {
            let ch = self
                .bump()
                .ok_or_else(|| format!("incomplete hex escape (expected {digits} digits)"))?;
            if !ch.is_ascii_hexdigit() {
                return Err(format!("invalid hex digit {ch:?} in escape"));
            }
            hex.push(ch);
        }
        let code =
            u32::from_str_radix(&hex, 16).map_err(|_| format!("invalid hex escape \\x{hex}"))?;
        char::from_u32(code).ok_or_else(|| format!("invalid Unicode scalar value 0x{hex}"))
    }

    fn parse_class(&mut self) -> Result<CharClass, String> {
        let negated = self.consume_char('^');
        let mut ranges = Vec::new();
        let mut shorthands = Vec::new();
        let mut first = true;
        loop {
            let ch = self
                .bump()
                .ok_or_else(|| "unterminated character class '['".to_owned())?;
            if ch == ']' && !first {
                break;
            }
            first = false;
            if ch == '\\' {
                let esc = self
                    .bump()
                    .ok_or_else(|| "trailing backslash inside character class".to_owned())?;
                match esc {
                    'd' => {
                        shorthands.push(Shorthand::Digit);
                        continue;
                    }
                    'D' => {
                        shorthands.push(Shorthand::NotDigit);
                        continue;
                    }
                    'w' => {
                        shorthands.push(Shorthand::Word);
                        continue;
                    }
                    'W' => {
                        shorthands.push(Shorthand::NotWord);
                        continue;
                    }
                    's' => {
                        shorthands.push(Shorthand::Space);
                        continue;
                    }
                    'S' => {
                        shorthands.push(Shorthand::NotSpace);
                        continue;
                    }
                    other => {
                        let low = self.finish_char_escape(other)?;
                        self.finish_class_item(low, &mut ranges)?;
                        continue;
                    }
                }
            }
            self.finish_class_item(ch, &mut ranges)?;
        }
        Ok(CharClass {
            negated,
            ranges,
            shorthands,
        })
    }

    fn finish_class_item(
        &mut self,
        low: char,
        ranges: &mut Vec<(char, char)>,
    ) -> Result<(), String> {
        if self.peek() == Some('-') {
            let after_dash = self.src[self.pos + 1..].chars().next();
            if after_dash.is_some_and(|next| next != ']') {
                self.bump(); // '-'
                let high_raw = self
                    .bump()
                    .ok_or_else(|| "unterminated character class range".to_owned())?;
                let high = if high_raw == '\\' {
                    let esc = self
                        .bump()
                        .ok_or_else(|| "trailing backslash in character class range".to_owned())?;
                    if matches!(esc, 'd' | 'D' | 'w' | 'W' | 's' | 'S') {
                        return Err(format!(
                            "shorthand class \\{esc} cannot be the end of a character range"
                        ));
                    }
                    self.finish_char_escape(esc)?
                } else {
                    high_raw
                };
                if high < low {
                    return Err(format!(
                        "reversed character range {low:?}-{high:?} in character class"
                    ));
                }
                ranges.push((low, high));
                return Ok(());
            }
        }
        ranges.push((low, low));
        Ok(())
    }
}

#[derive(Debug, Clone)]
enum Inst {
    Match,
    Char {
        expected: char,
        case_insensitive: bool,
        next: usize,
    },
    Any {
        dot_all: bool,
        next: usize,
    },
    Class {
        class_idx: usize,
        case_insensitive: bool,
        next: usize,
    },
    Shorthand {
        kind: Shorthand,
        next: usize,
    },
    Assert {
        kind: AssertKind,
        next: usize,
    },
    Split {
        primary: usize,
        secondary: usize,
    },
    Jump {
        target: usize,
    },
    Save {
        slot: usize,
        next: usize,
    },
}

struct Compiler {
    insts: Vec<Inst>,
    classes: Vec<CharClass>,
}

impl Compiler {
    fn new() -> Self {
        Self {
            insts: Vec::new(),
            classes: Vec::new(),
        }
    }

    fn emit(&mut self, inst: Inst) -> Result<usize, String> {
        if self.insts.len() >= MAX_INSTRUCTIONS {
            return Err(format!(
                "compiled regex exceeds the {MAX_INSTRUCTIONS}-instruction limit"
            ));
        }
        let pc = self.insts.len();
        self.insts.push(inst);
        Ok(pc)
    }

    fn patch_jump(&mut self, pc: usize, target: usize) {
        match &mut self.insts[pc] {
            Inst::Jump { target: slot } => *slot = target,
            Inst::Char { next, .. }
            | Inst::Any { next, .. }
            | Inst::Class { next, .. }
            | Inst::Shorthand { next, .. }
            | Inst::Assert { next, .. }
            | Inst::Save { next, .. } => *next = target,
            Inst::Split { primary, secondary } => {
                if *primary == UNSET {
                    *primary = target;
                }
                if *secondary == UNSET {
                    *secondary = target;
                }
            }
            Inst::Match => {}
        }
    }

    fn compile_root(&mut self, ast: &Ast) -> Result<(), String> {
        let start_save = self.emit(Inst::Save {
            slot: 0,
            next: UNSET,
        })?;
        let (body_start, body_exits) = self.compile_node(ast)?;
        self.patch_jump(start_save, body_start);
        let end_save = self.emit(Inst::Save {
            slot: 1,
            next: UNSET,
        })?;
        for exit in body_exits {
            self.patch_jump(exit, end_save);
        }
        let match_pc = self.emit(Inst::Match)?;
        self.patch_jump(end_save, match_pc);
        Ok(())
    }

    /// Returns `(entry_pc, list of dangling exit pcs whose `next`/`target`/UNSET split arm should be patched)`.
    fn compile_node(&mut self, ast: &Ast) -> Result<(usize, Vec<usize>), String> {
        match ast {
            Ast::Empty => {
                let pc = self.emit(Inst::Jump { target: UNSET })?;
                Ok((pc, vec![pc]))
            }
            Ast::Literal {
                ch,
                case_insensitive,
            } => {
                let pc = self.emit(Inst::Char {
                    expected: *ch,
                    case_insensitive: *case_insensitive,
                    next: UNSET,
                })?;
                Ok((pc, vec![pc]))
            }
            Ast::Any { dot_all } => {
                let pc = self.emit(Inst::Any {
                    dot_all: *dot_all,
                    next: UNSET,
                })?;
                Ok((pc, vec![pc]))
            }
            Ast::Class {
                class,
                case_insensitive,
            } => {
                let class_idx = self.classes.len();
                self.classes.push(class.clone());
                let pc = self.emit(Inst::Class {
                    class_idx,
                    case_insensitive: *case_insensitive,
                    next: UNSET,
                })?;
                Ok((pc, vec![pc]))
            }
            Ast::Shorthand(kind) => {
                let pc = self.emit(Inst::Shorthand {
                    kind: *kind,
                    next: UNSET,
                })?;
                Ok((pc, vec![pc]))
            }
            Ast::Assert(kind) => {
                let pc = self.emit(Inst::Assert {
                    kind: *kind,
                    next: UNSET,
                })?;
                Ok((pc, vec![pc]))
            }
            Ast::Concat(items) => {
                let mut iter = items.iter();
                let Some(first) = iter.next() else {
                    let pc = self.emit(Inst::Jump { target: UNSET })?;
                    return Ok((pc, vec![pc]));
                };
                let (entry, mut exits) = self.compile_node(first)?;
                for item in iter {
                    let (next_entry, next_exits) = self.compile_node(item)?;
                    for exit in exits {
                        self.patch_jump(exit, next_entry);
                    }
                    exits = next_exits;
                }
                Ok((entry, exits))
            }
            Ast::Alt(branches) => {
                let mut iter = branches.iter();
                let Some(first) = iter.next() else {
                    let pc = self.emit(Inst::Jump { target: UNSET })?;
                    return Ok((pc, vec![pc]));
                };
                let (mut entry, mut exits) = self.compile_node(first)?;
                for branch in iter {
                    let split_pc = self.emit(Inst::Split {
                        primary: entry,
                        secondary: UNSET,
                    })?;
                    let (right_entry, right_exits) = self.compile_node(branch)?;
                    if let Inst::Split { secondary, .. } = &mut self.insts[split_pc] {
                        *secondary = right_entry;
                    }
                    entry = split_pc;
                    exits.extend(right_exits);
                }
                Ok((entry, exits))
            }
            Ast::Group { index, inner } => {
                let open = self.emit(Inst::Save {
                    slot: index * 2,
                    next: UNSET,
                })?;
                let (inner_entry, inner_exits) = self.compile_node(inner)?;
                self.patch_jump(open, inner_entry);
                let close = self.emit(Inst::Save {
                    slot: index * 2 + 1,
                    next: UNSET,
                })?;
                for exit in inner_exits {
                    self.patch_jump(exit, close);
                }
                Ok((open, vec![close]))
            }
            Ast::Repeat {
                inner,
                min,
                max,
                greedy,
            } => self.compile_repeat(inner, *min, *max, *greedy),
        }
    }

    fn compile_repeat(
        &mut self,
        inner: &Ast,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    ) -> Result<(usize, Vec<usize>), String> {
        // Note: build required copies first, then optional/unbounded tail.
        let mut head_entry: Option<usize> = None;
        let mut tail_exits: Vec<usize> = Vec::new();

        for _ in 0..min {
            let (entry, exits) = self.compile_node(inner)?;
            if head_entry.is_none() {
                head_entry = Some(entry);
            } else {
                for prev in tail_exits {
                    self.patch_jump(prev, entry);
                }
            }
            tail_exits = exits;
        }

        match max {
            None => {
                // `inner*` (greedy: primary = inner, secondary = exit)
                let (body_entry, body_exits) = self.compile_node(inner)?;
                let split_pc = self.emit(Inst::Split {
                    primary: if greedy { body_entry } else { UNSET },
                    secondary: if greedy { UNSET } else { body_entry },
                })?;
                for exit in body_exits {
                    self.patch_jump(exit, split_pc);
                }
                if head_entry.is_none() {
                    head_entry = Some(split_pc);
                } else {
                    for prev in tail_exits {
                        self.patch_jump(prev, split_pc);
                    }
                }
                tail_exits = vec![split_pc];
            }
            Some(upper) => {
                for _ in min..upper {
                    let (body_entry, mut body_exits) = self.compile_node(inner)?;
                    let split_pc = self.emit(Inst::Split {
                        primary: if greedy { body_entry } else { UNSET },
                        secondary: if greedy { UNSET } else { body_entry },
                    })?;
                    if head_entry.is_none() {
                        head_entry = Some(split_pc);
                    } else {
                        for prev in tail_exits {
                            self.patch_jump(prev, split_pc);
                        }
                    }
                    body_exits.push(split_pc);
                    tail_exits = body_exits;
                }
            }
        }

        match head_entry {
            Some(entry) => Ok((entry, tail_exits)),
            None => {
                let pc = self.emit(Inst::Jump { target: UNSET })?;
                Ok((pc, vec![pc]))
            }
        }
    }
}

struct SlotPool {
    stride: usize,
    data: Vec<usize>,
    refs: Vec<u32>,
    free: Vec<usize>,
}

impl SlotPool {
    fn new(num_groups: usize) -> Self {
        Self {
            stride: num_groups * 2,
            data: Vec::new(),
            refs: Vec::new(),
            free: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.data.clear();
        self.refs.clear();
        self.free.clear();
    }

    fn alloc_empty(&mut self) -> usize {
        if let Some(id) = self.free.pop() {
            let start = id * self.stride;
            self.data[start..start + self.stride].fill(UNSET);
            self.refs[id] = 1;
            id
        } else {
            let id = self.refs.len();
            self.data.resize(self.data.len() + self.stride, UNSET);
            self.refs.push(1);
            id
        }
    }

    fn retain(&mut self, id: usize) {
        self.refs[id] = self.refs[id].saturating_add(1);
    }

    fn release(&mut self, id: usize) {
        debug_assert!(self.refs[id] > 0);
        self.refs[id] -= 1;
        if self.refs[id] == 0 {
            self.free.push(id);
        }
    }

    fn cow_set(&mut self, id: usize, slot: usize, value: usize) -> usize {
        if self.refs[id] == 1 {
            self.data[id * self.stride + slot] = value;
            id
        } else {
            self.refs[id] -= 1;
            let new_id = self.alloc_empty();
            let src = id * self.stride;
            let dst = new_id * self.stride;
            self.data.copy_within(src..src + self.stride, dst);
            self.data[dst + slot] = value;
            new_id
        }
    }

    fn extract(&self, id: usize) -> Vec<Option<(usize, usize)>> {
        let base = id * self.stride;
        let num_groups = self.stride / 2;
        let mut groups = Vec::with_capacity(num_groups);
        for g in 0..num_groups {
            let start = self.data[base + g * 2];
            let end = self.data[base + g * 2 + 1];
            if start != UNSET && end != UNSET {
                groups.push(Some((start, end)));
            } else {
                groups.push(None);
            }
        }
        groups
    }
}

#[derive(Clone, Copy)]
struct Thread {
    pc: usize,
    slot_id: usize,
}

struct Matcher<'a> {
    regex: &'a Regex,
    seen: Vec<u32>,
    gen: u32,
    curr: Vec<Thread>,
    next: Vec<Thread>,
    stack: Vec<Thread>,
    pool: SlotPool,
    steps: usize,
    since_checkpoint: usize,
}

impl<'a> Matcher<'a> {
    fn new(regex: &'a Regex) -> Self {
        Self {
            regex,
            seen: vec![0; regex.insts.len()],
            gen: 0,
            curr: Vec::new(),
            next: Vec::new(),
            stack: Vec::new(),
            pool: SlotPool::new(regex.group_names.len()),
            steps: 0,
            since_checkpoint: 0,
        }
    }

    fn next_gen(&mut self) -> u32 {
        if self.gen == u32::MAX {
            self.seen.fill(0);
            self.gen = 1;
        } else {
            self.gen += 1;
        }
        self.gen
    }

    fn bump_step(
        &mut self,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<(), AppletError> {
        self.steps += 1;
        if self.steps > MAX_STEPS {
            return Err(failed(
                "regex_limit",
                format!("regex match exceeded the {MAX_STEPS}-step execution budget"),
            ));
        }
        self.since_checkpoint += 1;
        if self.since_checkpoint >= CHECKPOINT_INTERVAL {
            self.since_checkpoint = 0;
            checkpoint()?;
        }
        Ok(())
    }

    fn add_thread(
        &mut self,
        pc: usize,
        slot_id: usize,
        text_len: usize,
        byte_pos: usize,
        prev_char: Option<char>,
        next_char: Option<char>,
        gen: u32,
        out_is_next: bool,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<(), AppletError> {
        self.stack.clear();
        self.stack.push(Thread { pc, slot_id });
        while let Some(thread) = self.stack.pop() {
            if let Err(err) = self.bump_step(checkpoint) {
                self.pool.release(thread.slot_id);
                for rem in self.stack.drain(..) {
                    self.pool.release(rem.slot_id);
                }
                return Err(err);
            }
            if self.seen[thread.pc] == gen {
                self.pool.release(thread.slot_id);
                continue;
            }
            self.seen[thread.pc] = gen;
            match self.regex.insts[thread.pc] {
                Inst::Jump { target } => {
                    self.stack.push(Thread {
                        pc: target,
                        slot_id: thread.slot_id,
                    });
                }
                Inst::Split { primary, secondary } => {
                    self.pool.retain(thread.slot_id);
                    // Push secondary first so LIFO pops primary first, keeping leftmost-first priority.
                    self.stack.push(Thread {
                        pc: secondary,
                        slot_id: thread.slot_id,
                    });
                    self.stack.push(Thread {
                        pc: primary,
                        slot_id: thread.slot_id,
                    });
                }
                Inst::Save { slot, next } => {
                    let next_slot_id = self.pool.cow_set(thread.slot_id, slot, byte_pos);
                    self.stack.push(Thread {
                        pc: next,
                        slot_id: next_slot_id,
                    });
                }
                Inst::Assert { kind, next } => {
                    if kind.matches(text_len, byte_pos, prev_char, next_char) {
                        self.stack.push(Thread {
                            pc: next,
                            slot_id: thread.slot_id,
                        });
                    } else {
                        self.pool.release(thread.slot_id);
                    }
                }
                Inst::Match
                | Inst::Char { .. }
                | Inst::Any { .. }
                | Inst::Class { .. }
                | Inst::Shorthand { .. } => {
                    if out_is_next {
                        self.next.push(thread);
                    } else {
                        self.curr.push(thread);
                    }
                }
            }
        }
        Ok(())
    }

    fn find_at(
        &mut self,
        text: &str,
        start_byte: usize,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<Option<Match>, AppletError> {
        if start_byte > text.len() {
            return Ok(None);
        }
        self.curr.clear();
        self.next.clear();
        self.pool.reset();
        let text_len = text.len();
        let mut byte_pos = start_byte;
        let mut prev_char = text[..start_byte].chars().next_back();
        let mut best_match: Option<Vec<Option<(usize, usize)>>> = None;

        // Seed initial thread at `start_byte`.
        let mut curr_gen = self.next_gen();
        let initial_slots = self.pool.alloc_empty();
        let first_next = text[byte_pos..].chars().next();
        self.add_thread(
            0,
            initial_slots,
            text_len,
            byte_pos,
            prev_char,
            first_next,
            curr_gen,
            false,
            checkpoint,
        )?;

        loop {
            let next_char = text[byte_pos..].chars().next();
            let after_byte = next_char.map_or(byte_pos, |ch| byte_pos + ch.len_utf8());
            let after_next_char = if next_char.is_some() {
                text[after_byte..].chars().next()
            } else {
                None
            };
            let next_gen = self.next_gen();
            self.next.clear();

            for i in 0..self.curr.len() {
                let thread = self.curr[i];
                if let Err(err) = self.bump_step(checkpoint) {
                    for rem in self.curr.drain(i..) {
                        self.pool.release(rem.slot_id);
                    }
                    for rem in self.next.drain(..) {
                        self.pool.release(rem.slot_id);
                    }
                    return Err(err);
                }
                match self.regex.insts[thread.pc] {
                    Inst::Match => {
                        best_match = Some(self.pool.extract(thread.slot_id));
                        self.pool.release(thread.slot_id);
                        for rem in &self.curr[i + 1..] {
                            self.pool.release(rem.slot_id);
                        }
                        break;
                    }
                    Inst::Char {
                        expected,
                        case_insensitive,
                        next,
                    } => {
                        if let Some(ch) = next_char {
                            if chars_match(ch, expected, case_insensitive) {
                                self.add_thread(
                                    next,
                                    thread.slot_id,
                                    text_len,
                                    after_byte,
                                    Some(ch),
                                    after_next_char,
                                    next_gen,
                                    true,
                                    checkpoint,
                                )?;
                                continue;
                            }
                        }
                        self.pool.release(thread.slot_id);
                    }
                    Inst::Any { dot_all, next } => {
                        if let Some(ch) = next_char {
                            if dot_all || ch != '\n' {
                                self.add_thread(
                                    next,
                                    thread.slot_id,
                                    text_len,
                                    after_byte,
                                    Some(ch),
                                    after_next_char,
                                    next_gen,
                                    true,
                                    checkpoint,
                                )?;
                                continue;
                            }
                        }
                        self.pool.release(thread.slot_id);
                    }
                    Inst::Class {
                        class_idx,
                        case_insensitive,
                        next,
                    } => {
                        if let Some(ch) = next_char {
                            if self.regex.classes[class_idx].matches(ch, case_insensitive) {
                                self.add_thread(
                                    next,
                                    thread.slot_id,
                                    text_len,
                                    after_byte,
                                    Some(ch),
                                    after_next_char,
                                    next_gen,
                                    true,
                                    checkpoint,
                                )?;
                                continue;
                            }
                        }
                        self.pool.release(thread.slot_id);
                    }
                    Inst::Shorthand { kind, next } => {
                        if let Some(ch) = next_char {
                            if kind.matches(ch) {
                                self.add_thread(
                                    next,
                                    thread.slot_id,
                                    text_len,
                                    after_byte,
                                    Some(ch),
                                    after_next_char,
                                    next_gen,
                                    true,
                                    checkpoint,
                                )?;
                                continue;
                            }
                        }
                        self.pool.release(thread.slot_id);
                    }
                    _ => {
                        self.pool.release(thread.slot_id);
                    }
                }
            }
            self.curr.clear();

            if next_char.is_none() {
                // Processed EOF.
                break;
            }
            std::mem::swap(&mut self.curr, &mut self.next);
            byte_pos = after_byte;
            prev_char = next_char;
            curr_gen = next_gen;

            if best_match.is_none() {
                if !self.regex.anchored_start {
                    let fresh = self.pool.alloc_empty();
                    self.add_thread(
                        0,
                        fresh,
                        text_len,
                        byte_pos,
                        prev_char,
                        after_next_char,
                        curr_gen,
                        false,
                        checkpoint,
                    )?;
                } else if self.curr.is_empty() {
                    break;
                }
            } else if self.curr.is_empty() {
                break;
            }
        }

        // Release any leftover threads in `next` (only possible after EOF match branch).
        for rem in self.next.drain(..) {
            self.pool.release(rem.slot_id);
        }

        Ok(best_match.map(|groups| {
            let (start, end) = groups.first().copied().flatten().unwrap_or((0, 0));
            Match { start, end, groups }
        }))
    }
}

pub(super) struct Regex {
    insts: Vec<Inst>,
    classes: Vec<CharClass>,
    group_names: Vec<Option<String>>,
    anchored_start: bool,
}

impl Regex {
    pub(super) fn compile(pattern: &str, flags: Flags) -> Result<Self, String> {
        if pattern.len() > MAX_PATTERN_BYTES {
            return Err(format!(
                "regex pattern exceeds the {MAX_PATTERN_BYTES}-byte limit"
            ));
        }
        let mut parser = Parser::new(pattern, flags);
        let ast = parser.parse_alt()?;
        if parser.pos != pattern.len() {
            let next = parser.peek().unwrap_or('\0');
            return Err(format!("unexpected character {next:?} in regex"));
        }
        let anchored_start = ast_anchored_start(&ast);
        let mut compiler = Compiler::new();
        compiler.compile_root(&ast)?;
        Ok(Self {
            insts: compiler.insts,
            classes: compiler.classes,
            group_names: parser.group_names,
            anchored_start,
        })
    }

    pub(super) fn group_names(&self) -> &[Option<String>] {
        &self.group_names
    }

    pub(super) fn find(
        &self,
        text: &str,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<Option<Match>, AppletError> {
        let mut matcher = Matcher::new(self);
        matcher.find_at(text, 0, checkpoint)
    }

    pub(super) fn find_all(
        &self,
        text: &str,
        limit: Option<usize>,
        max_matches: usize,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<Vec<Match>, AppletError> {
        let mut matcher = Matcher::new(self);
        let mut matches = Vec::new();
        let mut search_pos = 0usize;
        let mut last_end: Option<usize> = None;
        let cap = limit.unwrap_or(max_matches).min(max_matches);
        while matches.len() < cap {
            let Some(m) = matcher.find_at(text, search_pos, checkpoint)? else {
                break;
            };
            if m.start == m.end && last_end == Some(m.start) {
                if m.end == text.len() {
                    break;
                }
                search_pos = next_char_boundary(text, m.end);
                continue;
            }
            let next_search = if m.start == m.end {
                if m.end == text.len() {
                    matches.push(m);
                    break;
                }
                next_char_boundary(text, m.end)
            } else {
                m.end
            };
            last_end = Some(m.end);
            matches.push(m);
            search_pos = next_search;
        }
        if limit.is_none() && matches.len() == max_matches {
            // Check whether one more match exists beyond the limit.
            if let Some(extra) = matcher.find_at(text, search_pos, checkpoint)? {
                if !(extra.start == extra.end
                    && last_end == Some(extra.start)
                    && extra.end == text.len())
                {
                    return Err(invalid(format!(
                        "regex match count exceeds the {max_matches}-match limit"
                    )));
                }
            }
        }
        Ok(matches)
    }

    pub(super) fn replace(
        &self,
        text: &str,
        replacement: &str,
        replace_all: bool,
        max_output_bytes: usize,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<String, AppletError> {
        let mut matcher = Matcher::new(self);
        let mut out = String::with_capacity(text.len().min(max_output_bytes));
        let mut copied = 0usize;
        let mut search_pos = 0usize;
        let mut last_end: Option<usize> = None;

        loop {
            let Some(m) = matcher.find_at(text, search_pos, checkpoint)? else {
                break;
            };
            if m.start == m.end && last_end == Some(m.start) {
                if m.end == text.len() {
                    break;
                }
                search_pos = next_char_boundary(text, m.end);
                continue;
            }
            push_checked(&mut out, &text[copied..m.start], max_output_bytes)?;
            expand_replacement(
                replacement,
                text,
                &m,
                &self.group_names,
                &mut out,
                max_output_bytes,
            )?;
            copied = m.end;
            last_end = Some(m.end);
            if !replace_all {
                break;
            }
            if m.start == m.end {
                if m.end == text.len() {
                    break;
                }
                search_pos = next_char_boundary(text, m.end);
            } else {
                search_pos = m.end;
            }
        }
        push_checked(&mut out, &text[copied..], max_output_bytes)?;
        Ok(out)
    }

    pub(super) fn split(
        &self,
        text: &str,
        limit: Option<usize>,
        max_items: usize,
        checkpoint: &dyn Fn() -> Result<(), AppletError>,
    ) -> Result<Vec<String>, AppletError> {
        let mut matcher = Matcher::new(self);
        let mut items = Vec::new();
        if limit == Some(1) {
            items.push(text.to_owned());
            return Ok(items);
        }
        let mut copied = 0usize;
        let mut search_pos = 0usize;
        let mut last_end: Option<usize> = None;
        let item_cap = limit.unwrap_or(max_items);

        loop {
            if items.len() + 1 >= item_cap && limit.is_some() {
                break;
            }
            let Some(m) = matcher.find_at(text, search_pos, checkpoint)? else {
                break;
            };
            if m.start == m.end && last_end == Some(m.start) {
                if m.end == text.len() {
                    break;
                }
                search_pos = next_char_boundary(text, m.end);
                continue;
            }
            if items.len() >= max_items {
                return Err(invalid(format!(
                    "text.regex_split output exceeds the {max_items}-item limit"
                )));
            }
            items.push(text[copied..m.start].to_owned());
            copied = m.end;
            last_end = Some(m.end);
            if m.start == m.end {
                if m.end == text.len() {
                    break;
                }
                search_pos = next_char_boundary(text, m.end);
            } else {
                search_pos = m.end;
            }
        }
        if items.len() >= max_items {
            return Err(invalid(format!(
                "text.regex_split output exceeds the {max_items}-item limit"
            )));
        }
        items.push(text[copied..].to_owned());
        Ok(items)
    }
}

fn ast_anchored_start(ast: &Ast) -> bool {
    match ast {
        Ast::Assert(AssertKind::StartText) => true,
        Ast::Concat(items) => items.first().is_some_and(ast_anchored_start),
        Ast::Group { inner, .. } => ast_anchored_start(inner),
        Ast::Alt(branches) => !branches.is_empty() && branches.iter().all(ast_anchored_start),
        _ => false,
    }
}

fn next_char_boundary(text: &str, byte_pos: usize) -> usize {
    text[byte_pos..]
        .chars()
        .next()
        .map_or(text.len(), |ch| byte_pos + ch.len_utf8())
}

fn push_checked(out: &mut String, slice: &str, max_bytes: usize) -> Result<(), AppletError> {
    if out
        .len()
        .checked_add(slice.len())
        .is_none_or(|len| len > max_bytes)
    {
        return Err(invalid(format!(
            "text.regex_replace output exceeds the {max_bytes}-byte limit"
        )));
    }
    out.push_str(slice);
    Ok(())
}

fn expand_replacement(
    replacement: &str,
    text: &str,
    m: &Match,
    group_names: &[Option<String>],
    out: &mut String,
    max_bytes: usize,
) -> Result<(), AppletError> {
    let bytes = replacement.as_bytes();
    let mut i = 0usize;
    let mut lit_start = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        if i > lit_start {
            push_checked(out, &replacement[lit_start..i], max_bytes)?;
        }
        if i + 1 >= bytes.len() {
            push_checked(out, "$", max_bytes)?;
            return Ok(());
        }
        let next = bytes[i + 1];
        if next == b'$' {
            push_checked(out, "$", max_bytes)?;
            i += 2;
            lit_start = i;
        } else if next == b'&' {
            push_checked(out, &text[m.start..m.end], max_bytes)?;
            i += 2;
            lit_start = i;
        } else if next == b'{' {
            if let Some(close_rel) = replacement[i + 2..].find('}') {
                let token = &replacement[i + 2..i + 2 + close_rel];
                let slice = lookup_group(token, text, m, group_names);
                push_checked(out, slice, max_bytes)?;
                i = i + 2 + close_rel + 1;
                lit_start = i;
            } else {
                push_checked(out, "${", max_bytes)?;
                i += 2;
                lit_start = i;
            }
        } else if next.is_ascii_digit() {
            let mut end = i + 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            let token = &replacement[i + 1..end];
            let slice = lookup_group(token, text, m, group_names);
            push_checked(out, slice, max_bytes)?;
            i = end;
            lit_start = i;
        } else if next.is_ascii_alphabetic() || next == b'_' {
            let mut end = i + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            let token = &replacement[i + 1..end];
            let slice = lookup_group(token, text, m, group_names);
            push_checked(out, slice, max_bytes)?;
            i = end;
            lit_start = i;
        } else {
            push_checked(out, "$", max_bytes)?;
            i += 1;
            lit_start = i;
        }
    }
    if lit_start < replacement.len() {
        push_checked(out, &replacement[lit_start..], max_bytes)?;
    }
    Ok(())
}

fn lookup_group<'a>(
    token: &str,
    text: &'a str,
    m: &Match,
    group_names: &[Option<String>],
) -> &'a str {
    if let Ok(index) = token.parse::<usize>() {
        return m
            .groups
            .get(index)
            .copied()
            .flatten()
            .map_or("", |(s, e)| &text[s..e]);
    }
    for (index, name) in group_names.iter().enumerate() {
        if name.as_deref() == Some(token) {
            return m
                .groups
                .get(index)
                .copied()
                .flatten()
                .map_or("", |(s, e)| &text[s..e]);
        }
    }
    ""
}

#[derive(Debug)]
enum GlobToken {
    Literal(char),
    AnyOne,
    AnyRun,
    Class(CharClass),
}

fn parse_glob(pattern: &str) -> Result<Vec<GlobToken>, String> {
    if pattern.len() > MAX_PATTERN_BYTES {
        return Err(format!(
            "glob pattern exceeds the {MAX_PATTERN_BYTES}-byte limit"
        ));
    }
    let mut tokens = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '*' => {
                if !matches!(tokens.last(), Some(GlobToken::AnyRun)) {
                    tokens.push(GlobToken::AnyRun);
                }
            }
            '?' => tokens.push(GlobToken::AnyOne),
            '\\' => {
                let escaped = chars
                    .next()
                    .ok_or_else(|| "trailing backslash in glob pattern".to_owned())?;
                tokens.push(GlobToken::Literal(escaped));
            }
            '[' => {
                let negated = matches!(chars.peek(), Some('!' | '^'));
                if negated {
                    chars.next();
                }
                let mut ranges = Vec::new();
                let mut first = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == ']' && !first {
                        closed = true;
                        break;
                    }
                    first = false;
                    let low = if c == '\\' {
                        chars.next().ok_or_else(|| {
                            "trailing backslash in glob character class".to_owned()
                        })?
                    } else {
                        c
                    };
                    if chars.peek() == Some(&'-') {
                        let mut look = chars.clone();
                        look.next();
                        if look.peek().is_some_and(|&next| next != ']') {
                            chars.next(); // '-'
                            let high_raw = chars.next().ok_or_else(|| {
                                "unterminated character class range in glob pattern".to_owned()
                            })?;
                            let high = if high_raw == '\\' {
                                chars.next().ok_or_else(|| {
                                    "trailing backslash in glob character class range".to_owned()
                                })?
                            } else {
                                high_raw
                            };
                            if high < low {
                                return Err(format!(
                                    "reversed character range {low:?}-{high:?} in glob pattern"
                                ));
                            }
                            ranges.push((low, high));
                            continue;
                        }
                    }
                    ranges.push((low, low));
                }
                if !closed {
                    return Err("unterminated character class '[' in glob pattern".to_owned());
                }
                tokens.push(GlobToken::Class(CharClass {
                    negated,
                    ranges,
                    shorthands: Vec::new(),
                }));
            }
            literal => tokens.push(GlobToken::Literal(literal)),
        }
    }
    Ok(tokens)
}

/// Shell-style glob matcher (`*`, `?`, `[...]`, `[!...]`, `[^...]`, backslash escapes).
/// `*` and `?` match any character including `/` and `\n`, matching Bash `case` / `[[ == ]]`.
/// Runs with single-star backtracking (O(n*m) worst case, O(n) typical) and zero text allocation.
pub(super) fn glob_match(
    pattern: &str,
    text: &str,
    case_sensitive: bool,
    checkpoint: &dyn Fn() -> Result<(), AppletError>,
) -> Result<bool, AppletError> {
    let tokens = parse_glob(pattern).map_err(invalid)?;
    let ci = !case_sensitive;
    let mut tok_idx = 0usize;
    let mut byte_pos = 0usize;
    let mut star: Option<(usize, usize)> = None;
    let mut work = 0usize;

    while byte_pos < text.len() {
        work += 1;
        if work >= CHECKPOINT_INTERVAL {
            work = 0;
            checkpoint()?;
        }
        let ch = match text[byte_pos..].chars().next() {
            Some(ch) => ch,
            None => break,
        };
        if let Some(token) = tokens.get(tok_idx) {
            match token {
                GlobToken::AnyRun => {
                    star = Some((tok_idx + 1, byte_pos));
                    tok_idx += 1;
                    continue;
                }
                GlobToken::AnyOne => {
                    tok_idx += 1;
                    byte_pos += ch.len_utf8();
                    continue;
                }
                GlobToken::Literal(expected) if chars_match(ch, *expected, ci) => {
                    tok_idx += 1;
                    byte_pos += ch.len_utf8();
                    continue;
                }
                GlobToken::Class(class) if class.matches(ch, ci) => {
                    tok_idx += 1;
                    byte_pos += ch.len_utf8();
                    continue;
                }
                _ => {}
            }
        }
        if let Some((star_tok, star_pos)) = star {
            let Some(skipped) = text[star_pos..].chars().next() else {
                return Ok(false);
            };
            let next_pos = star_pos + skipped.len_utf8();
            star = Some((star_tok, next_pos));
            tok_idx = star_tok;
            byte_pos = next_pos;
        } else {
            return Ok(false);
        }
    }
    while matches!(tokens.get(tok_idx), Some(GlobToken::AnyRun)) {
        tok_idx += 1;
    }
    Ok(tok_idx == tokens.len())
}
