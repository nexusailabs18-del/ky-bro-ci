//! css — Custom CSS parser/cascade (no off-the-shelf engine, readme.md §11.2).
//!
//! M2 minimal implementation: tokenizer, rule/declaration parser (with
//! `!important`), selector parser (tag/class/id/attr/descendant/child/
//! compound), cascade (specificity + source order, inline style, UA defaults)
//! and computed-style resolution against a `dom::Document`.
//!
//! The earlier draft modules in this directory (tokenizer.rs, parser.rs, …)
//! use the `cssparser`/`selectors` crates and therefore violate §11.2; they
//! remain unwired on purpose.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use dom::document::Document;
use dom::node::NodeId;
use smallvec::SmallVec;

#[cfg(test)]
mod chrome_parity;

pub mod font;
pub mod grid;
pub mod logical;
pub mod prop_intern;
pub mod scrape;
pub mod shorthand;
pub mod visplan;
pub mod ua;
mod vis_import;
mod vis_media;

pub use scrape::{
    css_consumer_touch_count, css_consumer_touched, css_diagnostics, reset_css_diagnostics,
    CssDiagnostics, StyleMode, LAZY_CSS_ENV,
};

// ---------------------------------------------------------------------------
// Tokenizer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    Ident(String),
    String(String),
    Number(String),
    Delim(char),
    LBrace,
    RBrace,
    Colon,
    Semicolon,
    Comma,
}

pub struct Tokenizer<'a> {
    chars: std::str::Chars<'a>,
    peeked: Option<Option<char>>,
}

impl<'a> Tokenizer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            chars: input.chars(),
            peeked: None,
        }
    }

    fn peek(&mut self) -> Option<char> {
        if self.peeked.is_none() {
            self.peeked = Some(self.chars.next());
        }
        self.peeked.unwrap()
    }

    fn bump(&mut self) -> Option<char> {
        if let Some(c) = self.peeked.take() {
            return c;
        }
        self.chars.next()
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(c) if c.is_whitespace() => {
                    self.bump();
                }
                Some('/') => {
                    self.bump();
                    if self.peek() == Some('*') {
                        self.bump();
                        let mut prev = '\0';
                        while let Some(c) = self.bump() {
                            if prev == '*' && c == '/' {
                                break;
                            }
                            prev = c;
                        }
                    }
                }
                _ => return,
            }
        }
    }

    fn ident_like(&mut self, first: char) -> String {
        let mut s = String::new();
        s.push(first);
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '%' || c == '.' {
                s.push(c);
                self.bump();
            } else {
                break;
            }
        }
        s
    }

    pub fn next_token(&mut self) -> Option<Token> {
        self.skip_ws_and_comments();
        let c = self.bump()?;
        Some(match c {
            '{' => Token::LBrace,
            '}' => Token::RBrace,
            ':' => Token::Colon,
            ';' => Token::Semicolon,
            ',' => Token::Comma,
            '"' | '\'' => {
                let mut s = String::new();
                while let Some(c) = self.bump() {
                    if c == '"' || c == '\'' {
                        break;
                    }
                    s.push(c);
                }
                Token::String(s)
            }
            c if c.is_ascii_digit() => Token::Number(self.ident_like(c)),
            c if c.is_ascii_alphabetic() || c == '-' || c == '_' || c == '#' || c == '.' => {
                Token::Ident(self.ident_like(c))
            }
            c => Token::Delim(c),
        })
    }
}

// ---------------------------------------------------------------------------
// Declarations
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declaration {
    pub property: String,
    pub value: String,
    pub important: bool,
}

/// Split on `sep` at nesting depth 0, honoring `"`/`'` strings (with `\`
/// escapes), `(...)` and `[...]`. Always yields at least one (possibly empty)
/// slice, so a trailing separator produces a final empty part.
fn split_top_level(input: &str, sep: char) -> Vec<&str> {
    // KYVELIX-W437A: byte-level scan (ASCII delimiters; UTF-8 continuation
    // bytes never match ASCII syntax, so behavior is identical).
    let b = input.as_bytes();
    let sep = sep as u32;
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    let mut start = 0usize;
    let n = b.len();
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            // KYVELIX-W88C: `\` escapes the next character outside strings too
            // (css-syntax), so `--a\;b` is one name, not two declarations.
            b'\\' => i += 2,
            _ if c as u32 == sep && depth == 0 => {
                out.push(&input[start..i]);
                start = i + 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    out.push(&input[start..]);
    out
}

/// KYVELIX-W88C: consume the at-rule at the head of `s` (which starts with
/// `@`) and return the remainder. A block at-rule (`@foo{}`) ends after its
/// matching `}`; a statement at-rule (`@import x;`) ends at the next top-level
/// `;` (WPT style-attr-stray-braces.tentative.html).
fn skip_at_rule(s: &str) -> &str {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'{' if depth == 0 => {
                let body = &s[i + 1..];
                return match find_block_end(body) {
                    Some(end) => &body[end + 1..],
                    None => "",
                };
            }
            b';' if depth == 0 => return &s[i + 1..],
            _ => i += 1,
        }
    }
    ""
}

/// Byte index of the `}` that closes the block whose body starts at `s`,
/// honoring nesting and strings. `None` when the block is unterminated.
fn find_block_end(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Byte index of the first `:` at depth 0 outside strings.
fn find_top_level_colon(input: &str) -> Option<usize> {
    let b = input.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'\\' => i += 2,
            b':' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Byte index of the first `sep` at nesting depth 0, honoring `"`/`'` strings
/// (with `\` escapes) and `(...)`/`[...]` nesting.
fn find_top_level(input: &str, sep: char) -> Option<usize> {
    let b = input.as_bytes();
    let n = b.len();
    let sep = sep as u32;
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'\\' => i += 2,
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if c as u32 == sep && depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// KYVELIX-W88C: css-syntax §4.3.7 "consume an escaped code point" — `\`
/// followed by 1–6 hex digits (plus one optional trailing whitespace) denotes
/// that code point; `\` followed by any other character denotes that character
/// literally; a trailing `\` denotes U+FFFD. Applied to property names, so
/// `--\61 b` is the name `--ab` (WPT variable-names.html).
fn unescape_ident(name: &str) -> String {
    if !name.contains('\\') {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len());
    let mut chars = name.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        let mut hex = String::new();
        while hex.len() < 6 && chars.peek().is_some_and(|h| h.is_ascii_hexdigit()) {
            hex.push(chars.next().unwrap());
        }
        if hex.is_empty() {
            match chars.next() {
                Some(c) => out.push(c),
                None => out.push('\u{FFFD}'),
            }
            continue;
        }
        // One whitespace character after the escape is consumed as part of it.
        if chars.peek().is_some_and(|w| w.is_whitespace()) {
            chars.next();
        }
        let cp = u32::from_str_radix(&hex, 16).unwrap_or(0xFFFD);
        out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
    }
    out
}

/// Parse a declaration block body (`width: 1px; color: red !important`).
///
/// Splitting is string/paren/bracket aware, so values such as
/// `url("a;b")`, `content: "a:b"` or `grid-template-columns: [a] 1fr [b]`
/// survive intact. Custom property names (`--x`) keep their case (they are
/// case-sensitive per css-variables); standard property names are lowercased.
///
/// KYVELIX-W88C: implements css-syntax "parse a list of declarations" with the
/// style-attribute amendment from w3c/csswg-drafts#14565 — a stray `}`, `{` or
/// at-keyword at the start of a declaration discards the rest of that
/// declaration (up to the next top-level `;` or EOF) instead of terminating
/// the block (WPT style-attr-stray-braces.tentative.html).
/// Compile-time 256-entry "is special" table for fast byte-run skipping.
const fn special_table(chars: &[u8]) -> [bool; 256] {
    let mut t = [false; 256];
    let mut i = 0;
    while i < chars.len() {
        t[chars[i] as usize] = true;
        i += 1;
    }
    t
}

/// `"` `'` `\` `(` `)` `[` `]` `:` `;` `!` — the bytes the declaration
/// scanner must stop on.
static DECL_SPECIAL: [bool; 256] = special_table(b"\"'\\()[]:;!");

pub fn parse_declarations(input: &str) -> Vec<Declaration> {
    if input.trim().is_empty() {
        return Vec::new();
    }
    // KYVELIX-W437A: split/scan in ONE byte-level pass per declaration (finds
    // the top-level `;`, first `:`, and last `!` together) instead of three
    // char passes. KYVELIX-W473A: collect inline (most rule bodies have <= 16
    // declarations) and convert to an exact-capacity Vec — the old
    // `input.len()/48+1` reserve left ~300 KB of unused declaration slots on
    // the 1 MB fixture.
    let mut out: SmallVec<[Declaration; 16]> = SmallVec::new();
    let mut rest = input;
    loop {
        let head = rest.trim_start();
        if matches!(head.as_bytes().first(), Some(b'}') | Some(b'{')) {
            match find_top_level(head, ';') {
                Some(i) => {
                    rest = &head[i + 1..];
                    continue;
                }
                None => break,
            }
        }
        if head.starts_with('@') {
            // An at-keyword starts an at-rule, not a declaration: consume it
            // (block at-rules end after their `}`, statement at-rules at the
            // next `;`) and keep parsing what follows.
            rest = skip_at_rule(head);
            continue;
        }
        let b = rest.as_bytes();
        let n = b.len();
        let mut i = 0usize;
        let mut quote = 0u8;
        let mut depth = 0usize;
        let mut colon: Option<usize> = None;
        let mut last_bang: Option<usize> = None;
        let mut semi: Option<usize> = None;
        while i < n {
            // Skip runs of ordinary bytes via a table lookup.
            while i < n && !DECL_SPECIAL[b[i] as usize] {
                i += 1;
            }
            if i >= n {
                break;
            }
            let c = b[i];
            if quote != 0 {
                if c == b'\\' {
                    i += 2;
                } else {
                    if c == quote {
                        quote = 0;
                    }
                    i += 1;
                }
                continue;
            }
            match c {
                b'"' | b'\'' => {
                    quote = c;
                    i += 1;
                }
                b'\\' => i += 2,
                b'(' | b'[' => {
                    depth += 1;
                    i += 1;
                }
                b')' | b']' => {
                    depth = depth.saturating_sub(1);
                    i += 1;
                }
                b':' if depth == 0 => {
                    if colon.is_none() {
                        colon = Some(i);
                    }
                    i += 1;
                }
                b'!' if depth == 0 && colon.is_some() => {
                    last_bang = Some(i);
                    i += 1;
                }
                b';' if depth == 0 => {
                    semi = Some(i);
                    break;
                }
                _ => i += 1,
            }
        }
        let end = semi.unwrap_or(n);
        let part = rest[..end].trim();
        if !part.is_empty() {
            if let Some(colon_abs) = colon {
                let raw_property = rest[..colon_abs].trim();
                if !raw_property.is_empty() {
                    // KYVELIX-W299A: resolve the final value slice first, then
                    // allocate once (no second allocation when stripping
                    // `!important`).
                    let mut value = rest[colon_abs + 1..end].trim();
                    let mut important = false;
                    if let Some(bang) = last_bang {
                        let flag = rest[bang + 1..end].trim();
                        if flag.eq_ignore_ascii_case("important") {
                            value = rest[colon_abs + 1..bang].trim();
                            important = true;
                        }
                    }
                    if !value.is_empty() {
                        // Property names are idents: process CSS escapes before
                        // the case fold (custom names stay case-sensitive).
                        let mut property = unescape_ident(raw_property);
                        if !property.starts_with("--") {
                            property.make_ascii_lowercase();
                        }
                        out.push(Declaration {
                            property,
                            value: value.to_string(),
                            important,
                        });
                    }
                }
            }
        }
        match semi {
            Some(s) => rest = &rest[s + 1..],
            None => break,
        }
    }
    exact_vec(out)
}

// ---------------------------------------------------------------------------
// Declaration serialization (CSSOM)
// ---------------------------------------------------------------------------

impl Declaration {
    /// CSSOM "serialize a CSS declaration": `name: value`, with ` !important`
    /// appended when the important flag is set.
    pub fn to_css(&self) -> String {
        let mut out = String::with_capacity(self.property.len() + self.value.len() + 14);
        out.push_str(&escape_ident(&self.property));
        out.push_str(": ");
        out.push_str(&serialize_value(&self.property, &self.value));
        if self.important {
            out.push_str(" !important");
        }
        out
    }
}

/// CSSOM "serialize a CSS declaration block": the serialized declarations
/// joined with `"; "` plus a trailing `";"`. An empty block serializes to the
/// empty string (WPT cssstyledeclaration-csstext-final-delimiter.html).
pub fn serialize_declaration_block(decls: &[Declaration]) -> String {
    let mut out = String::new();
    for (i, d) in decls.iter().enumerate() {
        if i > 0 {
            out.push_str("; ");
        }
        out.push_str(&d.to_css());
    }
    if !out.is_empty() {
        out.push(';');
    }
    out
}

// ---------------------------------------------------------------------------
// Stylesheet MIME-type gate (HTML "process a link header" / stylesheet load)
// ---------------------------------------------------------------------------

/// KYVELIX-W154A: the set of MIME types a user agent must treat as CSS when
/// loading a stylesheet. Per the HTML stylesheet-loading algorithm a response
/// whose MIME type is not a *valid CSS MIME type* must NOT be applied as a
/// stylesheet — and for a cross-origin `<link rel=stylesheet>` the `load` event
/// must be replaced by `error` (WPT css/cssom/
/// stylesheet-cross-origin-redirect-quirks.sub.html: "cross-origin with wrong
/// MIME type should fire error").
///
/// This is the css crate's contribution to that check — the single source of
/// truth for "what counts as CSS". The event-firing decision itself lives in
/// the HTML `<link>` / fetch layer (dom/net/cdp), which should consult this
/// helper before applying a fetched stylesheet.
///
/// The only valid CSS MIME type is `text/css`; parameters (`; charset=…`) and
/// surrounding whitespace are ignored and the comparison is case-insensitive.
pub fn is_css_mime_type(mime: &str) -> bool {
    let essence = mime.split(';').next().unwrap_or("");
    essence.trim().eq_ignore_ascii_case("text/css")
}

/// CSSOM "serializing CSS values" — structural subset implemented with a small
/// tokenizer: whitespace runs collapse to a single space, commas get exactly
/// one space after them (and none before), numbers get a leading zero and lose
/// a redundant `+`/trailing zeros, strings switch to double quotes and
/// unquoted `url()` contents gain quotes (WPT serialize-values.html,
/// functional-values-comma.html, serialize-whitespace.html). Custom property
/// values are preserved verbatim (css-variables: they are not re-serialized).
///
/// Known divergences from the full spec: `attr()` argument spacing is
/// normalized rather than preserved (`attr( |foo ,  "" )` → `attr(|foo, "")`),
/// scientific notation is not expanded (`1e3` stays `1e3`), and
/// property-specific serializations (font-family unquoting, `counter()`
/// default-argument omission) are out of scope.
fn serialize_value(property: &str, value: &str) -> String {
    if property.starts_with("--") {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len());
    // Whitespace seen but not yet emitted, and "a comma was just emitted".
    let mut pending_ws = false;
    let mut after_comma = false;
    for chunk in tokenize_value(value) {
        match chunk {
            VChunk::Ws => {
                if !out.is_empty() {
                    pending_ws = true;
                }
            }
            VChunk::Comma => {
                out.push(',');
                pending_ws = false;
                after_comma = true;
            }
            VChunk::Delim(')') => {
                // No space before a closing paren, even in malformed input.
                out.push(')');
                pending_ws = false;
                after_comma = false;
            }
            other => {
                let text = match other {
                    VChunk::Word(w) => normalize_number_token(&w),
                    VChunk::Str(s) => s,
                    VChunk::Func(name, inner) => format!("{name}({inner})"),
                    VChunk::Url(inner) => serialize_url_token(&inner),
                    // Ws / Comma / a closing paren are handled by the outer arms.
                    VChunk::Ws | VChunk::Comma | VChunk::Delim(')') => unreachable!(),
                    VChunk::Delim(c) => c.to_string(),
                };
                let no_space_before = out.is_empty() || glued_to_previous(&out);
                if (pending_ws || after_comma) && !no_space_before {
                    out.push(' ');
                }
                out.push_str(&text);
                pending_ws = false;
                after_comma = false;
            }
        }
    }
    out
}

/// `url(...)` serializes with its contents quoted when that is unambiguous.
fn serialize_url_token(inner: &str) -> String {
    let t = inner.trim();
    if !t.is_empty() && !t.contains(['"', '\'', '\\', ')', '(']) {
        format!("url(\"{t}\")")
    } else {
        format!("url({inner})")
    }
}

/// True when `s` ends with a character that must not be followed by a space
/// (`(` or `!`), so `!important` and `(a b)` keep their spacing.
fn glued_to_previous(s: &str) -> bool {
    s.ends_with('(') || s.ends_with('!')
}

/// One chunk of a component value list.
enum VChunk {
    Ws,
    Comma,
    /// An ident / number / dimension / percentage / hash token.
    Word(String),
    /// A quoted string, normalized to double quotes.
    Str(String),
    /// `name(` + serialized arguments + `)`.
    Func(String, String),
    /// The contents of a `url(...)` token.
    Url(String),
    Delim(char),
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '%' | '+' | '#') || !c.is_ascii()
}

/// Split a value into whitespace / comma / word / string / function / delim
/// chunks. Strings, escapes and nested parens are honored, so
/// `content: "a, b"` and `url("a(b")` survive tokenization intact.
fn tokenize_value(v: &str) -> Vec<VChunk> {
    let mut chunks = Vec::new();
    let mut i = 0usize;
    while i < v.len() {
        let c = v[i..].chars().next().unwrap();
        if c.is_whitespace() {
            i += c.len_utf8();
            while let Some(d) = v[i..].chars().next() {
                if !d.is_whitespace() {
                    break;
                }
                i += d.len_utf8();
            }
            chunks.push(VChunk::Ws);
            continue;
        }
        match c {
            ',' => {
                chunks.push(VChunk::Comma);
                i += 1;
            }
            '"' | '\'' => {
                let end = scan_string(v, i);
                chunks.push(VChunk::Str(normalize_string(&v[i..end])));
                i = end;
            }
            '(' | ')' => {
                chunks.push(VChunk::Delim(c));
                i += 1;
            }
            '\\' => {
                let (word, next) = scan_word(v, i);
                chunks.push(VChunk::Word(word));
                i = next;
            }
            _ if is_word_char(c) => {
                let (word, next) = scan_word(v, i);
                if v[next..].starts_with('(') {
                    if let Some(close) = find_matching_paren(&v[next..]) {
                        let inner = &v[next + 1..next + close];
                        if word.eq_ignore_ascii_case("url") {
                            chunks.push(VChunk::Url(inner.to_string()));
                        } else {
                            chunks.push(VChunk::Func(word, serialize_value("", inner)));
                        }
                        i = next + close + 1;
                        continue;
                    }
                }
                chunks.push(VChunk::Word(word));
                i = next;
            }
            _ => {
                chunks.push(VChunk::Delim(c));
                i += c.len_utf8();
            }
        }
    }
    chunks
}

/// Consume a word (ident/number/dimension, including `\` escapes) starting at
/// `start`; returns the raw text and the index just past it.
fn scan_word(v: &str, start: usize) -> (String, usize) {
    let mut i = start;
    let mut out = String::new();
    while let Some(c) = v[i..].chars().next() {
        if c == '\\' {
            out.push('\\');
            i += 1;
            if let Some(d) = v[i..].chars().next() {
                out.push(d);
                i += d.len_utf8();
            }
        } else if is_word_char(c) {
            out.push(c);
            i += c.len_utf8();
        } else {
            break;
        }
    }
    (out, i)
}

/// Byte index just past the string literal starting at `start`.
fn scan_string(v: &str, start: usize) -> usize {
    let quote = v[start..].chars().next().unwrap();
    let mut i = start + quote.len_utf8();
    while let Some(c) = v[i..].chars().next() {
        if c == '\\' {
            i += 1;
            if let Some(d) = v[i..].chars().next() {
                i += d.len_utf8();
            }
        } else if c == quote {
            return i + c.len_utf8();
        } else {
            i += c.len_utf8();
        }
    }
    v.len()
}

/// Re-quote a string literal with double quotes (CSSOM: strings always
/// serialize with `"`), escaping embedded double quotes.
fn normalize_string(raw: &str) -> String {
    let quote = raw.chars().next().unwrap();
    if quote == '"' {
        return raw.to_string();
    }
    let inner = raw[quote.len_utf8()..]
        .strip_suffix(quote)
        .unwrap_or(&raw[quote.len_utf8()..]);
    let mut out = String::with_capacity(inner.len() + 2);
    out.push('"');
    let mut chars = inner.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push('\\');
            if let Some(d) = chars.next() {
                out.push(d);
            }
        } else if c == '"' {
            out.push_str("\\\"");
        } else {
            out.push(c);
        }
    }
    out.push('"');
    out
}

/// CSSOM number serialization for one token: a leading `+` is dropped, a
/// missing integer part becomes `0` (`.5` → `0.5`), trailing fractional zeros
/// are dropped (`5.0` → `5`) and negative zero loses its sign (`-0px` →
/// `0px`). Tokens that are not numbers/dimensions/percentages are returned
/// unchanged (WPT serialize-values.html).
fn normalize_number_token(tok: &str) -> String {
    let (sign, rest) = match tok.strip_prefix('-') {
        Some(r) => ("-", r),
        None => ("", tok.strip_prefix('+').unwrap_or(tok)),
    };
    let mut num_len = 0usize;
    let mut seen_dot = false;
    let mut digits = 0usize;
    for (i, c) in rest.char_indices() {
        if c.is_ascii_digit() {
            digits += 1;
            num_len = i + 1;
        } else if c == '.' && !seen_dot {
            seen_dot = true;
            num_len = i + 1;
        } else {
            break;
        }
    }
    if digits == 0 {
        return tok.to_string();
    }
    let unit = &rest[num_len..];
    if !unit.bytes().all(|b| b.is_ascii_alphabetic() || b == b'%') {
        return tok.to_string();
    }
    let (int_part, frac_part) = rest[..num_len]
        .split_once('.')
        .unwrap_or((&rest[..num_len], ""));
    let int_part = if int_part.is_empty() { "0" } else { int_part };
    let frac_trimmed = frac_part.trim_end_matches('0');
    let num = if frac_trimmed.is_empty() {
        int_part.to_string()
    } else {
        format!("{int_part}.{frac_trimmed}")
    };
    // `-0` serializes as `0`.
    let is_zero = num.bytes().all(|b| b == b'0' || b == b'.');
    let sign = if is_zero { "" } else { sign };
    format!("{sign}{num}{unit}")
}

/// CSSOM "serialize an identifier": code points that are not valid in an
/// identifier are escaped with a backslash, so `--a;b` round-trips through
/// `--a\;b` (WPT variable-names.html).
fn escape_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii() {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Selectors
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Combinator {
    Descendant,
    Child,
    /// `a + b` — b immediately follows a among element siblings.
    NextSibling,
    /// `a ~ b` — b follows a among element siblings.
    SubsequentSibling,
}

/// Attribute selector operator (`[a=b]`, `[a~=b]`, …).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttrOp {
    Equals,
    /// `~=` whitespace list contains.
    Includes,
    /// `|=` equal or followed by `-`.
    DashMatch,
    /// `^=` prefix.
    Prefix,
    /// `$=` suffix.
    Suffix,
    /// `*=` substring.
    Substring,
}

/// One attribute selector: `[name op value i]` (op absent → existence test).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttrSelector {
    pub name: String,
    pub op: Option<AttrOp>,
    pub value: String,
    /// `i` flag: ASCII-case-insensitive value comparison.
    pub case_insensitive: bool,
}

/// A parsed pseudo-class / pseudo-element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pseudo {
    /// `:is(list)` / `:matches(list)`.
    Is(Vec<Selector>),
    /// `:where(list)` — matches like `:is()` but adds no specificity.
    Where(Vec<Selector>),
    /// `:not(list)`.
    Not(Vec<Selector>),
    /// `:has(relative-list)`.
    Has(Vec<Selector>),
    /// `:nth-child(An+B)` / `:nth-last-child(An+B)`.
    NthChild(i32, i32),
    NthLastChild(i32, i32),
    /// `:nth-of-type(An+B)` / `:nth-last-of-type(An+B)`.
    NthOfType(i32, i32),
    NthLastOfType(i32, i32),
    FirstChild,
    LastChild,
    OnlyChild,
    FirstOfType,
    LastOfType,
    OnlyOfType,
    Root,
    /// `:empty` — no element/text children.
    Empty,
    /// A valid-but-dynamic pseudo-class (`:hover`, `:focus`, `:checked`, …).
    /// It parses and counts for specificity but never matches in a static
    /// cascade (there is no interaction state to test against).
    Dynamic(String),
}

impl Pseudo {
    /// Specificity contribution of a pseudo-class (selectors-4 §17).
    fn specificity(&self) -> Specificity {
        match self {
            // :is()/:not()/:has() take the specificity of their most
            // specific argument; :where() contributes nothing.
            Pseudo::Is(l) | Pseudo::Not(l) | Pseudo::Has(l) => l
                .iter()
                .map(Selector::specificity)
                .max()
                .unwrap_or((0, 0, 0)),
            Pseudo::Where(_) => (0, 0, 0),
            // Every other pseudo-class counts as one class.
            _ => (0, 1, 0),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Compound {
    /// KYVELIX-W88C: `*` was parsed. A universal selector matches any element
    /// and contributes no specificity; it is dropped when serializing a
    /// compound that has other simple selectors (CSSOM-1 §5.2).
    pub universal: bool,
    pub tag: Option<String>,
    pub id: Option<String>,
    pub classes: Vec<String>,
    /// Attribute selectors.
    pub attrs: Vec<AttrSelector>,
    /// Pseudo-classes.
    pub pseudos: Vec<Pseudo>,
    /// Pseudo-element (`::before`, `::part(x)`, …). A compound carrying one
    /// never matches an element, so such rules are dropped from the cascade
    /// (WPT css/cssom/invalid-pseudo-elements.html).
    pub pseudo_element: Option<String>,
    /// KYVELIX-W84A: the css-nesting parent selector `&`. Only meaningful in
    /// a nested rule; `desugar_nested` replaces it with the parent selector.
    /// A compound that still has `parent` set never matches.
    pub parent: bool,
    /// Internal `:scope` anchor used while matching `:has()` arguments.
    /// Never produced by the parser.
    pub scope: bool,
}

/// A complex selector: compounds left-to-right with the combinator that
/// connects each compound to the previous one (index 0 has no combinator).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Selector {
    pub parts: Vec<(Option<Combinator>, Compound)>,
}

/// (id, class, tag) specificity.
pub type Specificity = (u32, u32, u32);

impl Selector {
    pub fn specificity(&self) -> Specificity {
        let mut spec = (0, 0, 0);
        for (_, c) in &self.parts {
            if c.id.is_some() {
                spec.0 += 1;
            }
            spec.1 += (c.classes.len() + c.attrs.len()) as u32;
            for p in &c.pseudos {
                let ps = p.specificity();
                spec.0 += ps.0;
                spec.1 += ps.1;
                spec.2 += ps.2;
            }
            if c.tag.is_some() {
                spec.2 += 1;
            }
            if c.pseudo_element.is_some() {
                spec.2 += 1;
            }
        }
        spec
    }

    pub fn matches(&self, doc: &Document, id: NodeId) -> bool {
        self.match_part(doc, self.parts.len() - 1, id)
    }

    fn match_part(&self, doc: &Document, idx: usize, id: NodeId) -> bool {
        let (comb, compound) = &self.parts[idx];
        if !compound.matches(doc, id) {
            return false;
        }
        if idx == 0 {
            return true;
        }
        match comb.unwrap_or(Combinator::Descendant) {
            Combinator::Child => doc
                .parent(id)
                .map(|p| self.match_part(doc, idx - 1, p))
                .unwrap_or(false),
            Combinator::Descendant => {
                let mut cur = doc.parent(id);
                while let Some(p) = cur {
                    if self.match_part(doc, idx - 1, p) {
                        return true;
                    }
                    cur = doc.parent(p);
                }
                false
            }
            Combinator::NextSibling => prev_element_sibling(doc, id)
                .map(|p| self.match_part(doc, idx - 1, p))
                .unwrap_or(false),
            Combinator::SubsequentSibling => {
                let mut cur = prev_element_sibling(doc, id);
                while let Some(p) = cur {
                    if self.match_part(doc, idx - 1, p) {
                        return true;
                    }
                    cur = prev_element_sibling(doc, p);
                }
                false
            }
        }
    }
}

impl Compound {
    pub fn matches(&self, doc: &Document, id: NodeId) -> bool {
        // KYVELIX-W84A: an undesugared `&` never matches (top-level `&`
        // rules are dropped at parse; nested ones are desugared).
        if self.parent {
            return false;
        }
        // A pseudo-element compound matches no element.
        if self.pseudo_element.is_some() {
            return false;
        }
        let Some(node) = doc.node(id) else {
            return false;
        };
        if !node.is_element() {
            return false;
        }
        if let Some(tag) = &self.tag {
            if node.tag_name() != Some(tag.as_str()) {
                return false;
            }
        }
        if let Some(want) = &self.id {
            if node.id() != Some(want.as_str()) {
                return false;
            }
        }
        // W441A: one `class` attribute lookup for all of the compound's
        // class selectors (it used to be re-fetched per class).
        if !self.classes.is_empty() {
            let Some(list) = node.get_attr("class") else {
                return false;
            };
            for class in &self.classes {
                if !list.split_whitespace().any(|c| c == class.as_str()) {
                    return false;
                }
            }
        }
        for attr in &self.attrs {
            if !attr.matches(node) {
                return false;
            }
        }
        for p in &self.pseudos {
            if !p.matches(doc, id) {
                return false;
            }
        }
        true
    }
}

impl AttrSelector {
    /// HTML attribute names are ASCII-case-insensitive; the parser lowercases
    /// them, but a hand-built selector may not have.
    fn lookup<'a>(&self, node: &'a dom::node::Node) -> Option<&'a str> {
        if let Some(v) = node.get_attr(&self.name) {
            return Some(v);
        }
        // KYVELIX-W400A: hand-built selectors may carry uppercase attribute
        // names; scan case-insensitively without allocating a lowercase copy
        // on every candidate miss.
        node.data.as_element()?.attrs.iter()
            .find(|a| a.name.eq_ignore_ascii_case(&self.name))
            .map(|a| a.value.as_str())
    }

    fn matches(&self, node: &dom::node::Node) -> bool {
        let Some(actual) = self.lookup(node) else {
            return false;
        };
        let Some(op) = self.op else {
            return true; // existence test
        };
        // KYVELIX-W299A: the case-sensitive path compares in place. The
        // case-insensitive one keeps the exact ASCII-case-folded comparison
        // (it allocates, but `[attr=i value]` is vanishingly rare next to
        // `[attr]` / `[attr^=v]`, which the cascade tests per element).
        if self.case_insensitive {
            let a = actual.to_ascii_lowercase();
            let w = self.value.to_ascii_lowercase();
            return self.match_op(op, &a, &w);
        }
        self.match_op(op, actual, &self.value)
    }

    fn match_op(&self, op: AttrOp, a: &str, w: &str) -> bool {
        match op {
            AttrOp::Equals => a == w,
            AttrOp::Includes => !w.is_empty() && a.split_whitespace().any(|part| part == w),
            AttrOp::DashMatch => a == w || a.strip_prefix(w).is_some_and(|r| r.starts_with('-')),
            AttrOp::Prefix => !w.is_empty() && a.starts_with(w),
            AttrOp::Suffix => !w.is_empty() && a.ends_with(w),
            AttrOp::Substring => !w.is_empty() && a.contains(w),
        }
    }
}

/// KYVELIX-W299A: `Node::has_class` allocates a `Vec<&str>` (it splits the
/// class attribute) on every call, and the cascade calls it once per class in
/// every selector it tests — ~47k times per document walk on the W299A
/// fixture. Scanning the attribute in place is allocation-free and
/// byte-for-byte the same test.
fn node_has_class(node: &dom::node::Node, class: &str) -> bool {
    node.get_attr("class")
        .is_some_and(|list| list.split_whitespace().any(|c| c == class))
}

impl Pseudo {
    fn matches(&self, doc: &Document, id: NodeId) -> bool {
        match self {
            Pseudo::Is(list) | Pseudo::Where(list) => list.iter().any(|s| s.matches(doc, id)),
            Pseudo::Not(list) => !list.iter().any(|s| s.matches(doc, id)),
            Pseudo::Has(list) => matches_has(doc, id, list),
            // KYVELIX-W441A: sibling pseudos walk the prev/next sibling links
            // instead of scanning every child of the parent. `:not(:first-child)`
            // is everywhere in bootstrap sheets; deciding it from an O(1)
            // "is there a previous element sibling" probe instead of an
            // O(siblings) scan is the difference between a constant-time and a
            // list-length-cost test for every candidate element.
            Pseudo::NthChild(a, b) => nth_matches(*a, *b, 1 + sibling_run(doc, id, false, None)),
            Pseudo::NthLastChild(a, b) => nth_matches(*a, *b, 1 + sibling_run(doc, id, true, None)),
            Pseudo::NthOfType(a, b) => {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else {
                    return false;
                };
                nth_matches(*a, *b, 1 + sibling_run(doc, id, false, Some(tag)))
            }
            Pseudo::NthLastOfType(a, b) => {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else {
                    return false;
                };
                nth_matches(*a, *b, 1 + sibling_run(doc, id, true, Some(tag)))
            }
            Pseudo::FirstChild => sibling_run(doc, id, false, None) == 0,
            Pseudo::LastChild => sibling_run(doc, id, true, None) == 0,
            Pseudo::OnlyChild => {
                sibling_run(doc, id, false, None) == 0 && sibling_run(doc, id, true, None) == 0
            }
            Pseudo::FirstOfType => {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else {
                    return false;
                };
                sibling_run(doc, id, false, Some(tag)) == 0
            }
            Pseudo::LastOfType => {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else {
                    return false;
                };
                sibling_run(doc, id, true, Some(tag)) == 0
            }
            Pseudo::OnlyOfType => {
                let Some(tag) = doc.node(id).and_then(|n| n.tag_name()) else {
                    return false;
                };
                sibling_run(doc, id, false, Some(tag)) == 0
                    && sibling_run(doc, id, true, Some(tag)) == 0
            }
            Pseudo::Root => match doc.parent(id) {
                None => true,
                Some(p) => doc.node(p).is_none_or(|n| !n.is_element()),
            },
            Pseudo::Empty => doc
                .children(id)
                .map(|cs| {
                    cs.iter().all(|c| {
                        doc.node(*c)
                            .map(|n| !n.is_element() && !n.is_text())
                            .unwrap_or(true)
                    })
                })
                .unwrap_or(true),
            // No interaction state in a static cascade.
            Pseudo::Dynamic(_) => false,
        }
    }
}

/// Does `n == a*k + b` hold for some integer `k >= 0`? (selectors-4 §17)
fn nth_matches(a: i32, b: i32, n: usize) -> bool {
    let n = n as i32;
    if a == 0 {
        return n == b;
    }
    let diff = n - b;
    diff % a == 0 && diff / a >= 0
}

/// Number of element siblings before (`forward == false`) or after
/// (`forward == true`) `id`, optionally restricted to siblings with `tag`.
///
/// KYVELIX-W441A: walks the arena's sibling links and counts only until the
/// needed side ends, instead of scanning the parent's whole child list.
fn sibling_run(doc: &Document, id: NodeId, forward: bool, tag: Option<&str>) -> usize {
    let mut n = 0usize;
    let mut cur = if forward {
        doc.next_sibling(id)
    } else {
        doc.prev_sibling(id)
    };
    while let Some(p) = cur {
        if let Some(node) = doc.node(p) {
            if node.is_element() && tag.map_or(true, |t| node.tag_name() == Some(t)) {
                n += 1;
            }
        }
        cur = if forward {
            doc.next_sibling(p)
        } else {
            doc.prev_sibling(p)
        };
    }
    n
}

/// Element children of `parent` (text/comment nodes skipped).
fn element_children(doc: &Document, parent: NodeId) -> Vec<NodeId> {
    doc.children(parent)
        .map(|cs| {
            cs.iter()
                .copied()
                .filter(|c| doc.node(*c).map(|n| n.is_element()).unwrap_or(false))
                .collect()
        })
        .unwrap_or_default()
}

fn prev_element_sibling(doc: &Document, id: NodeId) -> Option<NodeId> {
    let mut cur = doc.prev_sibling(id);
    while let Some(p) = cur {
        if doc.node(p).map(|n| n.is_element()).unwrap_or(false) {
            return Some(p);
        }
        cur = doc.prev_sibling(p);
    }
    None
}

fn next_element_sibling(doc: &Document, id: NodeId) -> Option<NodeId> {
    let mut cur = doc.next_sibling(id);
    while let Some(p) = cur {
        if doc.node(p).map(|n| n.is_element()).unwrap_or(false) {
            return Some(p);
        }
        cur = doc.next_sibling(p);
    }
    None
}

/// All element descendants of `scope` (pre-order, excluding `scope`).
fn descendants(doc: &Document, scope: NodeId) -> Vec<NodeId> {
    let mut out = Vec::new();
    let mut stack = vec![scope];
    while let Some(cur) = stack.pop() {
        for child in element_children(doc, cur) {
            out.push(child);
            stack.push(child);
        }
    }
    out
}

/// `:has(relative-list)` — does any relative selector match, with `scope` as
/// the anchor for its leading combinator?
fn matches_has(doc: &Document, scope: NodeId, relatives: &[Selector]) -> bool {
    relatives.iter().any(|rel| {
        if rel.parts.is_empty() {
            return false;
        }
        let lead = rel.parts[0].0.unwrap_or(Combinator::Descendant);
        let last = rel.parts.len() - 1;
        let subjects: Vec<NodeId> = match lead {
            Combinator::Descendant | Combinator::Child => descendants(doc, scope),
            Combinator::NextSibling => next_element_sibling(doc, scope).into_iter().collect(),
            Combinator::SubsequentSibling => {
                let mut out = Vec::new();
                let mut cur = next_element_sibling(doc, scope);
                while let Some(s) = cur {
                    out.push(s);
                    cur = next_element_sibling(doc, s);
                }
                out
            }
        };
        subjects
            .iter()
            .any(|d| match_scoped(doc, rel, last, *d, scope))
    })
}

/// Like `Selector::match_part`, but the leftmost compound must additionally
/// sit in the relative selector's leading-combinator relation to `scope`.
fn match_scoped(doc: &Document, sel: &Selector, idx: usize, id: NodeId, scope: NodeId) -> bool {
    let (comb, compound) = &sel.parts[idx];
    if !compound.matches(doc, id) {
        return false;
    }
    if idx == 0 {
        let lead = sel.parts[0].0.unwrap_or(Combinator::Descendant);
        return rel_contains(doc, scope, lead, id);
    }
    match comb.unwrap_or(Combinator::Descendant) {
        Combinator::Child => doc
            .parent(id)
            .is_some_and(|p| match_scoped(doc, sel, idx - 1, p, scope)),
        Combinator::Descendant => {
            let mut cur = doc.parent(id);
            while let Some(p) = cur {
                if match_scoped(doc, sel, idx - 1, p, scope) {
                    return true;
                }
                cur = doc.parent(p);
            }
            false
        }
        Combinator::NextSibling => {
            prev_element_sibling(doc, id).is_some_and(|p| match_scoped(doc, sel, idx - 1, p, scope))
        }
        Combinator::SubsequentSibling => {
            let mut cur = prev_element_sibling(doc, id);
            while let Some(p) = cur {
                if match_scoped(doc, sel, idx - 1, p, scope) {
                    return true;
                }
                cur = prev_element_sibling(doc, p);
            }
            false
        }
    }
}

/// Is `id` in the `comb` relation to `scope`?
fn rel_contains(doc: &Document, scope: NodeId, comb: Combinator, id: NodeId) -> bool {
    match comb {
        Combinator::Child => doc.parent(id) == Some(scope),
        Combinator::Descendant => {
            let mut cur = doc.parent(id);
            while let Some(p) = cur {
                if p == scope {
                    return true;
                }
                cur = doc.parent(p);
            }
            false
        }
        Combinator::NextSibling => prev_element_sibling(doc, id) == Some(scope),
        Combinator::SubsequentSibling => {
            let mut cur = prev_element_sibling(doc, id);
            while let Some(p) = cur {
                if p == scope {
                    return true;
                }
                cur = prev_element_sibling(doc, p);
            }
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectorError {
    Empty,
    Invalid(String),
}

impl fmt::Display for SelectorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SelectorError::Empty => f.write_str("empty selector"),
            SelectorError::Invalid(s) => write!(f, "invalid selector: {s}"),
        }
    }
}

impl std::error::Error for SelectorError {}

/// Parse one complex selector (no commas): tag/class/id/attr, descendant and
/// child combinators, compound sequences.
pub fn parse_selector(input: &str) -> Result<Selector, SelectorError> {
    parse_selector_impl(input, false)
}

/// KYVELIX-W84A: parse a NESTED (relative) selector — a leading combinator
/// is preserved on the first part (css-nesting); `desugar_nested` splices
/// the parent selector in place of `&` (or prepends it with a descendant
/// combinator when no `&` is present).
pub fn parse_selector_nested(input: &str) -> Result<Selector, SelectorError> {
    parse_selector_impl(input, true)
}

/// KYVELIX-W437A: byte-indexed selector parser state.
struct SelParser<'a> {
    s: &'a str,
    b: &'a [u8],
    i: usize,
}

impl<'a> SelParser<'a> {
    #[inline]
    fn new(s: &'a str) -> Self {
        Self {
            s,
            b: s.as_bytes(),
            i: 0,
        }
    }

    #[inline]
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    #[inline]
    fn bump(&mut self) -> Option<u8> {
        let c = self.b.get(self.i).copied()?;
        self.i += 1;
        Some(c)
    }

    /// Skip Unicode whitespace; returns whether anything was skipped.
    #[inline]
    fn skip_ws(&mut self) -> bool {
        let start = self.i;
        let n = self.b.len();
        while self.i < n {
            let c = self.b[self.i];
            if c.is_ascii_whitespace() {
                self.i += 1;
            } else if c >= 0x80 {
                if let Some(ch) = self.s[self.i..].chars().next() {
                    if ch.is_whitespace() {
                        self.i += ch.len_utf8();
                    } else {
                        break;
                    }
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        self.i != start
    }

    /// Consume an ident: ASCII alphanumeric, `-`, `_` (same set as the old
    /// `Peekable<Chars>` implementation).
    #[inline]
    fn take_ident(&mut self) -> &'a str {
        let start = self.i;
        let n = self.b.len();
        while self.i < n {
            let c = self.b[self.i];
            if c.is_ascii_alphanumeric() || c == b'-' || c == b'_' {
                self.i += 1;
            } else {
                break;
            }
        }
        &self.s[start..self.i]
    }

    #[inline]
    fn take_ident_lower(&mut self) -> String {
        let s = self.take_ident();
        lower_ident_exact(s)
    }
}

/// ASCII-lowercased owned ident with capacity == len (keeps retained selector
/// string bytes identical to the old exact-capacity clone).
fn lower_ident_exact(s: &str) -> String {
    if !s.as_bytes().iter().any(|b| b.is_ascii_uppercase()) {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        out.push(b.to_ascii_lowercase() as char);
    }
    out
}

fn parse_selector_impl(input: &str, allow_leading_comb: bool) -> Result<Selector, SelectorError> {
    // KYVELIX-W437A: byte-indexed parsing (no `Peekable<Chars>`), SmallVec
    // parts converted to an exact-capacity Vec.
    let mut p = SelParser::new(input.trim());
    let mut parts: SmallVec<[(Option<Combinator>, Compound); 2]> = SmallVec::new();
    let mut pending = None;

    loop {
        // Skip whitespace; a space before the next compound means descendant
        // unless a '>' follows.
        let saw_space = p.skip_ws();
        let Some(c) = p.peek() else { break };
        if c == b'>' {
            p.i += 1;
            pending = Some(Combinator::Child);
            continue;
        }
        // KYVELIX-W88C: sibling combinators. `+`/`~` are only combinators at
        // selector top level (inside `[...]` the `~=` form is handled by
        // parse_compound), so no ambiguity with attribute operators.
        if c == b'+' {
            p.i += 1;
            pending = Some(Combinator::NextSibling);
            continue;
        }
        if c == b'~' {
            p.i += 1;
            pending = Some(Combinator::SubsequentSibling);
            continue;
        }
        if saw_space && !parts.is_empty() && pending.is_none() {
            pending = Some(Combinator::Descendant);
        }

        let compound = parse_compound(&mut p)?;
        let comb = if parts.is_empty() {
            // KYVELIX-W84A: a nested selector may start with a combinator.
            if allow_leading_comb {
                pending.take()
            } else {
                None
            }
        } else {
            Some(pending.take().unwrap_or(Combinator::Descendant))
        };
        parts.push((comb, compound));
    }

    // A dangling combinator (`a >`, `a +`) is a parse error: `pending` is
    // still set when the input ends without a following compound. CSS
    // Syntax §5.4.3 / css-selectors-4 §4.
    if pending.is_some() {
        return Err(SelectorError::Invalid("dangling combinator".into()));
    }
    if parts.is_empty() {
        return Err(SelectorError::Empty);
    }
    Ok(Selector {
        parts: exact_vec(parts),
    })
}

/// Parse a comma-separated selector list (`:is(a, b)`, `:not(a, b)`).
/// KYVELIX-W88C.
fn parse_selector_list(input: &str) -> Result<Vec<Selector>, SelectorError> {
    // KYVELIX-W473A: inline collect + exact-capacity Vec (a 1-selector
    // `:is()`/`:not()` used to allocate a 4-slot Vec = 96 B instead of 24 B).
    let mut out: SmallVec<[Selector; 4]> = SmallVec::new();
    for part in split_top_level(input, ',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        out.push(parse_selector(part)?);
    }
    Ok(exact_vec(out))
}

/// Parse the `An+B` microsyntax used by `:nth-child()` and friends
/// (`odd`, `even`, `2n+1`, `-n+3`, `3`, `n`, `2n -1`).
/// Returns `(a, b)` meaning "the b-th element among every a-th".
/// KYVELIX-W88C.
fn parse_anb(input: &str) -> Result<(i32, i32), SelectorError> {
    let invalid = || SelectorError::Invalid(format!("invalid An+B '{input}'"));
    // KYVELIX-W400A: lowercase + strip whitespace in one inline buffer
    // (the old path allocated two Strings per An+B parse).
    let mut buf: SmallVec<[u8; 32]> = SmallVec::new();
    for c in input.trim().bytes() {
        if !c.is_ascii_whitespace() {
            buf.push(c.to_ascii_lowercase());
        }
    }
    let s = std::str::from_utf8(&buf)
        .map_err(|_| SelectorError::Invalid("empty An+B".into()))?;
    if s.is_empty() {
        return Err(SelectorError::Invalid("empty An+B".into()));
    }
    if s == "odd" {
        return Ok((2, 1));
    }
    if s == "even" {
        return Ok((2, 0));
    }
    let (a_str, b_str) = match s.find('n') {
        Some(i) => (&s[..i], s[i + 1..].trim()),
        // No `n`: a plain index (`3` → the 3rd element only).
        None => return s.parse::<i32>().map(|b| (0, b)).map_err(|_| invalid()),
    };
    let a = match a_str.trim() {
        "" | "+" => 1,
        "-" => -1,
        other => other.parse::<i32>().map_err(|_| invalid())?,
    };
    let b = if b_str.is_empty() {
        0
    } else {
        b_str.parse::<i32>().map_err(|_| invalid())?
    };
    Ok((a, b))
}

/// Pseudo-classes that are valid but depend on interaction/document state a
/// static cascade cannot observe. They parse and count for specificity but
/// never match (Pseudo::Dynamic). KYVELIX-W88C.
fn is_dynamic_pseudo(name: &str) -> bool {
    matches!(
        name,
        "hover"
            | "active"
            | "focus"
            | "focus-within"
            | "focus-visible"
            | "target"
            | "target-within"
            | "visited"
            | "link"
            | "any-link"
            | "local-link"
            | "checked"
            | "indeterminate"
            | "default"
            | "disabled"
            | "enabled"
            | "valid"
            | "invalid"
            | "in-range"
            | "out-of-range"
            | "required"
            | "optional"
            | "read-only"
            | "read-write"
            | "placeholder-shown"
            | "autofill"
            | "blank"
            | "user-valid"
            | "user-invalid"
            | "fullscreen"
            | "modal"
            | "picture-in-picture"
            | "defined"
            | "playing"
            | "paused"
            | "current"
            | "past"
            | "future"
            | "seeking"
            | "buffering"
            | "stalled"
            | "muted"
            | "volume-locked"
            | "open"
            | "closed"
            | "popover-open"
            | "host"
            | "host-context"
            | "first"
            | "left"
            | "right"
            | "scoped"
    )
}

fn parse_compound(p: &mut SelParser) -> Result<Compound, SelectorError> {
    // KYVELIX-W437A: byte-indexed compound parser; classes/attrs/pseudos are
    // collected in inline SmallVecs then converted to exact-capacity Vecs.
    let mut universal = false;
    let mut parent = false;
    let mut scope = false;
    let mut tag: Option<String> = None;
    let mut id: Option<String> = None;
    let mut classes: SmallVec<[String; 2]> = SmallVec::new();
    let mut attrs: SmallVec<[AttrSelector; 1]> = SmallVec::new();
    let mut pseudos: SmallVec<[Pseudo; 1]> = SmallVec::new();
    let mut pseudo_element: Option<String> = None;
    let mut consumed = false;

    while let Some(ch) = p.peek() {
        match ch {
            b'*' => {
                p.i += 1;
                universal = true;
                consumed = true;
            }
            b'&' => {
                // KYVELIX-W84A: css-nesting parent selector.
                p.i += 1;
                parent = true;
                consumed = true;
            }
            b'#' => {
                p.i += 1;
                id = Some(p.take_ident().to_string());
                consumed = true;
            }
            b'.' => {
                p.i += 1;
                classes.push(p.take_ident().to_string());
                consumed = true;
            }
            b'[' => {
                p.i += 1;
                p.skip_ws();
                let name = p.take_ident_lower();
                p.skip_ws();
                let mut op = None;
                let mut value = String::new();
                let mut case_insensitive = false;
                if p.peek().is_some() && p.peek() != Some(b']') {
                    let op_ch = p.bump().unwrap();
                    op = Some(match op_ch {
                        b'=' => AttrOp::Equals,
                        b'~' => {
                            if p.bump() != Some(b'=') {
                                return Err(SelectorError::Invalid(
                                    "expected '=' after '~' in attribute selector".into(),
                                ));
                            }
                            AttrOp::Includes
                        }
                        b'|' => {
                            if p.bump() != Some(b'=') {
                                return Err(SelectorError::Invalid(
                                    "expected '=' after '|' in attribute selector".into(),
                                ));
                            }
                            AttrOp::DashMatch
                        }
                        b'^' => {
                            if p.bump() != Some(b'=') {
                                return Err(SelectorError::Invalid(
                                    "expected '=' after '^' in attribute selector".into(),
                                ));
                            }
                            AttrOp::Prefix
                        }
                        b'$' => {
                            if p.bump() != Some(b'=') {
                                return Err(SelectorError::Invalid(
                                    "expected '=' after '$' in attribute selector".into(),
                                ));
                            }
                            AttrOp::Suffix
                        }
                        b'*' => {
                            if p.bump() != Some(b'=') {
                                return Err(SelectorError::Invalid(
                                    "expected '=' after '*' in attribute selector".into(),
                                ));
                            }
                            AttrOp::Substring
                        }
                        _ => {
                            return Err(SelectorError::Invalid(
                                "invalid attribute selector operator".into(),
                            ))
                        }
                    });
                    p.skip_ws();
                    let quote = p.peek();
                    if quote == Some(b'"') || quote == Some(b'\'') {
                        let q = quote.unwrap();
                        p.i += 1;
                        let start = p.i;
                        while p.i < p.b.len() && p.b[p.i] != q {
                            p.i += 1;
                        }
                        value = p.s[start..p.i].to_string();
                        if p.i < p.b.len() {
                            p.i += 1;
                        }
                    } else {
                        value = p.take_ident().to_string();
                    }
                    p.skip_ws();
                    // Case-sensitivity flag: `i` (ASCII-case-insensitive) or
                    // `s` (case-sensitive, the default — parsed and ignored).
                    if let Some(flag) = p.peek() {
                        if flag == b'i' || flag == b'I' {
                            p.i += 1;
                            case_insensitive = true;
                        } else if flag == b's' || flag == b'S' {
                            p.i += 1;
                        }
                    }
                }
                p.skip_ws();
                if p.bump() != Some(b']') {
                    return Err(SelectorError::Invalid("unclosed attribute selector".into()));
                }
                attrs.push(AttrSelector {
                    name,
                    op,
                    value,
                    case_insensitive,
                });
                consumed = true;
            }
            // KYVELIX-W88C: pseudo-class / pseudo-element parsing.
            b':' => {
                p.i += 1;
                // `::` introduces a pseudo-element.
                let pe_flag = if p.peek() == Some(b':') {
                    p.i += 1;
                    true
                } else {
                    false
                };
                let name = p.take_ident_lower();
                // Functional form: `:not(...)`, `:nth-child(...)`, `::part(x)`.
                let arg: Option<&str> = if p.peek() == Some(b'(') {
                    p.i += 1;
                    let mut depth = 1usize;
                    let start = p.i;
                    while p.i < p.b.len() {
                        let c = p.b[p.i];
                        if c == b'(' {
                            depth += 1;
                            p.i += 1;
                        } else if c == b')' {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                            p.i += 1;
                        } else {
                            p.i += 1;
                        }
                    }
                    let end = p.i;
                    if p.i < p.b.len() {
                        p.i += 1; // consume the matching ')'
                    }
                    Some(p.s[start..end].trim())
                } else {
                    None
                };
                if name.is_empty() {
                    return Err(SelectorError::Invalid("empty pseudo-class".into()));
                }
                // Legacy single-colon spellings of pseudo-elements.
                let is_pseudo_element = pe_flag
                    || matches!(
                        name.as_str(),
                        "before" | "after" | "first-line" | "first-letter"
                    );
                if is_pseudo_element {
                    // A compound carrying a pseudo-element never matches an
                    // element, so such rules are dropped from the cascade
                    // (WPT css/cssom/invalid-pseudo-elements.html).
                    pseudo_element = Some(match arg {
                        Some(a) => format!("{name}({a})"),
                        None => name,
                    });
                    consumed = true;
                    break;
                }
                if arg.is_none() && is_dynamic_pseudo(&name) {
                    // Interaction/state pseudo-class: valid, counts for
                    // specificity, never matches in a static cascade. Move the
                    // name String instead of allocating a copy.
                    pseudos.push(Pseudo::Dynamic(name));
                } else {
                    match (name.as_str(), arg) {
                        ("is" | "matches", Some(a)) => {
                            pseudos.push(Pseudo::Is(parse_selector_list(a)?));
                        }
                        ("where", Some(a)) => {
                            pseudos.push(Pseudo::Where(parse_selector_list(a)?));
                        }
                        ("not", Some(a)) => {
                            pseudos.push(Pseudo::Not(parse_selector_list(a)?));
                        }
                        ("has", Some(a)) => {
                            // Relative selector list (a leading combinator is
                            // meaningful: `:has(> img)`).
                            let mut list: SmallVec<[Selector; 4]> = SmallVec::new();
                            for part in split_top_level(a, ',') {
                                if let Ok(sel) = parse_selector_nested(part) {
                                    list.push(sel);
                                }
                            }
                            if list.is_empty() {
                                return Err(SelectorError::Invalid("empty :has()".into()));
                            }
                            pseudos.push(Pseudo::Has(exact_vec(list)));
                        }
                        ("nth-child", Some(a)) => {
                            let (an, b) = parse_anb(a)?;
                            pseudos.push(Pseudo::NthChild(an, b));
                        }
                        ("nth-last-child", Some(a)) => {
                            let (an, b) = parse_anb(a)?;
                            pseudos.push(Pseudo::NthLastChild(an, b));
                        }
                        ("nth-of-type", Some(a)) => {
                            let (an, b) = parse_anb(a)?;
                            pseudos.push(Pseudo::NthOfType(an, b));
                        }
                        ("nth-last-of-type", Some(a)) => {
                            let (an, b) = parse_anb(a)?;
                            pseudos.push(Pseudo::NthLastOfType(an, b));
                        }
                        ("first-child", None) => pseudos.push(Pseudo::FirstChild),
                        ("last-child", None) => pseudos.push(Pseudo::LastChild),
                        ("only-child", None) => pseudos.push(Pseudo::OnlyChild),
                        ("first-of-type", None) => pseudos.push(Pseudo::FirstOfType),
                        ("last-of-type", None) => pseudos.push(Pseudo::LastOfType),
                        ("only-of-type", None) => pseudos.push(Pseudo::OnlyOfType),
                        ("root", None) => pseudos.push(Pseudo::Root),
                        ("empty", None) => pseudos.push(Pseudo::Empty),
                        // `:scope` anchors a `:has()` argument to its subject.
                        ("scope", None) => scope = true,
                        _ => {
                            return Err(SelectorError::Invalid(format!(
                                "unknown pseudo-class ':{name}'"
                            )))
                        }
                    }
                }
                consumed = true;
            }
            c if c.is_ascii_alphanumeric() => {
                if tag.is_some() {
                    break;
                }
                let s = p.take_ident();
                tag = Some(lower_ident_exact(s));
                consumed = true;
            }
            _ => break,
        }
    }

    if !consumed {
        return Err(SelectorError::Invalid("expected compound selector".into()));
    }
    Ok(Compound {
        universal,
        tag,
        id,
        classes: exact_vec(classes),
        attrs: exact_vec(attrs),
        pseudos: exact_vec(pseudos),
        pseudo_element,
        parent,
        scope,
    })
}

/// KYVELIX-W84A (css-nesting): desugar a nested selector against a parent
/// selector. Every `&` part is replaced by the parent's compound sequence
/// (the `&` part's own simple selectors merge into the parent's last
/// compound, so `&.b` → `<parent>.b`); when the nested selector contains no
/// `&`, the parent is prepended with a descendant combinator (a leading
/// combinator like `> .b` simply follows: `<parent> > .b`).
pub fn desugar_nested(parent: &Selector, nested: &Selector) -> Selector {
    fn merge_into(dst: &mut Compound, src: &Compound) {
        // Approximation: a conflicting tag (`span` parent + `&div`) overwrites
        // instead of becoming unmatchable — the minimal crate has no
        // "never matches" marker; such selectors are vanishingly rare.
        if src.tag.is_some() {
            dst.tag = src.tag.clone();
        }
        if src.universal {
            dst.universal = true;
        }
        if src.id.is_some() {
            dst.id = src.id.clone();
        }
        dst.classes.extend(src.classes.iter().cloned());
        dst.attrs.extend(src.attrs.iter().cloned());
        // KYVELIX-W765A: merge the `&` compound's pseudo-classes and
        // pseudo-element too. Without this, `.a { &:hover { … } }` desugared to
        // `.a` (dropping the dynamic `:hover`, so the rule wrongly matched every
        // `.a`) and `.a { &:not(.x) { … } }` dropped the `:not`. Appending keeps
        // specificity (the desugared selector's parts now carry the pseudos) and
        // makes `&:hover` never match in a static cascade, exactly as `:hover`
        // alone does.
        dst.pseudos.extend(src.pseudos.iter().cloned());
        if src.pseudo_element.is_some() {
            dst.pseudo_element = src.pseudo_element.clone();
        }
    }

    let has_parent = nested.parts.iter().any(|(_, c)| c.parent);
    let mut out: Vec<(Option<Combinator>, Compound)> = Vec::new();
    if !has_parent {
        out.extend(parent.parts.iter().cloned());
        let first_comb = nested
            .parts
            .first()
            .and_then(|(c, _)| *c)
            .unwrap_or(Combinator::Descendant);
        for (i, (comb, comp)) in nested.parts.iter().enumerate() {
            let c = if i == 0 { Some(first_comb) } else { *comb };
            out.push((c, comp.clone()));
        }
        return Selector { parts: out };
    }
    for (comb, comp) in &nested.parts {
        if comp.parent {
            let mut pparts = parent.parts.clone();
            if let Some(last) = pparts.last_mut() {
                merge_into(&mut last.1, comp);
            }
            let first_comb = if out.is_empty() {
                None
            } else {
                Some(comb.unwrap_or(Combinator::Descendant))
            };
            for (j, (pc, pcomp)) in pparts.iter().enumerate() {
                let c = if j == 0 { first_comb } else { *pc };
                out.push((c, pcomp.clone()));
            }
        } else {
            let c = if out.is_empty() {
                None
            } else {
                Some(comb.unwrap_or(Combinator::Descendant))
            };
            out.push((c, comp.clone()));
        }
    }
    Selector { parts: out }
}

// ---------------------------------------------------------------------------
// Selector serialization (CSSOM-1 §5.2) — KYVELIX-W88C
// ---------------------------------------------------------------------------

/// Serialize an `An+B` pair in canonical form: `a == 0` → just `b`;
/// `a == ±1` → `n` / `-n`; otherwise `{a}n`; a non-zero `b` is appended as
/// `+b` / `-b` (so `even` → `2n`, `odd` → `2n+1`, `3n - 0` → `3n`).
fn serialize_anb(a: i32, b: i32) -> String {
    if a == 0 {
        return b.to_string();
    }
    let mut s = match a {
        1 => "n".to_string(),
        -1 => "-n".to_string(),
        n => format!("{n}n"),
    };
    if b > 0 {
        s.push('+');
        s.push_str(&b.to_string());
    } else if b < 0 {
        s.push_str(&b.to_string());
    }
    s
}

/// Serialize a comma-separated selector group (`, ` separator).
fn serialize_selector_list(list: &[Selector]) -> String {
    list.iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn serialize_attr(a: &AttrSelector) -> String {
    let mut s = String::from("[");
    s.push_str(&a.name);
    if let Some(op) = a.op {
        let sym = match op {
            AttrOp::Equals => "=",
            AttrOp::Includes => "~=",
            AttrOp::DashMatch => "|=",
            AttrOp::Prefix => "^=",
            AttrOp::Suffix => "$=",
            AttrOp::Substring => "*=",
        };
        s.push_str(sym);
        // Attribute values serialize as double-quoted strings.
        s.push('"');
        s.push_str(&a.value);
        s.push('"');
        if a.case_insensitive {
            s.push_str(" i");
        }
    }
    s.push(']');
    s
}

fn serialize_pseudo(p: &Pseudo) -> String {
    match p {
        Pseudo::Is(l) => format!(":is({})", serialize_selector_list(l)),
        Pseudo::Where(l) => format!(":where({})", serialize_selector_list(l)),
        Pseudo::Not(l) => format!(":not({})", serialize_selector_list(l)),
        Pseudo::Has(l) => format!(":has({})", serialize_selector_list(l)),
        Pseudo::NthChild(a, b) => format!(":nth-child({})", serialize_anb(*a, *b)),
        Pseudo::NthLastChild(a, b) => format!(":nth-last-child({})", serialize_anb(*a, *b)),
        Pseudo::NthOfType(a, b) => format!(":nth-of-type({})", serialize_anb(*a, *b)),
        Pseudo::NthLastOfType(a, b) => format!(":nth-last-of-type({})", serialize_anb(*a, *b)),
        Pseudo::FirstChild => ":first-child".into(),
        Pseudo::LastChild => ":last-child".into(),
        Pseudo::OnlyChild => ":only-child".into(),
        Pseudo::FirstOfType => ":first-of-type".into(),
        Pseudo::LastOfType => ":last-of-type".into(),
        Pseudo::OnlyOfType => ":only-of-type".into(),
        Pseudo::Root => ":root".into(),
        Pseudo::Empty => ":empty".into(),
        Pseudo::Dynamic(n) => format!(":{n}"),
    }
}

/// Serialize one compound selector. A lone universal selector serializes as
/// `*`; a universal selector alongside other simple selectors is dropped
/// (CSSOM-1 §5.2). Simple selectors serialize in canonical order:
/// type, id, class, attribute, pseudo-class.
fn serialize_compound(c: &Compound) -> String {
    let mut s = String::new();
    let has_others = c.tag.is_some()
        || c.id.is_some()
        || !c.classes.is_empty()
        || !c.attrs.is_empty()
        || !c.pseudos.is_empty()
        || c.parent
        || c.scope;
    if c.universal && !has_others {
        s.push('*');
    }
    if let Some(tag) = &c.tag {
        s.push_str(tag);
    }
    if let Some(id) = &c.id {
        s.push('#');
        s.push_str(id);
    }
    for class in &c.classes {
        s.push('.');
        s.push_str(class);
    }
    for attr in &c.attrs {
        s.push_str(&serialize_attr(attr));
    }
    for p in &c.pseudos {
        s.push_str(&serialize_pseudo(p));
    }
    // Internal markers (only present in un-desugared nested selectors).
    if c.parent {
        s.push('&');
    }
    if c.scope {
        s.push_str(":scope");
    }
    s
}

impl fmt::Display for Selector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let last = self.parts.len().saturating_sub(1);
        for (i, (comb, comp)) in self.parts.iter().enumerate() {
            if i > 0 {
                match comb {
                    Some(Combinator::Child) => f.write_str(" > ")?,
                    Some(Combinator::NextSibling) => f.write_str(" + ")?,
                    Some(Combinator::SubsequentSibling) => f.write_str(" ~ ")?,
                    // Descendant (and the parser's implicit default) is a
                    // single space, with no surrounding spaces.
                    Some(Combinator::Descendant) | None => f.write_str(" ")?,
                }
            } else if let Some(comb) = comb {
                // A leading combinator only survives in relative selectors
                // (`:has(> img)`); a leading descendant combinator is
                // meaningless and is dropped.
                match comb {
                    Combinator::Child => f.write_str("> ")?,
                    Combinator::NextSibling => f.write_str("+ ")?,
                    Combinator::SubsequentSibling => f.write_str("~ ")?,
                    Combinator::Descendant => {}
                }
            }
            f.write_str(&serialize_compound(comp))?;
            // A pseudo-element serializes on the last part of the chain only.
            if i == last {
                if let Some(pe) = &comp.pseudo_element {
                    f.write_str("::")?;
                    f.write_str(pe)?;
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Media queries (css-mediaqueries + CSSOM normalization)
// ---------------------------------------------------------------------------

/// One media query: an optional `not`/`only` qualifier, an optional media type
/// (`all` is implied when omitted) and its `and`-joined feature expressions,
/// each already normalized (lowercased names, one space after the colon and
/// after commas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaQuery {
    pub qualifier: Option<String>,
    pub media_type: Option<String>,
    pub features: Vec<String>,
}

/// A parsed media query list — the value behind `CSSMediaRule.media` and
/// `MediaList.mediaText`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MediaQueryList {
    pub queries: Vec<MediaQuery>,
}

impl MediaQueryList {
    /// Parse a comma-separated media query list. An empty (all-whitespace)
    /// list yields no queries; every unparseable query becomes `not all`
    /// (css-mediaqueries error recovery — WPT MediaList-parsing.html).
    pub fn parse(input: &str) -> Self {
        if input.trim().is_empty() {
            return Self::default();
        }
        let queries = split_top_level(input, ',')
            .into_iter()
            .map(parse_media_query)
            .collect();
        Self { queries }
    }

    /// CSSOM `mediaText`: the serialized queries joined with `", "`.
    pub fn media_text(&self) -> String {
        self.queries
            .iter()
            .map(MediaQuery::serialize)
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn is_empty(&self) -> bool {
        self.queries.is_empty()
    }
}

impl MediaQuery {
    /// CSSOM "serialize a media query": an unqualified `all` type is omitted
    /// when features follow (but kept on its own, and kept when negated);
    /// features keep their source order — no sorting, no de-duplication
    /// (WPT serialize-media-rule.html, mediaquery-sort-dedup.html).
    pub fn serialize(&self) -> String {
        let omit_type = self.qualifier.is_none()
            && self.media_type.as_deref() == Some("all")
            && !self.features.is_empty();
        let mut out = String::new();
        if let Some(q) = &self.qualifier {
            out.push_str(q);
            out.push(' ');
        }
        if let Some(t) = &self.media_type {
            if !omit_type {
                out.push_str(t);
            }
        }
        for f in &self.features {
            if !out.is_empty() {
                out.push_str(" and ");
            }
            out.push_str(f);
        }
        out
    }
}

/// CSSOM "serialize a CSS rule" for a childless `@media` rule:
/// `@media <mediaText> {\n}` (WPT serialize-media-rule.html).
pub fn serialize_media_rule(media: &MediaQueryList) -> String {
    format!("@media {} {{\n}}", media.media_text())
}

// ---------------------------------------------------------------------------
// KYVELIX-W765A: conditional group rules (@media / @container) for the cascade
// ---------------------------------------------------------------------------
//
// The engine's wired cascade (this module) previously dropped every at-rule
// block, so `@container`-gated (and nested `@media`-gated) declarations never
// reached computed style. W765A evaluates those conditions at parse time and
// flattens the inner style rules into the existing `StyleRule` model — no
// parallel rule path and `StyleRule`/the cascade plan stay cheap.
//
// KYVELIX-W768A: `@container` is no longer decided at parse time. A top-level
// `@container` block's rules keep their condition (`StyleRule::container`) and
// are evaluated **per element** during the cascade:
//   * extraction lane (`compute_document_styles`, no provider) — against the
//     deterministic **persona-viewport** stub proxy, no layout, no ancestor
//     walk (fast, reproducible across worlds);
//   * full-compat lane (`compute_document_styles_with_containers`) — against
//     the nearest eligible query-container ancestor's measured content box,
//     supplied by the layout crate through [`ContainerSizeProvider`].
// Nested `@media`/`@container` inside a style-rule body keeps the W765A
// parse-time stub evaluation (hoisted in place); deferring *those* would need
// the parent rule to split around the block, which is a follow-up.
//
// Unsupported conditions (`style(…)`, unknown features, a malformed prelude)
// evaluate to "not applied" — never a panic.

/// Deterministic stub viewport used to evaluate nested `@media` in the cascade
/// (matches [`crate::scrape::VisScanOptions::default`]).
const STUB_VIEWPORT_W: f32 = 1280.0;
const STUB_VIEWPORT_H: f32 = 720.0;
/// KYVELIX-W768A: fallback stub container proxy (the pre-W768A fixed
/// 1280×720). The extraction lane uses the **persona viewport** when one is
/// published (see [`set_container_stub_viewport`] /
/// [`container_stub_viewport`]); this constant only survives as the last-resort
/// default when no persona viewport is available at all.
const STUB_CONTAINER_W: f32 = 1280.0;
const STUB_CONTAINER_H: f32 = 720.0;

/// KYVELIX-W768A: packed `(w, h)` f32-bits of the persona viewport used by the
/// extraction-lane stub container proxy. `0` = unset. Published by layout from
/// its persona-derived `StubGeometryConfig`.
///
/// KYVELIX-W771A: the per-thread (per-tab) slot below is authoritative for the
/// tab that published it — W537A gives every tab its own persona viewport, so a
/// purely process-global stub would let two concurrent tabs with different
/// personas cross-contaminate their `@container` stub answers. This atomic
/// stays as the cross-thread fallback, so a thread that never publishes keeps
/// the pre-W771A process-wide behaviour (and the cold env snapshot is still the
/// last resort).
static STUB_CONTAINER_VP: AtomicU64 = AtomicU64::new(0);

thread_local! {
    /// KYVELIX-W771A: packed `(w, h)` f32-bits published on **this** thread.
    /// `0` = never published here ⇒ fall back to STUB_CONTAINER_VP.
    static STUB_CONTAINER_VP_TLS: Cell<u64> = const { Cell::new(0) };
}
/// Cold env snapshot fallback (`KYVELIX_SCRAPE_VIEWPORT_SPEC` /
/// `KYVELIX_SCRAPE_VIEWPORT_WIDTH|HEIGHT`), read once.
static STUB_CONTAINER_VP_ENV: OnceLock<(f32, f32)> = OnceLock::new();

/// Publish the persona viewport the extraction-lane stub container proxy should
/// use. Non-finite / non-positive values are ignored. Idempotent: repeated
/// calls with the same persona viewport leave the value unchanged, so the stub
/// is stable across worlds. KYVELIX-W771A: the value is stored per thread (the
/// publishing tab) and mirrored into the process-wide fallback.
pub fn set_container_stub_viewport(width: f32, height: f32) {
    if !(width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0) {
        return;
    }
    let packed = ((width.to_bits() as u64) << 32) | height.to_bits() as u64;
    STUB_CONTAINER_VP_TLS.with(|c| c.set(packed));
    STUB_CONTAINER_VP.store(packed, Ordering::Relaxed);
}

/// The stub container viewport: the viewport published on this thread (W771A),
/// else the last one published anywhere, else the cold
/// `KYVELIX_SCRAPE_VIEWPORT_SPEC` / `…_WIDTH|HEIGHT` env snapshot, else
/// 1280×720. Stable across worlds for a given tab/persona.
pub fn container_stub_viewport() -> (f32, f32) {
    let mut packed = STUB_CONTAINER_VP_TLS.with(|c| c.get());
    if packed == 0 {
        packed = STUB_CONTAINER_VP.load(Ordering::Relaxed);
    }
    if packed != 0 {
        return (
            f32::from_bits((packed >> 32) as u32),
            f32::from_bits(packed as u32),
        );
    }
    *STUB_CONTAINER_VP_ENV.get_or_init(|| {
        // Packed persona spec first (`"w,h,0xseed"`, W542A), then the legacy
        // per-axis vars (the layout stub's cold-config contract).
        if let Ok(spec) = std::env::var("KYVELIX_SCRAPE_VIEWPORT_SPEC") {
            let mut it = spec.split(',');
            let w = it.next().and_then(|v| v.trim().parse::<f32>().ok());
            let h = it.next().and_then(|v| v.trim().parse::<f32>().ok());
            if let (Some(w), Some(h)) = (w, h) {
                if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
                    return (w, h);
                }
            }
        }
        let axis = |k: &str| {
            std::env::var(k)
                .ok()
                .and_then(|v| v.trim().parse::<f32>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
        };
        (
            axis("KYVELIX_SCRAPE_VIEWPORT_WIDTH").unwrap_or(STUB_CONTAINER_W),
            axis("KYVELIX_SCRAPE_VIEWPORT_HEIGHT").unwrap_or(STUB_CONTAINER_H),
        )
    })
}

/// A query container's measured content box, as reported by the layout crate.
///
/// Physical `width`/`height` (the shared media evaluator works on the physical
/// features after the logical `inline-size`/`block-size` rewrite).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContainerSize {
    pub width: f32,
    pub height: f32,
    /// `container-type: size` ⇒ the block axis is queryable (and size
    /// containment was applied). `container-type: inline-size` ⇒ `false`:
    /// `height` / `block-size` / `orientation` / `aspect-ratio` queries are
    /// *unknown* against such a container (css-contain-3 §3.1), so the rule
    /// does not apply.
    pub block_axis: bool,
}

/// KYVELIX-W768A: measurement hook for `@container` evaluation.
///
/// css owns the DOM semantics (nearest eligible ancestor, `container-name`
/// matching, no self-matching); layout owns the geometry. The layout crate
/// implements this over its box tree (`layout::container::ContainerGeometry`)
/// — css itself never sees a box or a layout type (readme.md §5.0 seam).
pub trait ContainerSizeProvider {
    /// Content-box size of the query container generated by `node`, or `None`
    /// when the node has no box (so it cannot be queried).
    fn container_size(&self, node: NodeId) -> Option<ContainerSize>;
}

/// The `container-type` of an element's computed style (`normal` when absent).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerType {
    Normal,
    Size,
    InlineSize,
}

impl ContainerType {
    /// Does this container type establish a query container at all?
    #[inline]
    pub fn is_container(self) -> bool {
        !matches!(self, ContainerType::Normal)
    }
}

/// Read `container-type` (or the `container` shorthand's `/ <type>` half) from
/// a computed style. The shorthand is not expanded into longhands by the
/// cascade, so both spellings are honoured here.
pub fn container_type(style: &ComputedStyle) -> ContainerType {
    if let Some(v) = style.get("container-type") {
        return match v.trim() {
            "size" => ContainerType::Size,
            "inline-size" => ContainerType::InlineSize,
            _ => ContainerType::Normal,
        };
    }
    if let Some(v) = style.get("container") {
        if let Some((_, ty)) = v.split_once('/') {
            return match ty.trim() {
                "size" => ContainerType::Size,
                "inline-size" => ContainerType::InlineSize,
                _ => ContainerType::Normal,
            };
        }
    }
    ContainerType::Normal
}

/// Does `style`'s `container-name` (or the `container` shorthand's name half)
/// list `name`? `container-name: none` never matches.
pub fn container_has_name(style: &ComputedStyle, name: &str) -> bool {
    if let Some(v) = style.get("container-name") {
        return v
            .split_whitespace()
            .any(|n| n.eq_ignore_ascii_case(name));
    }
    if let Some(v) = style.get("container") {
        let first = v.split('/').next().unwrap_or("").trim();
        return first.split_whitespace().any(|n| n.eq_ignore_ascii_case(name));
    }
    false
}

/// One `@container` condition attached to a [`StyleRule`]: the optional
/// container name, the (already-split) condition text and whether it queries
/// the block axis. `inner` chains a `@container` nested inside another
/// `@container` block (all layers must match).
#[derive(Debug, Clone)]
pub struct ContainerCond {
    /// `container-name` filter (`None` = any container).
    pub name: Option<Box<str>>,
    /// The condition text, evaluated by the shared media-query evaluator.
    pub prelude: Box<str>,
    /// True when the condition queries the block axis (`height` /
    /// `block-size` / `orientation` / `aspect-ratio`) — such a query is
    /// unknown against an `inline-size` container.
    pub needs_block: bool,
    /// An enclosing `@container` block's condition.
    pub inner: Option<Box<ContainerCond>>,
}

impl ContainerCond {
    /// Parse a `@container` prelude. `None` for an unparseable/empty prelude
    /// (the block is then dropped, exactly as before).
    pub fn parse(prelude: &str) -> Option<Self> {
        let (cond, name) = container_prelude(prelude)?;
        Some(Self {
            name: name.map(Into::into),
            prelude: cond.into(),
            needs_block: cond_needs_block(cond),
            inner: None,
        })
    }

    /// Wrap this condition in an enclosing `@container` block's condition.
    pub fn wrap_outer(self, outer: ContainerCond) -> ContainerCond {
        let mut outer = outer;
        outer.inner = Some(Box::new(self));
        outer
    }
}

/// Does the condition text query the block axis? Textual scan of the closed
/// feature vocabulary (the evaluator is string based).
fn cond_needs_block(cond: &str) -> bool {
    let lower = cond.to_ascii_lowercase();
    ["height", "block-size", "orientation", "aspect-ratio"]
        .iter()
        .any(|f| lower.contains(f))
}

/// The extraction-lane stub container: a persona-viewport-sized proxy with both
/// axes queryable (the pre-W768A semantics, now persona derived).
fn stub_container_size() -> ContainerSize {
    let (w, h) = container_stub_viewport();
    ContainerSize { width: w, height: h, block_axis: true }
}

/// Split an at-rule prelude (`@name rest`) into `(name, rest)` (name without
/// the leading `@`).
fn split_at_rule_name(prelude: &str) -> (&str, &str) {
    let b = prelude.as_bytes();
    if b.is_empty() {
        return ("", "");
    }
    let mut i = 1usize;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'-' || b[i] == b'_') {
        i += 1;
    }
    // `i` starts at 1 and never exceeds `b.len()`, so both slices are valid.
    (&prelude[1..i], &prelude[i..])
}

/// Evaluate an `@media` prelude against the stub viewport. Empty prelude → true
/// (a bare `@media { … }` is invalid CSS, but treating it as "all" is safe).
fn media_condition_matches(prelude: &str, w: f32, h: f32) -> bool {
    let mut opts = crate::scrape::VisScanOptions::default();
    opts.viewport_w = w;
    opts.viewport_h = h;
    crate::vis_media::media_list_matches(prelude.trim(), &opts)
}

/// Is `s` the identifier `word` (ASCII-case-insensitive) followed by a
/// non-ident character (or the end)?
fn starts_with_word_ic(s: &str, word: &str) -> bool {
    s.len() >= word.len()
        && s.as_bytes()[..word.len()].eq_ignore_ascii_case(word.as_bytes())
        && s[word.len()..]
            .chars()
            .next()
            .map_or(true, |c| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
}

/// Split a `@container` prelude into `(condition, optional name)`.
///
/// `@container card (min-width: 400px)` → `("(min-width: 400px)", Some("card"))`
/// `@container (min-width: 400px)` → `("(min-width: 400px)", None)`
/// `@container not (width > 10px)` → `("not (width > 10px)", None)`
/// An empty/odd prelude → `None` (the block is then not applied).
fn container_prelude(prelude: &str) -> Option<(&str, Option<&str>)> {
    let t = prelude.trim();
    if t.is_empty() {
        return None;
    }
    // A condition starts with `(` or `not`; otherwise the first ident is a
    // container name (or a `style(…)` query, which is treated as a condition
    // and evaluated as unsupported → not applied).
    if t.starts_with('(') || starts_with_word_ic(t, "not") {
        return Some((t, None));
    }
    let b = t.as_bytes();
    let mut end = 0usize;
    while end < b.len() && (b[end].is_ascii_alphanumeric() || b[end] == b'-' || b[end] == b'_') {
        end += 1;
    }
    if end == 0 {
        return None;
    }
    let name = &t[..end];
    let rest = t[end..].trim_start();
    if rest.is_empty() {
        // A bare name with no condition is not a valid container query.
        return None;
    }
    Some((rest, Some(name)))
}

/// Rewrite the logical-size container features `inline-size` / `block-size`
/// (and `inline-size`/`block-size` variants of min-/max-) to the physical
/// `width`/`height` the shared media evaluator understands. Values never carry
/// these words, so a case-insensitive whole-text replace is safe here.
fn normalize_container_features(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    if !lower.contains("inline-size") && !lower.contains("block-size") {
        return text.to_string();
    }
    lower
        .replace("inline-size", "width")
        .replace("block-size", "height")
}

/// Evaluate a `@container` prelude against a container size. Unsupported
/// conditions evaluate to `false` (rule not applied) — the required
/// fail-open-to-inert behaviour, never a crash.
fn container_condition_matches(prelude: &str, w: f32, h: f32) -> bool {
    let Some((cond, _name)) = container_prelude(prelude) else {
        return false;
    };
    let normalized = normalize_container_features(cond);
    let mut opts = crate::scrape::VisScanOptions::default();
    opts.viewport_w = w;
    opts.viewport_h = h;
    // Unsupported feature ⇒ not applied (the media evaluator's Include policy
    // would over-apply `style(…)`/unknown features, so Exclude is required).
    opts.unknown_media = crate::scrape::VisUnknownMedia::Exclude;
    crate::vis_media::media_list_matches(&normalized, &opts)
}

/// Does a conditional group-rule prelude (`@media` / `@container` name + rest)
/// apply under the stub geometry?
fn at_rule_applies(name: &str, rest: &str) -> bool {
    if name.eq_ignore_ascii_case("media") {
        media_condition_matches(rest, STUB_VIEWPORT_W, STUB_VIEWPORT_H)
    } else if name.eq_ignore_ascii_case("container") {
        let stub = stub_container_size();
        container_condition_matches(rest, stub.width, stub.height)
    } else {
        false
    }
}

/// KYVELIX-W768A: evaluate a rule's `@container` condition for one element.
///
/// * `provider == None` (extraction / stub lane): the condition is evaluated
///   against the persona-viewport stub proxy, for every element — the
///   deterministic W765A behaviour, no layout, no ancestor walk.
/// * `provider == Some(..)` (full-compat lane): the nearest eligible query
///   container **ancestor** of `node` is resolved from the already-computed
///   styles of the walk (`out`) — no self-matching, `container-name` honoured —
///   and its measured content box is asked of the provider. No eligible
///   container ⇒ the query is unknown ⇒ the rule does not apply.
fn container_cond_applies(
    doc: &Document,
    out: &[ComputedStyle],
    provider: Option<&dyn ContainerSizeProvider>,
    node: NodeId,
    cond: &ContainerCond,
    memo: &mut SmallVec<[(usize, Option<ContainerSize>); 2]>,
) -> bool {
    let size = match provider {
        None => Some(stub_container_size()),
        Some(p) => {
            // Memo keyed by the condition's address (identity): every rule
            // keeps its own `ContainerCond` for the sheet's lifetime, so the
            // address is stable and collision-free — no borrowed `&str` key
            // and no allocation.
            let key = cond as *const ContainerCond as usize;
            match memo.iter().find(|(k, _)| *k == key) {
                Some((_, cached)) => *cached,
                None => {
                    let size = resolve_container_size(doc, out, p, node, cond.name.as_deref());
                    memo.push((key, size));
                    size
                }
            }
        }
    };
    let Some(size) = size else { return false };
    if cond.needs_block && !size.block_axis {
        return false;
    }
    if !container_condition_matches(&cond.prelude, size.width, size.height) {
        return false;
    }
    match &cond.inner {
        Some(inner) => container_cond_applies(doc, out, provider, node, inner, memo),
        None => true,
    }
}

/// Walk `node`'s ancestors for the nearest query container matching `name`.
/// `out` holds the styles already computed by the cascade walk (parents are
/// processed before children, so every ancestor's style is final here).
fn resolve_container_size(
    doc: &Document,
    out: &[ComputedStyle],
    provider: &dyn ContainerSizeProvider,
    node: NodeId,
    name: Option<&str>,
) -> Option<ContainerSize> {
    let mut found = None;
    let mut cur = doc.parent(node);
    while let Some(p) = cur {
        let Some(st) = out.get(p.as_u32() as usize) else {
            break;
        };
        if container_type(st).is_container()
            && name.map_or(true, |n| container_has_name(st, n))
        {
            // A boxless container (e.g. `display: none`) cannot be queried,
            // and neither can its descendants: stop here.
            found = provider.container_size(p);
            break;
        }
        cur = doc.parent(p);
    }
    found
}

/// The `not all` fallback for an unparseable query.
fn not_all_query() -> MediaQuery {
    MediaQuery {
        qualifier: Some("not".into()),
        media_type: Some("all".into()),
        features: Vec::new(),
    }
}

/// One token of a media query: a bare word (`not`, `only`, `and`, a media
/// type) or a parenthesized feature expression.
enum MediaTok {
    Word(String),
    Feature(String),
}

fn parse_media_query(input: &str) -> MediaQuery {
    let mut toks: Vec<MediaTok> = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        if rest.starts_with('(') {
            let Some(end) = find_matching_paren(rest) else {
                return not_all_query();
            };
            match normalize_media_feature(rest[1..end].trim()) {
                Some(f) => toks.push(MediaTok::Feature(f)),
                None => return not_all_query(),
            }
            rest = rest[end + 1..].trim_start();
        } else {
            let len = rest
                .find(|c: char| c.is_whitespace() || c == '(')
                .unwrap_or(rest.len());
            toks.push(MediaTok::Word(rest[..len].to_ascii_lowercase()));
            rest = rest[len..].trim_start();
        }
    }

    let mut i = 0usize;
    let mut qualifier = None;
    let mut media_type = None;
    let mut features: Vec<String> = Vec::new();

    // Optional leading `not` / `only`.
    if let Some(MediaTok::Word(w)) = toks.get(i) {
        if w == "not" || w == "only" {
            qualifier = Some(w.clone());
            i += 1;
        }
    }
    // Optional media type (absent → `all`).
    if let Some(MediaTok::Word(w)) = toks.get(i) {
        if w != "and" {
            if !is_valid_ident(w) {
                return not_all_query();
            }
            media_type = Some(w.clone());
            i += 1;
        }
    }
    // A feature may lead when there is no type (with or without a qualifier).
    if media_type.is_none() {
        if let Some(MediaTok::Feature(f)) = toks.get(i) {
            features.push(f.clone());
            i += 1;
        }
    }
    // Then only `and <feature>` pairs.
    while i < toks.len() {
        match &toks[i] {
            MediaTok::Word(w) if w == "and" => {
                i += 1;
                match toks.get(i) {
                    Some(MediaTok::Feature(f)) => features.push(f.clone()),
                    _ => return not_all_query(),
                }
                i += 1;
            }
            _ => return not_all_query(),
        }
    }
    MediaQuery {
        qualifier,
        media_type,
        features,
    }
}

/// Normalize one media feature expression: `(min-width:10px)` becomes
/// `(min-width: 10px)`, `(Color)` becomes `(color)`. Returns `None` when the
/// expression is not a valid feature.
fn normalize_media_feature(inner: &str) -> Option<String> {
    if inner.is_empty() {
        return None;
    }
    match find_top_level_colon(inner) {
        Some(colon) => {
            let name = inner[..colon].trim().to_ascii_lowercase();
            let value = inner[colon + 1..].trim();
            if name.is_empty() || value.is_empty() || !is_valid_ident(&name) {
                return None;
            }
            Some(format!("({}: {})", name, serialize_value("", value)))
        }
        None => {
            let name = inner.trim().to_ascii_lowercase();
            if !is_valid_ident(&name) {
                return None;
            }
            Some(format!("({name})"))
        }
    }
}

/// Byte index of the `)` matching the `(` at the start of `s`.
fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '\\' => escaped = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

/// A CSS identifier: starts with a letter (or `-` + letter), then ident chars.
fn is_valid_ident(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if is_ident_start(c) => {}
        Some('-') => match chars.next() {
            Some(c) if is_ident_start(c) => {}
            _ => return false,
        },
        _ => return false,
    }
    chars.all(is_ident_char)
}

fn is_ident_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_' || !c.is_ascii()
}

fn is_ident_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_' || !c.is_ascii()
}

// ---------------------------------------------------------------------------
// CSS.supports / @supports conditions (css-conditional-3)
// ---------------------------------------------------------------------------

/// Property names the engine understands (lowercased, space-separated).
/// `CSS.supports` reports `false` for anything outside this list; declaration
/// *parsing* still preserves unknown properties (css-syntax is syntax-only).
const KNOWN_PROPERTIES: &str = "-webkit-app-region -webkit-appearance -webkit-background-clip -webkit-background-origin -webkit-background-size -webkit-border-image -webkit-box-align -webkit-box-direction -webkit-box-flex -webkit-box-ordinal-group -webkit-box-orient -webkit-box-pack -webkit-column-break-after -webkit-column-break-before -webkit-column-break-inside -webkit-column-count -webkit-column-gap -webkit-column-rule -webkit-column-rule-color -webkit-column-rule-style -webkit-column-rule-width -webkit-column-span -webkit-column-width -webkit-columns -webkit-font-feature-settings -webkit-font-smoothing -webkit-hyphenate-character -webkit-line-break -webkit-line-clamp -webkit-locale -webkit-logical-height -webkit-logical-width -webkit-mask -webkit-mask-box-image -webkit-mask-box-image-outset -webkit-mask-box-image-repeat -webkit-mask-box-image-slice -webkit-mask-box-image-source -webkit-mask-box-image-width -webkit-mask-clip -webkit-mask-composite -webkit-mask-image -webkit-mask-origin -webkit-mask-position -webkit-mask-repeat -webkit-mask-size -webkit-perspective-origin-x -webkit-perspective-origin-y -webkit-perspective-origin-z -webkit-print-color-adjust -webkit-rtl-ordering -webkit-shape-margin -webkit-shape-outside -webkit-tap-highlight-color -webkit-text-decorations-in-effect -webkit-text-emphasis -webkit-text-emphasis-color -webkit-text-emphasis-position -webkit-text-emphasis-style -webkit-text-fill-color -webkit-text-orientation -webkit-text-security -webkit-text-size-adjust -webkit-text-stroke -webkit-text-stroke-color -webkit-text-stroke-width -webkit-transform-origin-x -webkit-transform-origin-y -webkit-transform-origin-z -webkit-user-drag -webkit-user-modify -webkit-user-select -webkit-writing-mode accent-color align-content align-items align-self all anchor-name animation animation-delay animation-direction animation-duration animation-fill-mode animation-iteration-count animation-name animation-play-state animation-timing-function appearance aspect-ratio backdrop-filter backface-visibility background background-attachment background-blend-mode background-clip background-color background-image background-origin background-position background-position-x background-position-y background-repeat background-size block-size border border-block border-block-color border-block-end border-block-end-color border-block-end-style border-block-end-width border-block-start border-block-start-color border-block-start-style border-block-start-width border-block-style border-block-width border-bottom border-bottom-color border-bottom-left-radius border-bottom-right-radius border-bottom-style border-bottom-width border-collapse border-color border-end-end-radius border-end-start-radius border-image border-image-outset border-image-repeat border-image-slice border-image-source border-image-width border-inline border-inline-color border-inline-end border-inline-end-color border-inline-end-style border-inline-end-width border-inline-start border-inline-start-color border-inline-start-style border-inline-start-width border-inline-style border-inline-width border-left border-left-color border-left-style border-left-width border-radius border-right border-right-color border-right-style border-right-width border-spacing border-start-end-radius border-start-start-radius border-style border-top border-top-color border-top-left-radius border-top-right-radius border-top-style border-top-width border-width bottom box-decoration-break box-shadow box-sizing break-after break-before break-inside caption-side caret-color clear clip clip-path color color-scheme column-count column-fill column-gap column-rule column-rule-color column-rule-style column-rule-width column-span column-width columns contain contain-intrinsic-block-size contain-intrinsic-height contain-intrinsic-inline-size contain-intrinsic-size contain-intrinsic-width container container-name container-type content content-visibility counter-increment counter-reset counter-set cursor direction display empty-cells field-sizing filter flex flex-basis flex-direction flex-flow flex-grow flex-shrink flex-wrap float font font-family font-feature-settings font-kerning font-optical-sizing font-size font-size-adjust font-stretch font-style font-variant font-variant-alternates font-variant-caps font-variant-east-asian font-variant-ligatures font-variant-numeric font-variant-position font-variation-settings font-weight forced-color-adjust gap grid grid-area grid-auto-columns grid-auto-flow grid-auto-rows grid-column grid-column-end grid-column-gap grid-column-start grid-gap grid-row grid-row-end grid-row-gap grid-row-start grid-template grid-template-areas grid-template-columns grid-template-rows height hyphens image-orientation image-rendering initial-letter inline-size inset inset-block inset-block-end inset-block-start inset-inline inset-inline-end inset-inline-start interpolate-size isolation justify-content justify-items justify-self left letter-spacing line-break line-height list-style list-style-image list-style-position list-style-type margin margin-block margin-block-end margin-block-start margin-bottom margin-inline margin-inline-end margin-inline-start margin-left margin-right margin-top marker-end marker-start mask mask-clip mask-composite mask-image mask-mode mask-origin mask-position mask-repeat mask-size mask-type math-depth math-shift math-style max-block-size max-height max-inline-size max-width min-block-size min-height min-inline-size min-width mix-blend-mode object-fit object-position offset offset-anchor offset-distance offset-path offset-position offset-rotate opacity order orphans outline outline-color outline-offset outline-style outline-width overflow overflow-anchor overflow-wrap overflow-x overflow-y overscroll-behavior overscroll-behavior-block overscroll-behavior-inline overscroll-behavior-x overscroll-behavior-y padding padding-block padding-block-end padding-block-start padding-bottom padding-inline padding-inline-end padding-inline-start padding-left padding-right padding-top page page-break-after page-break-before page-break-inside paint-order perspective perspective-origin place-content place-items place-self pointer-events position position-anchor position-area position-try-fallbacks quotes resize right rotate row-gap ruby-align ruby-position scale scroll-behavior scroll-margin scroll-margin-block scroll-margin-block-end scroll-margin-block-start scroll-margin-bottom scroll-margin-inline scroll-margin-inline-end scroll-margin-inline-start scroll-margin-left scroll-margin-right scroll-margin-top scroll-padding scroll-padding-block scroll-padding-block-end scroll-padding-block-start scroll-padding-bottom scroll-padding-inline scroll-padding-inline-end scroll-padding-inline-start scroll-padding-left scroll-padding-right scroll-padding-top scroll-snap-align scroll-snap-stop scroll-snap-type scrollbar-color scrollbar-gutter scrollbar-width shape-image-threshold shape-margin shape-outside tab-size table-layout text-align text-align-last text-anchor text-combine-upright text-decoration text-decoration-color text-decoration-line text-decoration-skip-ink text-decoration-style text-decoration-thickness text-emphasis text-emphasis-color text-emphasis-position text-emphasis-style text-indent text-orientation text-overflow text-rendering text-shadow text-size-adjust text-transform text-underline-offset text-underline-position top touch-action transform transform-box transform-origin transform-style transition transition-delay transition-duration transition-property transition-timing-function translate unicode-bidi user-select vertical-align view-transition-class view-transition-name visibility white-space white-space-collapse widows width will-change word-break word-spacing word-wrap writing-mode z-index zoom";

/// CSS named colors (css-color-4), space-separated.
const NAMED_COLORS: &str = "aliceblue antiquewhite aqua aquamarine azure beige bisque black blanchedalmond blue blueviolet brown burlywood cadetblue chartreuse chocolate coral cornflowerblue cornsilk crimson cyan darkblue darkcyan darkgoldenrod darkgray darkgreen darkgrey darkkhaki darkmagenta darkolivegreen darkorange darkorchid darkred darksalmon darkseagreen darkslateblue darkslategray darkslategrey darkturquoise darkviolet deeppink deepskyblue dimgray dimgrey dodgerblue firebrick floralwhite forestgreen fuchsia gainsboro ghostwhite gold goldenrod gray green greenyellow grey honeydew hotpink indianred indigo ivory khaki lavender lavenderblush lawngreen lemonchiffon lightblue lightcoral lightcyan lightgoldenrodyellow lightgray lightgreen lightgrey lightpink lightsalmon lightseagreen lightskyblue lightslategray lightslategrey lightsteelblue lightyellow lime limegreen linen magenta maroon mediumaquamarine mediumblue mediumorchid mediumpurple mediumseagreen mediumslateblue mediumspringgreen mediumturquoise mediumvioletred midnightblue mintcream mistyrose moccasin navajowhite navy oldlace olive olivedrab orange orangered orchid palegoldenrod palegreen paleturquoise palevioletred papayawhip peachpuff peru pink plum powderblue purple rebeccapurple red rosybrown royalblue saddlebrown salmon sandybrown seagreen seashell sienna silver skyblue slateblue slategray slategrey snow springgreen steelblue tan teal thistle tomato turquoise violet wheat white whitesmoke yellow yellowgreen";

/// `CSS.supports(property, value)` (css-conditional-3).
///
/// A property name is an `<ident>`: any whitespace makes it invalid, while the
/// value is trimmed. Custom properties accept any syntactically valid value;
/// known properties are checked against a small per-property grammar.
pub fn supports_property_value(property: &str, value: &str) -> bool {
    if property.is_empty() || property.chars().any(char::is_whitespace) {
        return false;
    }
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if property.starts_with("--") {
        return value_is_syntactically_ok(value);
    }
    if !is_known_property(property) {
        return false;
    }
    value_matches_property(property, value)
}

/// `CSS.supports(conditionText)` (css-conditional-3 §supports syntax):
/// `(declaration)`, `not (…)`, `and`/`or` chains, nested parens, or a bare
/// declaration. Anything unparseable (or a general-enclosed block) is `false`.
pub fn supports_condition(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if !t.starts_with('(') && !starts_with_keyword(t, "not") {
        // A bare declaration is a valid condition on its own.
        return supports_declaration_text(t);
    }
    let mut p = CondParser::new(t);
    match p.parse_disjunction() {
        Some(v) => v && p.at_end(),
        None => false,
    }
}

/// Evaluate `property: value` as a supports declaration.
fn supports_declaration_text(s: &str) -> bool {
    let Some(colon) = find_top_level_colon(s) else {
        return false;
    };
    let property = s[..colon].trim();
    let value = s[colon + 1..].trim();
    if property.is_empty() || value.is_empty() {
        return false;
    }
    supports_property_value(property, value)
}

fn is_known_property(name: &str) -> bool {
    KNOWN_PROPERTIES.split(' ').any(|p| p == name)
}

/// True when `s` starts with the identifier `kw` followed by whitespace or `(`.
fn starts_with_keyword(s: &str, kw: &str) -> bool {
    if s.len() < kw.len() || !s[..kw.len()].eq_ignore_ascii_case(kw) {
        return false;
    }
    match s[kw.len()..].chars().next() {
        Some(c) => c.is_whitespace() || c == '(',
        None => false,
    }
}

/// Recursive-descent parser for supports condition text.
struct CondParser<'a> {
    rest: &'a str,
}

impl<'a> CondParser<'a> {
    fn new(s: &'a str) -> Self {
        Self { rest: s.trim() }
    }

    fn at_end(&self) -> bool {
        self.rest.is_empty()
    }

    /// `disjunction := conjunction ( "or" conjunction )*`
    fn parse_disjunction(&mut self) -> Option<bool> {
        let mut value = self.parse_conjunction()?;
        while self.eat_keyword("or") {
            let rhs = self.parse_conjunction()?;
            value = value || rhs;
        }
        Some(value)
    }

    /// `conjunction := term ( "and" term )*`
    fn parse_conjunction(&mut self) -> Option<bool> {
        let mut value = self.parse_term()?;
        while self.eat_keyword("and") {
            let rhs = self.parse_term()?;
            value = value && rhs;
        }
        Some(value)
    }

    /// `term := "not" term | "(" condition ")"`
    fn parse_term(&mut self) -> Option<bool> {
        self.rest = self.rest.trim_start();
        if self.eat_keyword("not") {
            return Some(!self.parse_term()?);
        }
        if let Some(after) = self.rest.strip_prefix('(') {
            let end = find_matching_paren(self.rest)?;
            let inner = self.rest[1..end].trim();
            self.rest = after[end..].trim_start();
            if inner.is_empty() {
                return Some(false);
            }
            // `(declaration)` — or a nested condition.
            if find_top_level_colon(inner).is_some()
                && !inner.starts_with('(')
                && !starts_with_keyword(inner, "not")
            {
                return Some(supports_declaration_text(inner));
            }
            let mut nested = CondParser::new(inner);
            let value = nested.parse_disjunction()?;
            if !nested.at_end() {
                return None;
            }
            return Some(value);
        }
        None
    }

    /// Consume the keyword `kw` (plus trailing whitespace) when it is next.
    fn eat_keyword(&mut self, kw: &str) -> bool {
        self.rest = self.rest.trim_start();
        if !starts_with_keyword(self.rest, kw) {
            return false;
        }
        let tail = &self.rest[kw.len()..];
        let skip = tail.len() - tail.trim_start().len();
        self.rest = tail[skip..].trim_start();
        true
    }
}

/// Structural validity of a component value list: non-empty, balanced
/// parens/brackets, no top-level `;`/`{`/`}`, and no `!` that is not a
/// trailing `!important`.
fn value_is_syntactically_ok(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '\\' => escaped = true,
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            ';' | '{' | '}' if depth == 0 => return false,
            '!' if depth == 0 => {
                if !value[i + 1..].trim().eq_ignore_ascii_case("important") {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0 && quote.is_none()
}

fn is_global_keyword(v: &str) -> bool {
    matches!(
        v.to_ascii_lowercase().as_str(),
        "inherit" | "initial" | "unset" | "revert" | "revert-layer"
    )
}

// ---------------------------------------------------------------------------
// Value-grammar helpers (css-values-3/4) — Chrome 131 parity
// ---------------------------------------------------------------------------

/// Case-insensitive keyword membership (CSS keywords are ASCII
/// case-insensitive).
fn kw(v: &str, set: &[&str]) -> bool {
    set.iter().any(|k| v.eq_ignore_ascii_case(k))
}

/// `<time>`: seconds or milliseconds.
fn is_time(v: &str) -> bool {
    let Some(unit_start) =
        v.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+' || c == '-'))
    else {
        return false;
    };
    let (num, unit) = v.split_at(unit_start);
    is_number(num) && matches!(unit.to_ascii_lowercase().as_str(), "s" | "ms")
}

/// The `flex` shorthand: `none | [ <flex-grow> <flex-shrink>? ||
/// <flex-basis> ]`. Chrome 131 accepts `1`, `1 1`, `2 3`, `auto`, `none`,
/// `10px` and `1 1 0%`, but rejects `10px 20px` (two bases).
fn is_flex_shorthand(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    let toks = split_top_level_ws(v);
    if toks.is_empty() || toks.len() > 3 {
        return false;
    }
    let mut nums = 0usize;
    let mut basis = 0usize;
    for t in &toks {
        if is_number(t) {
            nums += 1;
        } else if kw(
            t,
            &[
                "auto",
                "content",
                "min-content",
                "max-content",
                "fit-content",
            ],
        ) || is_length_percentage_strict(t)
        {
            basis += 1;
        } else {
            return false;
        }
    }
    nums <= 2 && basis <= 1 && nums + basis >= 1
}

/// `<length-percentage>` without the `auto` keyword.
fn is_length_percentage_strict(v: &str) -> bool {
    is_length(v) || is_percentage(v) || is_math_function(v) || is_var(v)
}

/// `anchor()` — accepted by the inset properties (`top`, `left`, …).
fn is_anchor_fn(v: &str) -> bool {
    matches!(split_function(v), Some((name, args)) if !args.trim().is_empty()
        && name.eq_ignore_ascii_case("anchor"))
}

/// `anchor-size()` — accepted by the sizing properties (`width`, `height`, …).
fn is_anchor_size_fn(v: &str) -> bool {
    matches!(split_function(v), Some((name, args)) if !args.trim().is_empty()
        && name.eq_ignore_ascii_case("anchor-size"))
}

fn parse_number(v: &str) -> Option<f64> {
    if !is_number(v) {
        return None;
    }
    v.parse::<f64>().ok()
}

fn is_quoted_string(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() >= 2 && (b[0] == b'"' || b[0] == b'\'') && b[b.len() - 1] == b[0]
}

fn is_url(v: &str) -> bool {
    matches!(split_function(v), Some(("url", args)) if !args.trim().is_empty())
}

/// `<image>`: `none`, a URL, or any gradient / image-set function.
fn is_image(v: &str) -> bool {
    if kw(v, &["none"]) || is_url(v) {
        return true;
    }
    matches!(split_function(v), Some((name, args)) if !args.trim().is_empty() && matches!(
        name.to_ascii_lowercase().as_str(),
        "linear-gradient" | "radial-gradient" | "conic-gradient"
            | "repeating-linear-gradient" | "repeating-radial-gradient"
            | "repeating-conic-gradient" | "-webkit-linear-gradient"
            | "-webkit-radial-gradient" | "-webkit-repeating-linear-gradient"
            | "-webkit-repeating-radial-gradient" | "-webkit-gradient" | "image-set"
            | "-webkit-image-set" | "cross-fade" | "element" | "paint" | "image"
    ))
}

/// `<position>`: 1–4 components of keywords and `<length-percentage>`.
fn is_position(v: &str) -> bool {
    let parts = split_top_level_ws(v);
    !parts.is_empty()
        && parts.len() <= 4
        && parts.iter().all(|p| {
            kw(p, &["left", "center", "right", "top", "bottom"]) || is_length_percentage_strict(p)
        })
}

fn is_bg_position_component(p: &str) -> bool {
    kw(p, &["left", "center", "right", "top", "bottom"]) || is_length_percentage_strict(p)
}

fn is_bg_size_component(p: &str) -> bool {
    kw(p, &["auto", "cover", "contain"]) || is_length_percentage_strict(p)
}

fn is_bg_repeat_kw(p: &str) -> bool {
    kw(
        p,
        &[
            "repeat",
            "no-repeat",
            "repeat-x",
            "repeat-y",
            "space",
            "round",
        ],
    )
}

fn is_bg_attachment(p: &str) -> bool {
    kw(p, &["scroll", "fixed", "local"])
}

fn is_bg_box(p: &str) -> bool {
    kw(
        p,
        &[
            "border-box",
            "padding-box",
            "content-box",
            "fill-box",
            "stroke-box",
            "view-box",
            "text",
        ],
    )
}

/// `background` shorthand: a comma-separated list of `<bg-layer>`s ending in
/// `<final-bg-layer>` — the only layer allowed to carry a `<color>`.
fn is_background(v: &str) -> bool {
    let layers: Vec<&str> = split_top_level(v, ',').iter().map(|s| s.trim()).collect();
    if layers.iter().any(|l| l.is_empty()) {
        return false;
    }
    let mut seen_color = false;
    for (i, layer) in layers.iter().enumerate() {
        if !is_bg_layer(layer, i + 1 == layers.len(), &mut seen_color) {
            return false;
        }
    }
    true
}

fn is_bg_layer(layer: &str, final_layer: bool, seen_color: &mut bool) -> bool {
    let parts = split_top_level_ws(layer);
    if parts.is_empty() {
        return false;
    }
    let mut position_seen = false;
    let mut i = 0;
    while i < parts.len() {
        let p = parts[i];
        if p == "/" {
            // `<bg-size>` must follow a `<position>`.
            if !position_seen {
                return false;
            }
            i += 1;
            let start = i;
            while i < parts.len()
                && !is_bg_repeat_kw(parts[i])
                && !is_bg_attachment(parts[i])
                && !is_bg_box(parts[i])
                && !is_color(parts[i])
                && parts[i] != "/"
            {
                i += 1;
            }
            if i == start || i - start > 2 {
                return false;
            }
            if !parts[start..i].iter().all(|s| is_bg_size_component(s)) {
                return false;
            }
            continue;
        }
        if is_color(p) {
            if !final_layer || *seen_color {
                return false;
            }
            *seen_color = true;
        } else if is_image(p) {
            // `<bg-image>`
        } else if is_bg_position_component(p) {
            position_seen = true;
        } else if is_bg_repeat_kw(p) || is_bg_attachment(p) || is_bg_box(p) {
            // `<repeat-style>` / `<attachment>` / `<box>`
        } else {
            return false;
        }
        i += 1;
    }
    true
}

/// `mask` shorthand: comma-separated mask layers, no `<color>`.
/// `mask` keywords (one `<mask>` layer).
const MASK_KEYWORDS: &[&str] = &[
    "none",
    "add",
    "subtract",
    "intersect",
    "exclude",
    "alpha",
    "luminance",
    "match-source",
    "repeat",
    "no-repeat",
    "repeat-x",
    "repeat-y",
    "space",
    "round",
    "scroll",
    "fixed",
    "local",
    "border-box",
    "padding-box",
    "content-box",
    "fill-box",
    "stroke-box",
    "view-box",
    "no-clip",
    "text",
    "left",
    "center",
    "right",
    "top",
    "bottom",
];

/// `mask`: a comma list of `<mask-layer>`s. Each layer is
/// `<mask-reference> <position>? [ / <bg-size> ]? <repeat-style>?
/// <geometry-box>? <composite>? <mode>?`.
fn is_mask(v: &str) -> bool {
    split_top_level(v, ',').iter().all(|layer| {
        let parts = split_top_level_ws(layer.trim());
        if parts.is_empty() {
            return false;
        }
        let mut position_seen = false;
        let mut i = 0;
        while i < parts.len() {
            let p = parts[i];
            if p == "/" {
                // `<bg-size>` must follow a `<position>`.
                if !position_seen {
                    return false;
                }
                i += 1;
                let start = i;
                while i < parts.len() && parts[i] != "/" && !kw(parts[i], MASK_KEYWORDS) {
                    i += 1;
                }
                if i == start || i - start > 2 {
                    return false;
                }
                if !parts[start..i].iter().all(|s| is_bg_size_component(s)) {
                    return false;
                }
                continue;
            }
            if kw(p, MASK_KEYWORDS) {
                if kw(p, &["left", "center", "right", "top", "bottom"]) {
                    position_seen = true;
                }
                i += 1;
                continue;
            }
            if is_length_percentage_strict(p) {
                position_seen = true;
                i += 1;
                continue;
            }
            if is_image(p) {
                i += 1;
                continue;
            }
            return false;
        }
        true
    })
}

/// Legacy `-webkit-mask-box-image` shorthand.
/// The legacy `-webkit-mask-box-image` shorthand:
/// `none | <image> [ <slice> ]? [ / <width> <outset> <repeat> ]?`.
fn is_legacy_mask_box_image(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    let parts: Vec<&str> = split_top_level(v, '/').iter().map(|s| s.trim()).collect();
    if parts.len() > 2 || parts.iter().any(|s| s.is_empty()) {
        return false;
    }
    // The source half: `<image>` optionally followed by `<slice>` numbers.
    let head = split_top_level_ws(parts[0]);
    if head.is_empty() || !is_image(head[0]) {
        return false;
    }
    if !head[1..].iter().all(|t| is_number(t) || is_percentage(t)) {
        return false;
    }
    if parts.len() == 1 {
        return true;
    }
    let toks = split_top_level_ws(parts[1]);
    !toks.is_empty()
        && toks.iter().all(|t| {
            is_number(t)
                || is_percentage(t)
                || is_length(t)
                || kw(t, &["fill", "auto", "repeat", "round", "stretch", "space"])
        })
}

/// `<blend-mode>`.
const BLEND_MODES: &[&str] = &[
    "normal",
    "multiply",
    "screen",
    "overlay",
    "darken",
    "lighten",
    "color-dodge",
    "color-burn",
    "hard-light",
    "soft-light",
    "difference",
    "exclusion",
    "hue",
    "saturation",
    "color",
    "luminosity",
    "plus-lighter",
];

/// `<line-style>`.
const LINE_STYLES: &[&str] = &[
    "none", "hidden", "dotted", "dashed", "solid", "double", "groove", "ridge", "inset", "outset",
];

/// `<line-width> || <line-style> || <color>` (border / column-rule).
fn is_line_shorthand(v: &str) -> bool {
    let parts = split_top_level_ws(v);
    !parts.is_empty()
        && parts.iter().all(|p| {
            kw(p, &["thin", "medium", "thick"]) || is_length(p) || kw(p, LINE_STYLES) || is_color(p)
        })
}

/// `<single-easing-function>`.
fn is_easing(v: &str) -> bool {
    kw(
        v,
        &[
            "ease",
            "linear",
            "ease-in",
            "ease-out",
            "ease-in-out",
            "step-start",
            "step-end",
        ],
    ) || matches!(split_function(v), Some((name, args)) if !args.trim().is_empty() && matches!(
        name.to_ascii_lowercase().as_str(),
        "steps" | "cubic-bezier" | "linear"
    ))
}

/// `<transform-list>`.
const TRANSFORM_FNS: &[&str] = &[
    "matrix",
    "matrix3d",
    "translate",
    "translate3d",
    "translatex",
    "translatey",
    "translatez",
    "scale",
    "scale3d",
    "scalex",
    "scaley",
    "scalez",
    "rotate",
    "rotate3d",
    "rotatex",
    "rotatey",
    "rotatez",
    "skew",
    "skewx",
    "skewy",
    "perspective",
];

fn is_transform_list(v: &str) -> bool {
    kw(v, &["none"]) || {
        let parts = split_top_level_ws(v);
        !parts.is_empty()
            && parts.iter().all(|p| {
                matches!(split_function(p), Some((name, args)) if !args.trim().is_empty()
                        && TRANSFORM_FNS.contains(&name.to_ascii_lowercase().as_str()))
            })
    }
}

/// `<filter-function>` list.
const FILTER_FNS: &[&str] = &[
    "blur",
    "brightness",
    "contrast",
    "drop-shadow",
    "grayscale",
    "hue-rotate",
    "invert",
    "opacity",
    "saturate",
    "sepia",
];

fn is_filter_list(v: &str) -> bool {
    kw(v, &["none"]) || {
        let parts = split_top_level_ws(v);
        !parts.is_empty()
            && parts.iter().all(|p| {
                is_url(p)
                    || matches!(split_function(p), Some((name, args)) if !args.trim().is_empty()
                            && FILTER_FNS.contains(&name.to_ascii_lowercase().as_str()))
            })
    }
}

/// `<basic-shape>` (Chrome 131 does not accept `xywh()`/`rect()` here yet).
const SHAPE_FNS: &[&str] = &["inset", "circle", "ellipse", "polygon", "path", "shape"];

fn is_basic_shape(v: &str) -> bool {
    matches!(split_function(v), Some((name, args)) if !args.trim().is_empty()
        && SHAPE_FNS.contains(&name.to_ascii_lowercase().as_str()))
}

/// `<shadow>` list for `box-shadow` / `text-shadow`.
/// `<shadow>` list for `box-shadow`: 2–4 `<length>`s, an optional `<color>`
/// and an optional `inset`.
fn is_box_shadow_list(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    split_top_level(v, ',').iter().all(|s| {
        let toks = split_top_level_ws(s.trim());
        let mut lengths = 0usize;
        let mut color = false;
        let mut inset = false;
        for t in toks {
            if kw(t, &["inset"]) {
                if inset {
                    return false;
                }
                inset = true;
            } else if is_length(t) {
                lengths += 1;
            } else if is_color(t) {
                if color {
                    return false;
                }
                color = true;
            } else {
                return false;
            }
        }
        (2..=4).contains(&lengths)
    })
}

/// `<shadow>` list for `text-shadow`: 2–4 `<length>`s and an optional
/// `<color>` — `inset` is a `box-shadow`-only keyword.
fn is_text_shadow_list(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    split_top_level(v, ',').iter().all(|s| {
        let toks = split_top_level_ws(s.trim());
        let mut lengths = 0usize;
        let mut color = false;
        for t in toks {
            if is_length(t) {
                lengths += 1;
            } else if is_color(t) {
                if color {
                    return false;
                }
                color = true;
            } else {
                return false;
            }
        }
        (2..=4).contains(&lengths)
    })
}

const FONT_SIZE_KEYWORDS: &[&str] = &[
    "xx-small",
    "x-small",
    "small",
    "medium",
    "large",
    "x-large",
    "xx-large",
    "xxx-large",
    "larger",
    "smaller",
];

fn is_font_size(v: &str) -> bool {
    kw(v, FONT_SIZE_KEYWORDS) || is_length_percentage_strict(v)
}

fn is_family_name(v: &str) -> bool {
    is_quoted_string(v) || is_valid_ident(v)
}

/// `font` shorthand: a system-font keyword, or
/// `[ <style> || <variant> || <weight> || <stretch> ]? <size> [ / <line-height> ]? <family>`.
fn is_font_shorthand(v: &str) -> bool {
    if kw(
        v,
        &[
            "caption",
            "icon",
            "menu",
            "message-box",
            "small-caption",
            "status-bar",
        ],
    ) {
        return true;
    }
    let toks = split_top_level_ws(v);
    let mut i = 0;
    while i < toks.len() {
        // `oblique <angle>` is a single component.
        if kw(toks[i], &["oblique"]) && i + 1 < toks.len() && is_angle(toks[i + 1]) {
            i += 2;
            continue;
        }
        if kw(
            toks[i],
            &[
                "normal",
                "italic",
                "oblique",
                "small-caps",
                "bold",
                "bolder",
                "lighter",
                "ultra-condensed",
                "extra-condensed",
                "condensed",
                "semi-condensed",
                "semi-expanded",
                "expanded",
                "extra-expanded",
                "ultra-expanded",
            ],
        ) || is_number(toks[i])
        {
            i += 1;
            continue;
        }
        break;
    }
    if i >= toks.len() {
        return false;
    }
    let (size_ok, lh_ok) = match toks[i].split_once('/') {
        Some((s, lh)) => (
            is_font_size(s),
            lh.is_empty()
                || kw(lh, &["normal"])
                || is_number(lh)
                || is_length_percentage_strict(lh),
        ),
        None => (is_font_size(toks[i]), true),
    };
    if !size_ok || !lh_ok {
        return false;
    }
    let family = &toks[i + 1..];
    !family.is_empty() && family.iter().all(|f| is_family_name(f))
}

/// `<counter-style>` names plus the predefined `<list-style-type>` keywords.
const LIST_STYLE_TYPES: &[&str] = &[
    "none",
    "disc",
    "circle",
    "square",
    "decimal",
    "decimal-leading-zero",
    "lower-roman",
    "upper-roman",
    "lower-greek",
    "lower-latin",
    "upper-latin",
    "lower-alpha",
    "upper-alpha",
    "armenian",
    "georgian",
    "hebrew",
    "hiragana",
    "hiragana-iroha",
    "katakana",
    "katakana-iroha",
    "cjk-decimal",
    "cjk-earthly-branch",
    "cjk-heavenly-stem",
    "cjk-ideographic",
    "japanese-formal",
    "japanese-informal",
    "korean-hangul-formal",
    "korean-hanja-formal",
    "korean-hanja-informal",
    "simp-chinese-formal",
    "simp-chinese-informal",
    "trad-chinese-formal",
    "trad-chinese-informal",
    "ethiopic-numeric",
    "arabic-indic",
    "bengali",
    "cambodian",
    "khmer",
    "devanagari",
    "gujarati",
    "gurmukhi",
    "kannada",
    "lao",
    "malayalam",
    "mongolian",
    "myanmar",
    "oriya",
    "persian",
    "telugu",
    "thai",
    "tibetan",
    "disclosure-open",
    "disclosure-closed",
];

/// `list-style-type`: `<counter-style> | <string> | none`. Chrome 131 also
/// accepts a bare `<custom-ident>` (so `inside` parses, it is just ignored).
fn is_list_style_type(v: &str) -> bool {
    kw(v, LIST_STYLE_TYPES) || is_quoted_string(v) || is_valid_ident(v)
}

/// `<ratio>`: `<number> [ / <number> ]?`.
fn is_ratio(v: &str) -> bool {
    // `auto` may prefix the ratio: `auto 16 / 9`.
    let body = v.strip_prefix("auto").map_or(v, |r| r.trim());
    if body.is_empty() {
        return kw(v, &["auto"]);
    }
    match body.split_once('/') {
        Some((a, b)) => is_number(a.trim()) && is_number(b.trim()),
        None => is_number(body),
    }
}

/// `<cursor>` keywords.
const CURSOR_KEYWORDS: &[&str] = &[
    "auto",
    "default",
    "none",
    "context-menu",
    "help",
    "pointer",
    "progress",
    "wait",
    "cell",
    "crosshair",
    "text",
    "vertical-text",
    "alias",
    "copy",
    "move",
    "no-drop",
    "not-allowed",
    "grab",
    "grabbing",
    "e-resize",
    "n-resize",
    "ne-resize",
    "nw-resize",
    "s-resize",
    "se-resize",
    "sw-resize",
    "w-resize",
    "ew-resize",
    "ns-resize",
    "nesw-resize",
    "nwse-resize",
    "col-resize",
    "row-resize",
    "all-scroll",
    "zoom-in",
    "zoom-out",
];

// ---------------------------------------------------------------------------
// Per-property grammar helpers (Chrome 131 parity)
// ---------------------------------------------------------------------------

/// `<display>`: the legacy single-keyword forms plus the two/three-value
/// `[ <outside> || <inside> ] || list-item` combinations. `run-in` was
/// removed from Chrome and is rejected.
fn is_display(v: &str) -> bool {
    const OUTSIDE: &[&str] = &["block", "inline"];
    const INSIDE: &[&str] = &["flow", "flow-root", "table", "flex", "grid", "ruby", "math"];
    const SINGLE: &[&str] = &[
        "block",
        "inline",
        "inline-block",
        "flex",
        "inline-flex",
        "grid",
        "inline-grid",
        "table",
        "inline-table",
        "table-row",
        "table-row-group",
        "table-header-group",
        "table-footer-group",
        "table-column",
        "table-column-group",
        "table-cell",
        "table-caption",
        "list-item",
        "none",
        "contents",
        "flow-root",
        "ruby",
        "ruby-text",
        "math",
    ];
    let toks = split_top_level_ws(v);
    if toks.is_empty() || toks.len() > 3 {
        return false;
    }
    if toks.len() == 1 {
        return kw(toks[0], SINGLE);
    }
    let mut outside = false;
    let mut inside = false;
    let mut listitem = false;
    for t in &toks {
        if kw(t, OUTSIDE) {
            if outside {
                return false;
            }
            outside = true;
        } else if kw(t, INSIDE) {
            if inside {
                return false;
            }
            inside = true;
        } else if kw(t, &["list-item"]) {
            if listitem {
                return false;
            }
            listitem = true;
        } else {
            return false;
        }
    }
    outside || listitem
}

/// `text-decoration`: `<line> || <style> || <color> || <thickness>`.
fn is_text_decoration(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() {
        return false;
    }
    let mut style = false;
    let mut color = false;
    for t in &toks {
        if kw(
            t,
            &[
                "underline",
                "overline",
                "line-through",
                "blink",
                "spelling-error",
                "grammar-error",
            ],
        ) {
            // `<line>` components may repeat.
        } else if kw(t, &["solid", "double", "dotted", "dashed", "wavy"]) {
            if style {
                return false;
            }
            style = true;
        } else if is_color(t) {
            if color {
                return false;
            }
            color = true;
        } else if kw(t, &["auto", "from-font"]) || is_length_percentage_strict(t) {
            // `<thickness>`
        } else {
            return false;
        }
    }
    true
}

/// `list-style`: `<position> || <image> || <type>`. `none` is ambiguous
/// between `<image>` and `<type>` and may appear twice.
fn is_list_style(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() {
        return false;
    }
    let mut pos = false;
    let mut img = false;
    let mut ty = false;
    for t in &toks {
        if kw(t, &["inside", "outside"]) {
            if pos {
                return false;
            }
            pos = true;
        } else if kw(t, &["none"]) {
            img = true;
            ty = true;
        } else if is_image(t) {
            if img {
                return false;
            }
            img = true;
        } else if is_list_style_type(t) {
            if ty {
                return false;
            }
            ty = true;
        } else {
            return false;
        }
    }
    true
}

/// `cursor`: a comma list of `<url> <x> <y>` (hotspot required) and keywords.
fn is_cursor(v: &str) -> bool {
    let parts: Vec<&str> = split_top_level(v, ',').iter().map(|s| s.trim()).collect();
    if parts.is_empty() {
        return false;
    }
    for p in parts {
        let toks = split_top_level_ws(p);
        match toks.len() {
            1 => {
                if !kw(toks[0], CURSOR_KEYWORDS) {
                    return false;
                }
            }
            3 => {
                if !is_url(toks[0]) || !is_number(toks[1]) || !is_number(toks[2]) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// `content`: a whitespace list of `<content-list>` components.
fn is_content(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() {
        return false;
    }
    toks.iter().all(|t| {
        kw(
            t,
            &[
                "normal",
                "none",
                "open-quote",
                "close-quote",
                "no-open-quote",
                "no-close-quote",
            ],
        ) || is_quoted_string(t)
            || is_image(t)
            || matches!(split_function(t), Some((name, args)) if !args.trim().is_empty()
            && matches!(
                name.to_ascii_lowercase().as_str(),
                "counter" | "counters" | "attr" | "url"
            ))
    })
}

/// `quotes`: `none | auto | [ <string> <string> ]+`.
fn is_quoted_string_pairs(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    !toks.is_empty() && toks.len() % 2 == 0 && toks.iter().all(|t| is_quoted_string(t))
}

/// `counter-increment` / `counter-reset` / `counter-set`.
fn is_counter_list(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    let toks = split_top_level_ws(v);
    if toks.is_empty() {
        return false;
    }
    let mut i = 0usize;
    while i < toks.len() {
        if !is_valid_ident(toks[i]) {
            return false;
        }
        i += 1;
        if i < toks.len() && is_integer(toks[i]) {
            i += 1;
        }
    }
    true
}

/// `<geometry-box>`.
fn is_geometry_box(v: &str) -> bool {
    kw(
        v,
        &[
            "content-box",
            "padding-box",
            "border-box",
            "margin-box",
            "fill-box",
            "stroke-box",
            "view-box",
        ],
    )
}

/// `shape-outside`: `none | [ <shape-box> || <basic-shape> ] | <image>`.
fn is_shape_outside(v: &str) -> bool {
    if kw(v, &["none"]) || is_image(v) {
        return true;
    }
    let toks = split_top_level_ws(v);
    !toks.is_empty()
        && toks.len() <= 2
        && toks.iter().all(|t| is_geometry_box(t) || is_basic_shape(t))
}

/// `<repeat-style>`: `repeat-x | repeat-y | [repeat|space|round|no-repeat]{1,2}`.
/// `background-repeat` / `mask-repeat`: `repeat-x | repeat-y |
/// [ repeat | space | round | no-repeat ]{1,2}`.
fn is_repeat_style(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() || toks.len() > 2 {
        return false;
    }
    if toks.len() == 1 {
        return kw(
            toks[0],
            &[
                "repeat",
                "no-repeat",
                "space",
                "round",
                "repeat-x",
                "repeat-y",
            ],
        );
    }
    kw(toks[0], &["repeat", "no-repeat", "space", "round"])
        && kw(toks[1], &["repeat", "no-repeat", "space", "round"])
}

/// `border-image-repeat` / `-webkit-mask-box-image-repeat`:
/// `[ stretch | repeat | round | space ]{1,2}` — no `no-repeat`, no `repeat-x`.
fn is_border_image_repeat(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    !toks.is_empty()
        && toks.len() <= 2
        && toks
            .iter()
            .all(|t| kw(t, &["stretch", "repeat", "round", "space"]))
}

/// `<bg-size>`: `[ <length-percentage> | auto ]{1,2} | cover | contain`.
fn is_bg_size(v: &str) -> bool {
    if kw(v, &["cover", "contain"]) {
        return true;
    }
    let toks = split_top_level_ws(v);
    !toks.is_empty()
        && toks.len() <= 2
        && toks
            .iter()
            .all(|t| kw(t, &["auto"]) || is_length_percentage_strict(t))
}

/// `border-image-slice`: `[ <number> | <percentage> ]{1,4} && fill?`
/// (`fill` must be the final token).
fn is_border_image_slice(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() || toks.len() > 5 {
        return false;
    }
    let mut nums = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if kw(t, &["fill"]) {
            if i + 1 != toks.len() {
                return false;
            }
        } else if is_number(t) || is_percentage(t) {
            nums += 1;
        } else {
            return false;
        }
    }
    (1..=4).contains(&nums)
}

/// `border-image`: `<image> || <slice> [ / <width> ]? || <repeat>`.
/// `border-image`: `<source> [ <slice> ]? [ / <width> <outset> <repeat> ]*`.
/// Chrome 131 accepts the full
/// `url(a.png) 30 fill / 10px / 10px round` form, so every slash group after
/// the first mixes width, outset and repeat tokens.
fn is_border_image(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    let toks = split_top_level_ws(v);
    if toks.is_empty() {
        return false;
    }
    // Split on the `/` separators: source+slice | width+outset+repeat | …
    let mut groups: Vec<Vec<&str>> = vec![Vec::new()];
    for t in &toks {
        if *t == "/" {
            groups.push(Vec::new());
        } else {
            groups.last_mut().unwrap().push(*t);
        }
    }
    if groups.len() > 3 || groups.iter().any(|g| g.is_empty()) {
        return false;
    }
    let source_ok = |g: &[&str]| -> bool {
        !g.is_empty()
            && g.iter().all(|t| {
                is_image(t) || is_number(t) || is_percentage(t) || kw(t, &["fill", "auto"])
            })
    };
    let rest_ok = |g: &[&str]| -> bool {
        !g.is_empty()
            && g.iter().all(|t| {
                is_number(t)
                    || is_length(t)
                    || is_percentage(t)
                    || kw(t, &["auto", "stretch", "repeat", "round", "space"])
            })
    };
    source_ok(&groups[0]) && groups[1..].iter().all(|g| rest_ok(g))
}

/// `border-radius`: `[ <length-percentage> ]{1,4} [ / [ <length-percentage> ]{1,4} ]?`.
fn is_radius(v: &str) -> bool {
    let parts: Vec<&str> = split_top_level(v, '/').iter().map(|s| s.trim()).collect();
    if parts.is_empty() || parts.len() > 2 {
        return false;
    }
    parts.iter().all(|p| {
        let toks = split_top_level_ws(p);
        !toks.is_empty() && toks.len() <= 4 && toks.iter().all(|t| is_length_percentage_strict(t))
    })
}

/// `contain-intrinsic-*`: `[ auto? [ none | <length> ] ]` — a bare `auto`
/// is not a valid value on its own.
fn is_contain_intrinsic(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    if toks.is_empty() || toks.len() > 2 {
        return false;
    }
    let start = usize::from(kw(toks[0], &["auto"]));
    if start >= toks.len() {
        return false;
    }
    toks[start..]
        .iter()
        .all(|t| kw(t, &["none"]) || is_length(t))
}

/// `position-area` keyword set.
const POSITION_AREA_KW: &[&str] = &[
    "none",
    "top",
    "bottom",
    "left",
    "right",
    "center",
    "block-start",
    "block-end",
    "inline-start",
    "inline-end",
    "span-all",
    "span-top",
    "span-bottom",
    "span-left",
    "span-right",
    "span-block-start",
    "span-block-end",
    "span-inline-start",
    "span-inline-end",
    "span-center",
    "span-x-start",
    "span-x-end",
    "span-y-start",
    "span-y-end",
    "span-block",
    "span-inline",
    "span-x",
    "span-y",
    "x-start",
    "x-end",
    "y-start",
    "y-end",
    "self-x-start",
    "self-x-end",
    "self-y-start",
    "self-y-end",
    "block",
    "inline",
    "x",
    "y",
    "start",
    "end",
];

fn is_position_area(v: &str) -> bool {
    let toks = split_top_level_ws(v);
    !toks.is_empty() && toks.len() <= 3 && toks.iter().all(|t| kw(t, POSITION_AREA_KW))
}

/// `animation`: `[ <time> || <easing> || <iteration-count> || <direction>
/// || <fill-mode> || <play-state> || <name> ]#`.
fn is_animation(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    split_top_level(v, ',').iter().all(|item| {
        let toks = split_top_level_ws(item.trim());
        if toks.is_empty() {
            return false;
        }
        let mut times = 0usize;
        for t in &toks {
            if is_time(t) {
                times += 1;
            } else if is_easing(t)
                || is_number(t)
                || kw(
                    t,
                    &[
                        "infinite",
                        "normal",
                        "reverse",
                        "alternate",
                        "alternate-reverse",
                        "none",
                        "forwards",
                        "backwards",
                        "both",
                        "running",
                        "paused",
                    ],
                )
                || is_valid_ident(t)
            {
                // accepted component
            } else {
                return false;
            }
        }
        times <= 2
    })
}

/// `transition`: `[ none | <property> ] || <time> || <easing> || <time> ]#`.
fn is_transition(v: &str) -> bool {
    if kw(v, &["none"]) {
        return true;
    }
    split_top_level(v, ',').iter().all(|item| {
        let toks = split_top_level_ws(item.trim());
        if toks.is_empty() {
            return false;
        }
        let mut times = 0usize;
        for t in &toks {
            if is_time(t) {
                times += 1;
            } else if is_easing(t) || kw(t, &["all", "none"]) || is_valid_ident(t) {
                // accepted component
            } else {
                return false;
            }
        }
        times <= 2
    })
}

/// `font-family`: a comma list of `<family-name>` / `<generic-family>`.
fn is_family_list(v: &str) -> bool {
    split_top_level(v, ',')
        .iter()
        .all(|f| is_family_name(f.trim()))
}

/// `font-feature-settings`: `normal | [ <string> [on|off|<number>]? ]#`.
fn is_feature_settings(v: &str) -> bool {
    split_top_level(v, ',').iter().all(|item| {
        let toks = split_top_level_ws(item.trim());
        !toks.is_empty()
            && toks.len() <= 2
            && is_quoted_string(toks[0])
            && (toks.len() == 1 || is_number(toks[1]) || kw(toks[1], &["on", "off"]))
    })
}

/// `font-variation-settings`: `normal | [ <string> <number> ]#`.
fn is_variation_settings(v: &str) -> bool {
    split_top_level(v, ',').iter().all(|item| {
        let toks = split_top_level_ws(item.trim());
        toks.len() == 2 && is_quoted_string(toks[0]) && is_number(toks[1])
    })
}

/// Per-property value grammar (css-values + per-property specs) with
/// Chrome-131 parity: every arm mirrors what Chrome 131 accepts for
/// `CSS.supports(property, value)`. Keywords are ASCII case-insensitive.
fn value_matches_property(property: &str, value: &str) -> bool {
    if !value_is_syntactically_ok(value) {
        return false;
    }
    if is_global_keyword(value) {
        return true;
    }
    // `all` accepts only the CSS-wide keywords (already handled above).
    if property == "all" {
        return false;
    }
    match property {
        // ------------------------------------------------------------ <color>
        "color"
        | "background-color"
        | "border-top-color"
        | "border-right-color"
        | "border-bottom-color"
        | "border-left-color"
        | "border-block-start-color"
        | "border-block-end-color"
        | "border-inline-start-color"
        | "border-inline-end-color"
        | "outline-color"
        | "column-rule-color"
        | "text-decoration-color"
        | "text-emphasis-color"
        | "fill"
        | "stroke"
        | "flood-color"
        | "lighting-color"
        | "stop-color"
        | "-webkit-text-fill-color"
        | "-webkit-text-stroke-color"
        | "-webkit-tap-highlight-color"
        | "-webkit-text-emphasis-color"
        | "-webkit-column-rule-color" => is_color(value),
        "caret-color" | "accent-color" => kw(value, &["auto"]) || is_color(value),
        "scrollbar-color" => {
            kw(value, &["auto"]) || {
                let p = split_top_level_ws(value);
                p.len() == 2 && p.iter().all(|c| is_color(c))
            }
        }

        // ------------------------------------------------------------ display
        "display" => is_display(value),
        "position" => kw(
            value,
            &["static", "relative", "absolute", "fixed", "sticky"],
        ),
        "visibility" => kw(value, &["visible", "hidden", "collapse"]),
        "overflow" | "overflow-x" | "overflow-y" => kw(
            value,
            &["visible", "hidden", "scroll", "auto", "clip", "overlay"],
        ),
        "box-sizing" => kw(value, &["border-box", "content-box"]),
        "float" => kw(
            value,
            &["left", "right", "none", "inline-start", "inline-end"],
        ),
        "clear" => kw(
            value,
            &[
                "none",
                "left",
                "right",
                "both",
                "inline-start",
                "inline-end",
            ],
        ),
        "text-align" => kw(
            value,
            &[
                "left",
                "right",
                "center",
                "justify",
                "start",
                "end",
                "-webkit-center",
            ],
        ),
        "text-align-last" => kw(
            value,
            &["auto", "left", "right", "center", "justify", "start", "end"],
        ),
        "text-transform" => kw(
            value,
            &["none", "capitalize", "uppercase", "lowercase", "math-auto"],
        ),
        "white-space" => kw(
            value,
            &[
                "normal",
                "pre",
                "nowrap",
                "pre-wrap",
                "pre-line",
                "break-spaces",
                "collapse",
                "preserve",
                "preserve-breaks",
            ],
        ),
        "white-space-collapse" => kw(
            value,
            &["collapse", "preserve", "break-spaces", "preserve-breaks"],
        ),
        "font-style" => {
            kw(value, &["normal", "italic", "oblique"])
                || (strip_keyword(value, "oblique").is_some_and(|a| is_angle(a)))
        }
        "font-weight" => kw(value, &["normal", "bold", "bolder", "lighter"]) || is_number(value),
        "font-size" => kw(value, FONT_SIZE_KEYWORDS) || is_length_percentage_strict(value),
        "line-height" => {
            kw(value, &["normal"])
                || (is_number(value) && parse_number(value).is_some_and(|n| n >= 0.0))
                || is_length_percentage_strict(value)
        }
        "z-index" => kw(value, &["auto"]) || is_integer(value),
        "order" | "orphans" | "widows" => is_integer(value),
        "column-count" | "-webkit-column-count" => kw(value, &["auto"]) || is_integer(value),
        "flex-grow" => is_number(value),
        "flex-shrink" => is_number(value) && parse_number(value).is_some_and(|n| n >= 0.0),
        "opacity" => is_number(value),
        "flex-basis" => {
            kw(
                value,
                &[
                    "auto",
                    "content",
                    "min-content",
                    "max-content",
                    "fit-content",
                ],
            ) || is_length_percentage_strict(value)
        }
        "width" | "height" | "inline-size" | "block-size" => {
            kw(
                value,
                &["auto", "min-content", "max-content", "fit-content"],
            ) || is_length_percentage_strict(value)
                || is_anchor_size_fn(value)
        }
        "min-width" | "min-height" | "min-inline-size" | "min-block-size" => {
            kw(
                value,
                &["auto", "min-content", "max-content", "fit-content"],
            ) || is_length_percentage_strict(value)
        }
        "max-width" | "max-height" | "max-inline-size" | "max-block-size" => {
            kw(
                value,
                &["none", "min-content", "max-content", "fit-content"],
            ) || is_length_percentage_strict(value)
        }
        "margin-top"
        | "margin-right"
        | "margin-bottom"
        | "margin-left"
        | "margin-inline-start"
        | "margin-inline-end"
        | "margin-block-start"
        | "margin-block-end"
        | "margin"
        | "margin-block"
        | "margin-inline" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.len() <= 4
                && p.iter()
                    .all(|v| kw(v, &["auto"]) || is_length_percentage_strict(v))
        }
        "padding-top"
        | "padding-right"
        | "padding-bottom"
        | "padding-left"
        | "padding-inline-start"
        | "padding-inline-end"
        | "padding-block-start"
        | "padding-block-end"
        | "padding"
        | "padding-block"
        | "padding-inline" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 4 && p.iter().all(|v| is_length_percentage_strict(v))
        }
        "scroll-margin-top"
        | "scroll-margin-right"
        | "scroll-margin-bottom"
        | "scroll-margin-left"
        | "scroll-margin-block-start"
        | "scroll-margin-block-end"
        | "scroll-margin-inline-start"
        | "scroll-margin-inline-end"
        | "scroll-margin"
        | "scroll-margin-block"
        | "scroll-margin-inline" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.iter().all(|v| is_length(v))
        }
        "scroll-padding-top"
        | "scroll-padding-right"
        | "scroll-padding-bottom"
        | "scroll-padding-left"
        | "scroll-padding-block-start"
        | "scroll-padding-block-end"
        | "scroll-padding-inline-start"
        | "scroll-padding-inline-end"
        | "scroll-padding"
        | "scroll-padding-block"
        | "scroll-padding-inline" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.iter()
                    .all(|v| kw(v, &["auto"]) || is_length_percentage_strict(v))
        }
        "top" | "right" | "bottom" | "left" | "inset-inline-start" | "inset-inline-end"
        | "inset-block-start" | "inset-block-end" | "inset" | "inset-block" | "inset-inline" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.iter()
                    .all(|v| kw(v, &["auto"]) || is_length_percentage_strict(v) || is_anchor_fn(v))
        }
        "border-top-width"
        | "border-right-width"
        | "border-bottom-width"
        | "border-left-width"
        | "outline-width"
        | "column-rule-width"
        | "-webkit-text-stroke-width"
        | "-webkit-column-rule-width" => {
            kw(value, &["thin", "medium", "thick"]) || is_length(value)
        }
        "border-top-style"
        | "border-right-style"
        | "border-bottom-style"
        | "border-left-style"
        | "column-rule-style"
        | "-webkit-column-rule-style" => kw(value, LINE_STYLES),
        "outline-style" => kw(value, LINE_STYLES) || kw(value, &["auto"]),
        "text-decoration-style" => kw(value, &["solid", "double", "dotted", "dashed", "wavy"]),
        "text-decoration-line" => {
            kw(value, &["none"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter().all(|t| {
                        kw(
                            t,
                            &[
                                "underline",
                                "overline",
                                "line-through",
                                "blink",
                                "spelling-error",
                                "grammar-error",
                            ],
                        )
                    })
            }
        }
        "text-decoration-thickness" => {
            kw(value, &["auto", "from-font"]) || is_length_percentage_strict(value)
        }
        "text-decoration-skip-ink" => kw(value, &["auto", "none"]),
        "text-decoration" => is_text_decoration(value),
        "text-emphasis-position" => {
            let p = split_top_level_ws(value);
            match p.len() {
                1 => kw(p[0], &["over", "under"]),
                2 => kw(p[0], &["over", "under"]) && kw(p[1], &["left", "right"]),
                _ => false,
            }
        }
        "text-emphasis-style" => {
            kw(
                value,
                &[
                    "none",
                    "filled",
                    "open",
                    "dot",
                    "circle",
                    "double-circle",
                    "triangle",
                    "sesame",
                ],
            ) || is_quoted_string(value)
                || {
                    let p = split_top_level_ws(value);
                    p.len() == 2
                        && kw(p[0], &["filled", "open"])
                        && kw(
                            p[1],
                            &["dot", "circle", "double-circle", "triangle", "sesame"],
                        )
                }
        }
        "text-emphasis" | "-webkit-text-emphasis" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.iter().all(|t| {
                    kw(
                        t,
                        &[
                            "none",
                            "filled",
                            "open",
                            "dot",
                            "circle",
                            "double-circle",
                            "triangle",
                            "sesame",
                            "over",
                            "under",
                            "left",
                            "right",
                        ],
                    ) || is_quoted_string(t)
                        || is_color(t)
                })
        }
        "text-underline-position" => {
            // `auto | [ under | from-font ] || [ left | right ]` — at most one
            // of `left`/`right`, and `auto` cannot be combined.
            let p = split_top_level_ws(value);
            if p.is_empty() {
                return false;
            }
            let mut auto = false;
            let mut under = false;
            let mut side = 0usize;
            for t in &p {
                if kw(t, &["auto"]) {
                    if auto || p.len() > 1 {
                        return false;
                    }
                    auto = true;
                } else if kw(t, &["under", "from-font"]) {
                    if under {
                        return false;
                    }
                    under = true;
                } else if kw(t, &["left", "right"]) {
                    side += 1;
                } else {
                    return false;
                }
            }
            auto || under || side == 1
        }
        "text-underline-offset" => kw(value, &["auto"]) || is_length_percentage_strict(value),
        "text-shadow" => is_text_shadow_list(value),
        "box-shadow" => is_box_shadow_list(value),
        "text-indent" => is_length_percentage_strict(value),
        "text-overflow" => kw(value, &["clip", "ellipsis"]),
        "text-anchor" => kw(value, &["start", "middle", "end"]),
        "text-orientation" | "-webkit-text-orientation" => {
            kw(value, &["mixed", "upright", "sideways", "sideways-right"])
        }
        "text-rendering" => kw(
            value,
            &[
                "auto",
                "optimizeSpeed",
                "optimizeLegibility",
                "geometricPrecision",
            ],
        ),
        "text-size-adjust" | "-webkit-text-size-adjust" => {
            kw(value, &["auto", "none"]) || is_percentage(value)
        }
        "text-combine-upright" => kw(value, &["none", "all"]),
        "letter-spacing" | "word-spacing" => kw(value, &["normal"]) || is_length(value),
        "line-break" | "-webkit-line-break" => {
            kw(value, &["auto", "loose", "normal", "strict", "anywhere"])
        }
        "word-break" => kw(
            value,
            &[
                "normal",
                "break-all",
                "keep-all",
                "auto-phrase",
                "break-word",
            ],
        ),
        "overflow-wrap" | "word-wrap" => kw(value, &["normal", "break-word", "anywhere"]),
        "hyphens" => kw(value, &["none", "manual", "auto"]),
        "ruby-position" => kw(value, &["over", "under"]),
        "ruby-align" => kw(value, &["start", "center", "space-between", "space-around"]),
        "writing-mode" | "-webkit-writing-mode" => {
            kw(value, &["horizontal-tb", "vertical-rl", "vertical-lr"])
        }
        "direction" => kw(value, &["ltr", "rtl"]),
        "unicode-bidi" => kw(
            value,
            &[
                "normal",
                "embed",
                "isolate",
                "bidi-override",
                "isolate-override",
                "plaintext",
            ],
        ),
        "vertical-align" => {
            kw(
                value,
                &[
                    "baseline",
                    "sub",
                    "super",
                    "text-top",
                    "text-bottom",
                    "middle",
                    "top",
                    "bottom",
                ],
            ) || is_length_percentage_strict(value)
        }
        "list-style-type" => is_list_style_type(value),
        "list-style-position" => kw(value, &["inside", "outside"]),
        "list-style-image" => kw(value, &["none"]) || is_image(value),
        "list-style" => is_list_style(value),
        "cursor" => is_cursor(value),
        "pointer-events" => kw(
            value,
            &[
                "auto",
                "none",
                "all",
                "visiblePainted",
                "visibleFill",
                "visibleStroke",
                "visible",
                "painted",
                "fill",
                "stroke",
                "bounding-box",
            ],
        ),
        "content" => is_content(value),
        "quotes" => kw(value, &["none", "auto"]) || is_quoted_string_pairs(value),
        "counter-increment" | "counter-reset" | "counter-set" => is_counter_list(value),
        "resize" => kw(
            value,
            &["none", "both", "horizontal", "vertical", "block", "inline"],
        ),
        "user-select" | "-webkit-user-select" => kw(value, &["auto", "none", "text", "all"]),
        "touch-action" => {
            // `auto | none | [ pan-x | pan-y | pan-left | pan-right | pan-up |
            // pan-down | pinch-zoom ]# | manipulation`
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.iter().all(|t| {
                    kw(
                        t,
                        &[
                            "auto",
                            "none",
                            "pan-x",
                            "pan-y",
                            "pan-left",
                            "pan-right",
                            "pan-up",
                            "pan-down",
                            "manipulation",
                            "pinch-zoom",
                        ],
                    )
                })
        }
        "scroll-behavior" => kw(value, &["auto", "smooth"]),
        "overscroll-behavior"
        | "overscroll-behavior-x"
        | "overscroll-behavior-y"
        | "overscroll-behavior-inline"
        | "overscroll-behavior-block" => {
            // Two values = inline then block.
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 2 && p.iter().all(|t| kw(t, &["auto", "contain", "none"]))
        }
        "scroll-snap-type" => {
            let p = split_top_level_ws(value);
            match p.len() {
                1 => kw(p[0], &["none", "x", "y", "block", "inline", "both"]),
                2 => {
                    kw(p[0], &["x", "y", "block", "inline", "both"])
                        && kw(p[1], &["mandatory", "proximity"])
                }
                _ => false,
            }
        }
        "scroll-snap-align" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.iter().all(|t| kw(t, &["none", "start", "end", "center"]))
        }
        "scroll-snap-stop" => kw(value, &["normal", "always"]),
        "scrollbar-width" => kw(value, &["auto", "none", "thin"]),
        // `auto | stable | stable both-edges` (`both` is not a keyword).
        "scrollbar-gutter" => {
            let p = split_top_level_ws(value);
            match p.len() {
                1 => kw(p[0], &["auto", "stable"]),
                2 => kw(p[0], &["stable"]) && kw(p[1], &["both-edges"]),
                _ => false,
            }
        }
        "shape-image-threshold" => is_number(value),
        "shape-margin" | "-webkit-shape-margin" => is_length_percentage_strict(value),
        "shape-outside" | "-webkit-shape-outside" => is_shape_outside(value),
        "tab-size" => is_number(value) || is_length(value),
        "table-layout" => kw(value, &["auto", "fixed"]),
        "border-collapse" => kw(value, &["collapse", "separate"]),
        "empty-cells" => kw(value, &["show", "hide"]),
        "caption-side" => kw(value, &["top", "bottom"]),
        "image-rendering" => kw(value, &["auto", "pixelated", "-webkit-optimize-contrast"]),
        "image-orientation" => kw(value, &["from-image", "none"]),
        "isolation" => kw(value, &["auto", "isolate"]),
        "mix-blend-mode" => kw(value, BLEND_MODES),
        "object-fit" => kw(value, &["fill", "contain", "cover", "none", "scale-down"]),
        "object-position" => is_position(value),
        "paint-order" => {
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty() && p.iter().all(|t| kw(t, &["fill", "stroke", "markers"]))
            }
        }
        "clip" => {
            kw(value, &["auto"])
                || matches!(split_function(value), Some(("rect", args)) if !args.trim().is_empty())
        }
        "clip-path" => {
            kw(value, &["none"]) || is_basic_shape(value) || is_geometry_box(value) || is_url(value)
        }
        "mask-type" => kw(value, &["luminance", "alpha"]),
        "mask-mode" => kw(value, &["match-source", "alpha", "luminance"]),
        "mask-composite" => kw(value, &["add", "subtract", "intersect", "exclude"]),
        "-webkit-mask-composite" => kw(
            value,
            &[
                "source-over",
                "source-in",
                "source-out",
                "source-atop",
                "destination-over",
                "destination-in",
                "destination-out",
                "destination-atop",
                "xor",
            ],
        ),
        "mask-clip" => is_geometry_box(value) || kw(value, &["no-clip"]),
        "-webkit-mask-clip" => is_geometry_box(value) || kw(value, &["no-clip", "text"]),
        "mask-origin" => is_geometry_box(value),
        "mask-repeat" => is_repeat_style(value),
        "mask-position" => is_position(value),
        "mask-size" => is_bg_size(value),
        "mask-image" => kw(value, &["none"]) || is_image(value),
        "mask" | "-webkit-mask" => is_mask(value),
        "-webkit-mask-box-image" => is_legacy_mask_box_image(value),
        "-webkit-mask-box-image-source" => kw(value, &["none"]) || is_image(value),
        "-webkit-mask-box-image-slice" => is_border_image_slice(value),
        "-webkit-mask-box-image-width" => {
            kw(value, &["auto"]) || is_number(value) || is_length(value)
        }
        "-webkit-mask-box-image-outset" => is_number(value) || is_length(value),
        "-webkit-mask-box-image-repeat" => is_border_image_repeat(value),
        "border-image-source" => kw(value, &["none"]) || is_image(value),
        "border-image-slice" => is_border_image_slice(value),
        "border-image-width" => {
            // 1–4 values of `<length-percentage> | <number> | auto`.
            kw(value, &["auto"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.len() <= 4
                    && p.iter()
                        .all(|t| is_number(t) || is_length_percentage_strict(t))
            }
        }
        "border-image-outset" => {
            // 1–4 values of `<length> | <number>`.
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 4 && p.iter().all(|t| is_number(t) || is_length(t))
        }
        "border-image-repeat" => is_border_image_repeat(value),
        "border-image" | "-webkit-border-image" => is_border_image(value),
        "border-radius" => is_radius(value),
        "border-top-left-radius"
        | "border-top-right-radius"
        | "border-bottom-left-radius"
        | "border-bottom-right-radius"
        | "border-start-start-radius"
        | "border-start-end-radius"
        | "border-end-start-radius"
        | "border-end-end-radius" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 2 && p.iter().all(|v| is_length_percentage_strict(v))
        }
        "box-decoration-break" => kw(value, &["slice", "clone"]),
        "break-before" | "break-after" | "page-break-before" | "page-break-after" => kw(
            value,
            &[
                "auto",
                "avoid",
                "page",
                "left",
                "right",
                "recto",
                "verso",
                "column",
                "avoid-page",
                "avoid-column",
            ],
        ),
        // The legacy `-webkit-column-break-*` aliases additionally accept
        // `always` (their `page` synonym).
        "-webkit-column-break-before" | "-webkit-column-break-after" => kw(
            value,
            &[
                "auto",
                "avoid",
                "page",
                "always",
                "left",
                "right",
                "recto",
                "verso",
                "column",
                "avoid-page",
                "avoid-column",
            ],
        ),
        "break-inside" | "page-break-inside" | "-webkit-column-break-inside" => {
            kw(value, &["auto", "avoid", "avoid-page", "avoid-column"])
        }
        "contain" => {
            kw(value, &["none", "strict", "content"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter()
                        .all(|t| kw(t, &["size", "layout", "style", "paint"]))
            }
        }
        "contain-intrinsic-width"
        | "contain-intrinsic-height"
        | "contain-intrinsic-inline-size"
        | "contain-intrinsic-block-size"
        | "contain-intrinsic-size" => is_contain_intrinsic(value),
        "content-visibility" => kw(value, &["auto", "visible", "hidden"]),
        "container-type" => kw(value, &["normal", "size", "inline-size"]),
        "container-name" => {
            kw(value, &["none"]) || split_top_level_ws(value).iter().all(|t| is_valid_ident(t))
        }
        "container" => {
            kw(value, &["none", "normal"]) || {
                let p: Vec<&str> = split_top_level(value, '/')
                    .iter()
                    .map(|s| s.trim())
                    .collect();
                if p.len() > 2 || p.iter().any(|s| s.is_empty()) {
                    return false;
                }
                let name_ok = p[0] == "none" || is_valid_ident(p[0]);
                let type_ok = p.len() == 1 || kw(p[1], &["normal", "size", "inline-size"]);
                name_ok && type_ok
            }
        }
        "view-transition-name" => kw(value, &["none"]) || is_valid_ident(value),
        "view-transition-class" => {
            kw(value, &["none"]) || split_top_level_ws(value).iter().all(|t| is_valid_ident(t))
        }
        "anchor-name" => {
            kw(value, &["none"])
                || split_top_level(value, ',')
                    .iter()
                    .all(|n| n.trim().starts_with("--"))
        }
        "position-anchor" => kw(value, &["auto"]) || value.starts_with("--"),
        "position-area" => is_position_area(value),
        "position-try-fallbacks" => {
            kw(value, &["none"])
                || split_top_level(value, ',').iter().all(|a| {
                    let t = a.trim();
                    kw(
                        t,
                        &[
                            "top",
                            "bottom",
                            "left",
                            "right",
                            "block-start",
                            "block-end",
                            "inline-start",
                            "inline-end",
                            "center",
                            "span-all",
                            "flip-block",
                            "flip-inline",
                            "flip-start",
                            "flip-end",
                            "flip-x",
                            "flip-y",
                        ],
                    ) || t.starts_with("--")
                })
        }
        "field-sizing" => kw(value, &["content", "fixed"]),
        "interpolate-size" => kw(value, &["numeric-only", "allow-keywords"]),
        "initial-letter" => {
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                (p.len() == 1 || p.len() == 2)
                    && p.iter()
                        .all(|t| is_number(t) || kw(t, &["normal", "drop", "raise"]))
            }
        }
        "math-style" | "math-shift" => kw(value, &["normal", "compact"]),
        "math-depth" => kw(value, &["auto-add"]) || is_integer(value),
        "backdrop-filter" => is_filter_list(value) || is_url(value),
        "filter" => is_filter_list(value),
        "transform" => is_transform_list(value),
        "transform-origin" => {
            let p = split_top_level_ws(value);
            (1..=3).contains(&p.len()) && p.iter().all(|t| is_bg_position_component(t))
        }
        "transform-box" => is_geometry_box(value),
        "transform-style" => kw(value, &["flat", "preserve-3d"]),
        "perspective" => kw(value, &["none"]) || is_length(value),
        "perspective-origin" => {
            let p = split_top_level_ws(value);
            (1..=2).contains(&p.len()) && p.iter().all(|t| is_bg_position_component(t))
        }
        "backface-visibility" => kw(value, &["visible", "hidden"]),
        "will-change" => {
            kw(value, &["auto"])
                || split_top_level(value, ',')
                    .iter()
                    .all(|n| is_valid_ident(n.trim()))
        }
        "appearance" | "-webkit-appearance" => kw(
            value,
            &[
                "none",
                "auto",
                "textfield",
                "menulist-button",
                "checkbox",
                "radio",
                "button",
                "listbox",
                "meter",
                "progress-bar",
                "slider-horizontal",
                "searchfield",
            ],
        ),
        "color-scheme" => {
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                // `only` is a modifier on the first identifier, never a
                // standalone value: it must be followed by a scheme name.
                !p.is_empty()
                    && p.iter().enumerate().all(|(i, t)| {
                        if i == 0 {
                            kw(t, &["light", "dark", "only"]) || is_valid_ident(t)
                        } else {
                            kw(t, &["light", "dark"]) || is_valid_ident(t)
                        }
                    })
                    && !(kw(p[0], &["only"]) && p.len() == 1)
            }
        }
        "animation" => is_animation(value),
        "animation-name" => {
            kw(value, &["none"])
                || split_top_level(value, ',')
                    .iter()
                    .all(|n| is_valid_ident(n.trim()))
        }
        "animation-duration" => {
            split_top_level(value, ',')
                .iter()
                .all(|t| is_time(t.trim()))
                || kw(value, &["auto"])
        }
        "animation-delay" => split_top_level(value, ',')
            .iter()
            .all(|t| is_time(t.trim())),
        "animation-timing-function" => split_top_level(value, ',')
            .iter()
            .all(|t| is_easing(t.trim())),
        "animation-iteration-count" => kw(value, &["infinite"]) || is_number(value),
        "animation-direction" => kw(
            value,
            &["normal", "reverse", "alternate", "alternate-reverse"],
        ),
        "animation-fill-mode" => kw(value, &["none", "forwards", "backwards", "both"]),
        "animation-play-state" => kw(value, &["running", "paused"]),
        "transition" => is_transition(value),
        "transition-property" => {
            kw(value, &["none", "all"])
                || split_top_level(value, ',')
                    .iter()
                    .all(|n| is_valid_ident(n.trim()))
        }
        "transition-duration" | "transition-delay" => split_top_level(value, ',')
            .iter()
            .all(|t| is_time(t.trim())),
        "transition-timing-function" => split_top_level(value, ',')
            .iter()
            .all(|t| is_easing(t.trim())),
        "flex" => is_flex_shorthand(value),
        "flex-direction" => kw(value, &["row", "row-reverse", "column", "column-reverse"]),
        "flex-wrap" => kw(value, &["nowrap", "wrap", "wrap-reverse"]),
        "flex-flow" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.len() <= 2
                && p.iter().all(|t| {
                    kw(
                        t,
                        &[
                            "row",
                            "row-reverse",
                            "column",
                            "column-reverse",
                            "nowrap",
                            "wrap",
                            "wrap-reverse",
                        ],
                    )
                })
        }
        "gap" | "row-gap" | "column-gap" | "grid-gap" | "grid-row-gap" | "grid-column-gap"
        | "-webkit-column-gap" => {
            // KYVELIX-W133A: the grid / alignment grammar lives in one typed
            // parser (`grid.rs`); the string scanners below are only reached
            // for the `-webkit-` alias the grid module does not model.
            if property != "-webkit-column-gap" {
                if let Some(ok) = grid::grid_property_matches(property, value) {
                    return ok;
                }
            }
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty() && p.len() <= 2 && p.iter().all(|t| is_length_percentage_strict(t))
            }
        }
        "grid-template-columns" | "grid-template-rows" => {
            grid::grid_property_matches(property, value).unwrap_or(false)
        }
        "grid-template-areas" => grid::grid_property_matches(property, value).unwrap_or(false),
        "grid-template" => grid::grid_property_matches(property, value).unwrap_or(false),
        "grid" => grid::grid_property_matches(property, value).unwrap_or(false),
        "grid-auto-columns" | "grid-auto-rows" => {
            grid::grid_property_matches(property, value).unwrap_or(false)
        }
        "grid-auto-flow" => grid::grid_property_matches(property, value).unwrap_or(false),
        "grid-area" => grid::grid_property_matches(property, value).unwrap_or(false),
        "grid-row" | "grid-column" | "grid-row-start" | "grid-row-end" | "grid-column-start"
        | "grid-column-end" => grid::grid_property_matches(property, value).unwrap_or(false),
        "align-content" | "justify-content" | "place-content" => {
            grid::grid_property_matches(property, value).unwrap_or(false)
        }
        "align-items" | "justify-items" | "place-items" => {
            grid::grid_property_matches(property, value).unwrap_or(false)
        }
        "align-self" | "justify-self" | "place-self" => {
            grid::grid_property_matches(property, value).unwrap_or(false)
        }
        "aspect-ratio" => is_ratio(value),
        "offset-path" => {
            kw(value, &["none"])
                || is_url(value)
                || matches!(split_function(value), Some((name, args)) if !args.trim().is_empty()
                    && matches!(name.to_ascii_lowercase().as_str(), "ray" | "path"))
        }
        "offset-distance" => is_length_percentage_strict(value),
        "offset-anchor" => kw(value, &["auto"]) || is_position(value),
        "offset-position" => kw(value, &["normal", "auto"]) || is_position(value),
        "offset-rotate" => {
            kw(value, &["auto", "reverse"]) || is_angle(value) || {
                let p = split_top_level_ws(value);
                p.len() == 2 && kw(p[0], &["auto", "reverse"]) && is_angle(p[1])
            }
        }
        "rotate" => {
            kw(value, &["none"])
                || is_angle(value)
                || {
                    let p = split_top_level_ws(value);
                    p.len() == 2 && kw(p[0], &["x", "y", "z"]) && is_angle(p[1])
                }
                || {
                    let p = split_top_level_ws(value);
                    p.len() == 4 && p[..3].iter().all(|t| is_number(t)) && is_angle(p[3])
                }
        }
        "scale" => {
            kw(value, &["none"]) || {
                let p = split_top_level_ws(value);
                (1..=3).contains(&p.len()) && p.iter().all(|t| is_number(t))
            }
        }
        "translate" => {
            kw(value, &["none"]) || {
                let p = split_top_level_ws(value);
                (1..=3).contains(&p.len()) && p.iter().all(|t| is_length_percentage_strict(t))
            }
        }
        "font-family" => is_family_list(value),
        "font-feature-settings" | "-webkit-font-feature-settings" => {
            kw(value, &["normal"]) || is_feature_settings(value)
        }
        "font-kerning" => kw(value, &["auto", "normal", "none"]),
        "font-optical-sizing" => kw(value, &["auto", "none"]),
        "font-size-adjust" => {
            kw(value, &["none", "from-font"]) || is_number(value) || {
                let p = split_top_level_ws(value);
                p.len() == 2
                    && kw(
                        p[0],
                        &[
                            "ex-height",
                            "cap-height",
                            "ch-width",
                            "ic-width",
                            "ic-height",
                        ],
                    )
                    && is_number(p[1])
            }
        }
        "font-stretch" => {
            kw(
                value,
                &[
                    "normal",
                    "ultra-condensed",
                    "extra-condensed",
                    "condensed",
                    "semi-condensed",
                    "semi-expanded",
                    "expanded",
                    "extra-expanded",
                    "ultra-expanded",
                ],
            ) || is_percentage(value)
        }
        "font-variant-caps" => kw(
            value,
            &[
                "normal",
                "small-caps",
                "all-small-caps",
                "petite-caps",
                "all-petite-caps",
                "unicase",
                "titling-caps",
            ],
        ),
        "font-variant-numeric" => {
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter().all(|t| {
                        kw(
                            t,
                            &[
                                "lining-nums",
                                "oldstyle-nums",
                                "proportional-nums",
                                "tabular-nums",
                                "diagonal-fractions",
                                "stacked-fractions",
                                "ordinal",
                                "slashed-zero",
                            ],
                        )
                    })
            }
        }
        "font-variant-ligatures" => {
            kw(value, &["normal", "none"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter().all(|t| {
                        kw(
                            t,
                            &[
                                "common-ligatures",
                                "no-common-ligatures",
                                "discretionary-ligatures",
                                "no-discretionary-ligatures",
                                "historical-ligatures",
                                "no-historical-ligatures",
                                "contextual",
                                "no-contextual",
                            ],
                        )
                    })
            }
        }
        "font-variant-east-asian" => {
            kw(value, &["normal"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter().all(|t| {
                        kw(
                            t,
                            &[
                                "jis78",
                                "jis83",
                                "jis90",
                                "jis04",
                                "simplified",
                                "traditional",
                                "full-width",
                                "proportional-width",
                                "ruby",
                            ],
                        )
                    })
            }
        }
        "font-variation-settings" => kw(value, &["normal"]) || is_variation_settings(value),
        "font-variant-alternates" => kw(value, &["normal", "historical-forms"]),
        "font-variant-position" => kw(value, &["normal", "sub", "super"]),
        "font-variant" => kw(
            value,
            &[
                "normal",
                "none",
                "small-caps",
                "common-ligatures",
                "historical-forms",
            ],
        ),
        "font" => is_font_shorthand(value),
        "background" => is_background(value),
        "background-attachment" => {
            let p = split_top_level(value, ',');
            !p.is_empty() && p.iter().all(|t| is_bg_attachment(t.trim()))
        }
        "background-blend-mode" => {
            let p = split_top_level(value, ',');
            !p.is_empty() && p.iter().all(|t| kw(t.trim(), BLEND_MODES))
        }
        "background-clip" | "-webkit-background-clip" => {
            let p = split_top_level(value, ',');
            !p.is_empty()
                && p.iter()
                    .all(|t| is_bg_box(t.trim()) || kw(t.trim(), &["text", "border-area"]))
        }
        "background-image" => {
            let p = split_top_level(value, ',');
            !p.is_empty()
                && p.iter()
                    .all(|t| kw(t.trim(), &["none"]) || is_image(t.trim()))
        }
        "background-origin" | "-webkit-background-origin" => {
            let p = split_top_level(value, ',');
            !p.is_empty() && p.iter().all(|t| is_bg_box(t.trim()))
        }
        "background-position" | "background-position-x" | "background-position-y" => {
            is_position(value)
        }
        "background-repeat" => is_repeat_style(value),
        "background-size" | "-webkit-background-size" => is_bg_size(value),
        "border"
        | "border-top"
        | "border-right"
        | "border-bottom"
        | "border-left"
        | "border-block"
        | "border-block-start"
        | "border-block-end"
        | "border-inline"
        | "border-inline-start"
        | "border-inline-end"
        | "column-rule"
        | "-webkit-column-rule"
        | "-webkit-text-stroke" => is_line_shorthand(value),
        // `outline` additionally accepts `auto` for `<outline-line-style>`.
        "outline" => {
            kw(value, &["auto"])
                || is_line_shorthand(value)
                || split_top_level_ws(value).iter().all(|t| {
                    kw(t, &["auto", "thin", "medium", "thick"])
                        || is_length(t)
                        || kw(t, LINE_STYLES)
                        || is_color(t)
                })
        }
        "border-width" => {
            let p = split_top_level_ws(value);
            !p.is_empty()
                && p.len() <= 4
                && p.iter()
                    .all(|t| kw(t, &["thin", "medium", "thick"]) || is_length(t))
        }
        "border-style" | "border-block-style" | "border-inline-style" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 4 && p.iter().all(|t| kw(t, LINE_STYLES))
        }
        "border-color" | "border-block-color" | "border-inline-color" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 4 && p.iter().all(|t| is_color(t))
        }
        "column-span" | "-webkit-column-span" => kw(value, &["none", "all"]),
        "column-fill" => kw(value, &["auto", "balance"]),
        "column-width" | "-webkit-column-width" => kw(value, &["auto"]) || is_length(value),
        "columns" | "-webkit-columns" => {
            kw(value, &["auto"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.len() <= 2
                    && p.iter()
                        .all(|t| kw(t, &["auto"]) || is_integer(t) || is_length(t))
            }
        }
        "-webkit-line-clamp" => kw(value, &["none"]) || is_integer(value),
        "-webkit-box-orient" => kw(
            value,
            &["horizontal", "vertical", "inline-axis", "block-axis"],
        ),
        "-webkit-box-direction" => kw(value, &["normal", "reverse"]),
        "-webkit-box-align" => kw(value, &["start", "center", "end", "stretch", "baseline"]),
        "-webkit-box-flex" => is_number(value),
        "-webkit-box-pack" => kw(value, &["start", "center", "end", "justify"]),
        "-webkit-box-ordinal-group" => is_integer(value),
        "-webkit-text-security" => kw(value, &["none", "disc", "circle", "square"]),
        "-webkit-rtl-ordering" => kw(value, &["logical", "visual"]),
        "-webkit-font-smoothing" => kw(
            value,
            &["auto", "none", "antialiased", "subpixel-antialiased"],
        ),
        "-webkit-locale" => kw(value, &["auto"]) || is_quoted_string(value),
        "-webkit-hyphenate-character" => kw(value, &["auto"]) || is_quoted_string(value),
        "-webkit-user-drag" => kw(value, &["none", "element", "auto"]),
        "-webkit-user-modify" => kw(
            value,
            &["read-only", "read-write", "write-only", "plaintext-only"],
        ),
        "-webkit-app-region" => kw(value, &["drag", "no-drag"]),
        "-webkit-text-decorations-in-effect" => {
            kw(value, &["none"]) || {
                let p = split_top_level_ws(value);
                !p.is_empty()
                    && p.iter()
                        .all(|t| kw(t, &["underline", "overline", "line-through"]))
            }
        }
        "-webkit-print-color-adjust" => kw(value, &["economy", "exact"]),
        // `zoom`: `normal | <number> | <percentage>` (non-negative; `reset` and
        // `<length>` are rejected by Chrome 131).
        "zoom" => {
            kw(value, &["normal"])
                || parse_number(value).is_some_and(|n| n >= 0.0)
                || is_percentage(value)
        }
        // `border-spacing`: one or two `<length>`s — no `auto`, `<number>`
        // or `<percentage>`.
        "border-spacing" => {
            let p = split_top_level_ws(value);
            !p.is_empty() && p.len() <= 2 && p.iter().all(|t| is_length(t))
        }
        "-webkit-logical-height" | "-webkit-logical-width" => {
            kw(value, &["auto"]) || is_length_percentage_strict(value)
        }
        "-webkit-perspective-origin-x"
        | "-webkit-perspective-origin-y"
        | "-webkit-transform-origin-x"
        | "-webkit-transform-origin-y" => is_length_percentage_strict(value),
        // Chrome 131 leaves `-webkit-perspective-origin-z` unregistered, so it
        // rejects every value.
        "-webkit-perspective-origin-z" => false,
        "-webkit-transform-origin-z" => is_length(value),
        "-webkit-mask-image" => kw(value, &["none"]) || is_image(value),
        "-webkit-mask-origin" => is_geometry_box(value),
        "-webkit-mask-repeat" => is_repeat_style(value),
        "-webkit-text-emphasis-position" => {
            let p = split_top_level_ws(value);
            match p.len() {
                1 => kw(p[0], &["over", "under"]),
                2 => kw(p[0], &["over", "under"]) && kw(p[1], &["left", "right"]),
                _ => false,
            }
        }
        "-webkit-text-emphasis-style" => {
            kw(
                value,
                &[
                    "none",
                    "filled",
                    "open",
                    "dot",
                    "circle",
                    "double-circle",
                    "triangle",
                    "sesame",
                ],
            ) || is_quoted_string(value)
                || {
                    let p = split_top_level_ws(value);
                    p.len() == 2
                        && kw(p[0], &["filled", "open"])
                        && kw(
                            p[1],
                            &["dot", "circle", "double-circle", "triangle", "sesame"],
                        )
                }
        }
        "page" => kw(value, &["auto"]) || is_valid_ident(value),
        "marker-start" | "marker-end" => kw(value, &["none"]) || is_image(value),
        "overflow-anchor" => kw(value, &["auto", "none"]),
        "forced-color-adjust" => kw(value, &["auto", "none", "preserve-parent-color"]),
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// Chrome-verified CSS system colors (css-color-4 §System Colors)
// ---------------------------------------------------------------------------

/// CSS system colors with their resolved sRGB values as Chrome 131 reports them
/// on Linux (light scheme, no forced colors). `AccentColor`/`AccentColorText`
/// resolve to fully transparent; `Highlight` is 80% opaque.
///
/// Reference: `w94a_chrome_syscolor2.js` (Chrome 131 headless,
/// `getComputedStyle(el).backgroundColor` for every system color).
pub const SYSTEM_COLORS: &[(&str, (u8, u8, u8, u8))] = &[
    ("canvas", (255, 255, 255, 255)),
    ("canvastext", (0, 0, 0, 255)),
    ("linktext", (0, 0, 238, 255)),
    ("visitedtext", (0, 0, 238, 255)),
    ("activetext", (0, 0, 238, 255)),
    ("buttonface", (239, 239, 239, 255)),
    ("buttontext", (0, 0, 0, 255)),
    ("buttonborder", (0, 0, 0, 255)),
    ("field", (255, 255, 255, 255)),
    ("fieldtext", (0, 0, 0, 255)),
    ("highlight", (0, 65, 198, 204)),
    ("highlighttext", (255, 255, 255, 255)),
    ("selecteditem", (25, 103, 210, 255)),
    ("selecteditemtext", (255, 255, 255, 255)),
    ("mark", (255, 255, 0, 255)),
    ("marktext", (0, 0, 0, 255)),
    ("graytext", (128, 128, 128, 255)),
    ("accentcolor", (0, 0, 0, 0)),
    ("accentcolortext", (0, 0, 0, 0)),
    ("activeborder", (0, 0, 0, 255)),
    ("activecaption", (0, 0, 0, 255)),
    ("appworkspace", (255, 255, 255, 255)),
    ("background", (255, 255, 255, 255)),
    ("buttonhighlight", (239, 239, 239, 255)),
    ("buttonshadow", (239, 239, 239, 255)),
    ("captiontext", (0, 0, 0, 255)),
    ("inactiveborder", (0, 0, 0, 255)),
    ("inactivecaption", (255, 255, 255, 255)),
    ("inactivecaptiontext", (128, 128, 128, 255)),
    ("infobackground", (255, 255, 255, 255)),
    ("infotext", (0, 0, 0, 255)),
    ("menu", (255, 255, 255, 255)),
    ("menutext", (0, 0, 0, 255)),
    ("scrollbar", (255, 255, 255, 255)),
    ("threeddarkshadow", (0, 0, 0, 255)),
    ("threedface", (239, 239, 239, 255)),
    ("threedhighlight", (0, 0, 0, 255)),
    ("threedlightshadow", (0, 0, 0, 255)),
    ("threedshadow", (0, 0, 0, 255)),
    ("window", (255, 255, 255, 255)),
    ("windowframe", (0, 0, 0, 255)),
    ("windowtext", (0, 0, 0, 255)),
];

/// Resolve a CSS system color name (ASCII case-insensitive) to its sRGB
/// components plus alpha, exactly as Chrome's `getComputedStyle` reports them.
pub fn system_color_rgb(name: &str) -> Option<(u8, u8, u8, u8)> {
    let lower = name.to_ascii_lowercase();
    SYSTEM_COLORS
        .iter()
        .find(|(n, _)| *n == lower)
        .map(|(_, c)| *c)
}

// ---------------------------------------------------------------------------
// <color> grammar (css-color-4/5) — Chrome 131 parity
// ---------------------------------------------------------------------------

/// Predefined color spaces accepted by `color()` and `color-mix()`.
const COLOR_SPACES: &[&str] = &[
    "srgb",
    "srgb-linear",
    "display-p3",
    "a98-rgb",
    "prophoto-rgb",
    "rec2020",
    "xyz",
    "xyz-d50",
    "xyz-d65",
];

/// Component kinds for the modern (whitespace-separated) color functions.
#[derive(Clone, Copy)]
enum ColorComp {
    /// `<number> | <percentage> | none`
    NumPct,
    /// `<number> | <angle> | none`
    Hue,
}

impl ColorComp {
    fn accepts(self, p: &str) -> bool {
        match self {
            ColorComp::NumPct => p == "none" || is_number(p) || is_percentage(p),
            ColorComp::Hue => p == "none" || is_number(p) || is_angle(p),
        }
    }
}

fn is_hue(p: &str) -> bool {
    p == "none" || is_number(p) || is_angle(p)
}

/// `<alpha-value>`: `<number> | <percentage> | none`.
fn is_alpha(v: &str) -> bool {
    v == "none" || is_number(v) || is_percentage(v)
}

/// Split `a b c / d` at a top-level `/` into (`a b c`, `Some("d")`).
fn split_alpha(args: &str) -> Option<(&str, Option<&str>)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, c) in args.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '\\' => escaped = true,
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => {
                let body = args[..i].trim();
                let alpha = args[i + 1..].trim();
                if body.is_empty() || alpha.is_empty() {
                    return None;
                }
                return Some((body, Some(alpha)));
            }
            _ => {}
        }
    }
    let body = args.trim();
    if body.is_empty() {
        return None;
    }
    Some((body, None))
}

/// True when `s` starts with the identifier `kw` followed by whitespace.
fn strip_keyword<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let t = s.trim_start();
    let tail = t.get(kw.len()..)?;
    if !t[..kw.len()].eq_ignore_ascii_case(kw) {
        return None;
    }
    let rest = tail.trim_start();
    if rest.len() == tail.len() {
        return None; // `kw` was not followed by whitespace
    }
    Some(rest)
}

/// `<color>` as Chrome 131 accepts it: named colors, hex colors, system
/// colors, the legacy and modern `rgb()`/`hsl()` forms (never mixed),
/// `hwb()`/`lab()`/`lch()`/`oklab()`/`oklch()` in modern syntax only,
/// `color()` with a predefined colorspace, `color-mix()` with a colorspace,
/// `light-dark()` with exactly two colors, and relative-color syntax.
fn is_color(v: &str) -> bool {
    if is_global_keyword(v)
        || v.eq_ignore_ascii_case("currentcolor")
        || v.eq_ignore_ascii_case("transparent")
        || system_color_rgb(v).is_some()
    {
        return true;
    }
    if let Some(hex) = v.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some((name, args)) = split_function(v) {
        return is_color_function(name, args);
    }
    NAMED_COLORS.split(' ').any(|c| c == v.to_ascii_lowercase())
}

fn is_color_function(name: &str, args: &str) -> bool {
    let fname = name.to_ascii_lowercase();
    let args = args.trim();
    if args.is_empty() {
        return false;
    }
    // Substitution functions accept any argument list.
    if matches!(fname.as_str(), "var" | "env" | "attr") {
        return true;
    }
    // Relative color syntax: `rgb(from <color> r g b)`.
    if let Some(rest) = strip_keyword(args, "from") {
        return is_relative_color(rest);
    }
    match fname.as_str() {
        "rgb" | "rgba" => is_rgb_or_hsl(args, true),
        "hsl" | "hsla" => is_rgb_or_hsl(args, false),
        "hwb" => is_modern_color_fn(
            args,
            &[ColorComp::Hue, ColorComp::NumPct, ColorComp::NumPct],
        ),
        "lab" | "oklab" => is_modern_color_fn(
            args,
            &[ColorComp::NumPct, ColorComp::NumPct, ColorComp::NumPct],
        ),
        "lch" | "oklch" => is_modern_color_fn(
            args,
            &[ColorComp::NumPct, ColorComp::NumPct, ColorComp::Hue],
        ),
        "color" => is_color_fn(args),
        "color-mix" => is_color_mix(args),
        "light-dark" => {
            let parts = split_top_level(args, ',');
            parts.len() == 2 && parts.iter().all(|p| is_color(p.trim()))
        }
        _ => false,
    }
}

/// `rgb()`/`hsl()` in either the legacy comma form or the modern
/// whitespace form. Number and percentage components are never mixed inside
/// one function, and `hsl()` saturation/lightness are percentages only.
fn is_rgb_or_hsl(args: &str, rgb: bool) -> bool {
    let Some((body, alpha)) = split_alpha(args) else {
        return false;
    };
    let comma = body.contains(',');
    let parts: Vec<&str> = if comma {
        split_top_level(body, ',')
            .iter()
            .map(|s| s.trim())
            .collect()
    } else {
        split_top_level_ws(body)
    };
    // Legacy comma syntax carries alpha as a 4th comma-separated argument
    // (`rgba(1, 2, 3, 0.5)`); the modern form uses ` / `.
    let (parts, comma_alpha) = if comma && parts.len() == 4 {
        (&parts[..3], Some(parts[3]))
    } else {
        (&parts[..], None)
    };
    if parts.len() != 3 {
        return false;
    }
    let ok = if rgb {
        let mut nums = 0usize;
        let mut pcts = 0usize;
        for p in parts {
            let num = *p == "none" || is_number(p);
            let pct = *p == "none" || is_percentage(p);
            if !num && !pct {
                return false;
            }
            nums += num as usize;
            pcts += pct as usize;
        }
        nums == 3 || pcts == 3
    } else {
        is_hue(parts[0]) && parts[1..].iter().all(|p| *p == "none" || is_percentage(p))
    };
    if !ok {
        return false;
    }
    match (alpha, comma_alpha) {
        (Some(a), None) => is_alpha(a),
        (None, Some(a)) => is_alpha(a),
        (None, None) => true,
        // `rgb(1 2 3 / 50%, 0.5)` — both forms at once is invalid.
        (Some(_), Some(_)) => false,
    }
}

/// Modern color functions: whitespace-separated components with an optional
/// `/ <alpha>` and no legacy comma form.
fn is_modern_color_fn(args: &str, kinds: &[ColorComp]) -> bool {
    let Some((body, alpha)) = split_alpha(args) else {
        return false;
    };
    if body.contains(',') {
        return false;
    }
    let parts = split_top_level_ws(body);
    parts.len() == kinds.len()
        && parts.iter().zip(kinds).all(|(p, k)| k.accepts(p))
        && alpha.map_or(true, is_alpha)
}

/// `color( <colorspace> <component>+ [ / <alpha> ]? )`.
fn is_color_fn(args: &str) -> bool {
    let Some((body, alpha)) = split_alpha(args) else {
        return false;
    };
    if body.contains(',') {
        return false;
    }
    let parts = split_top_level_ws(body);
    if !(2..=5).contains(&parts.len()) {
        return false;
    }
    if !COLOR_SPACES.contains(&parts[0].to_ascii_lowercase().as_str()) {
        return false;
    }
    parts[1..]
        .iter()
        .all(|p| *p == "none" || is_number(p) || is_percentage(p))
        && alpha.map_or(true, is_alpha)
}

/// `color-mix( in <colorspace> [ longer | shorter ]? hue? , <color>
/// [<percentage>] , <color> [<percentage>] )` — the colorspace is required.
fn is_color_mix(args: &str) -> bool {
    let parts: Vec<&str> = split_top_level(args, ',')
        .iter()
        .map(|s| s.trim())
        .collect();
    if parts.len() < 3 {
        return false;
    }
    let Some(rest) = strip_keyword(parts[0], "in") else {
        return false;
    };
    let mut toks: Vec<&str> = split_top_level_ws(rest);
    if toks.is_empty() || !COLOR_SPACES.contains(&toks[0].to_ascii_lowercase().as_str()) {
        return false;
    }
    toks.drain(..1);
    if let Some(h) = toks.first() {
        if !matches!(h.to_ascii_lowercase().as_str(), "longer" | "shorter") {
            return false;
        }
        toks.drain(..1);
    }
    if !toks.is_empty() {
        return false;
    }
    let colors = &parts[1..];
    if colors.len() < 2 {
        return false;
    }
    colors.iter().all(|c| {
        let toks = split_top_level_ws(c);
        match toks.len() {
            1 => is_color(toks[0]),
            2 => is_color(toks[0]) && is_percentage(toks[1]),
            _ => false,
        }
    })
}

/// `<origin-color> <channel-keyword>+ [ / <alpha> ]` after the `from` keyword.
fn is_relative_color(rest: &str) -> bool {
    let Some((body, alpha)) = split_alpha(rest) else {
        return false;
    };
    let toks = split_top_level_ws(body);
    if toks.len() < 2 || !is_color(toks[0]) {
        return false;
    }
    let channels_ok = toks[1..]
        .iter()
        .all(|t| is_valid_ident(t) || is_number(t) || is_percentage(t));
    // The alpha channel may be named `alpha`.
    let alpha_ok = alpha.map_or(true, |a| is_alpha(a) || a.eq_ignore_ascii_case("alpha"));
    channels_ok && alpha_ok
}

/// Split `name(args)` into (`name`, `args`).
fn split_function(v: &str) -> Option<(&str, &str)> {
    let open = v.find('(')?;
    if !v.ends_with(')') {
        return None;
    }
    let name = &v[..open];
    if !is_valid_ident(name) {
        return None;
    }
    Some((name, &v[open + 1..v.len() - 1]))
}

fn is_var(v: &str) -> bool {
    matches!(split_function(v), Some(("var", args)) if !args.trim().is_empty())
}

fn is_math_function(v: &str) -> bool {
    matches!(
        split_function(v),
        Some((name, args)) if !args.trim().is_empty() && matches!(
            name.to_ascii_lowercase().as_str(),
            "calc" | "min" | "max" | "clamp" | "round" | "mod" | "rem" | "abs" | "sign"
        )
    )
}

/// Split on whitespace runs at paren/bracket depth 0 (outside strings), so
/// `min(100px, 50%)` stays one component value.
fn split_top_level_ws(v: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0usize;
    for (i, c) in v.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if let Some(q) = quote {
            if c == '\\' {
                escaped = true;
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '"' | '\'' => quote = Some(c),
            '\\' => escaped = true,
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && depth == 0 => {
                if start < i {
                    out.push(&v[start..i]);
                }
                start = i + c.len_utf8();
            }
            _ => {}
        }
    }
    if start < v.len() {
        out.push(&v[start..]);
    }
    out
}

fn is_length(v: &str) -> bool {
    const UNITS: &[&str] = &[
        "px", "em", "rem", "ex", "ch", "cap", "ic", "lh", "rlh", "vw", "vh", "vi", "vb", "vmin",
        "vmax", "svw", "svh", "lvw", "lvh", "dvw", "dvh", "cm", "mm", "q", "in", "pt", "pc", "cqw",
        "cqh", "cqi", "cqb", "cqmin", "cqmax",
    ];
    if v == "0" {
        return true;
    }
    let Some(unit_start) =
        v.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+' || c == '-'))
    else {
        return false;
    };
    let (num, unit) = v.split_at(unit_start);
    is_number(num) && UNITS.contains(&unit.to_ascii_lowercase().as_str())
}

fn is_angle(v: &str) -> bool {
    const UNITS: &[&str] = &["deg", "grad", "rad", "turn"];
    let Some(unit_start) =
        v.find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '+' || c == '-'))
    else {
        return false;
    };
    let (num, unit) = v.split_at(unit_start);
    is_number(num) && UNITS.contains(&unit.to_ascii_lowercase().as_str())
}

fn is_percentage(v: &str) -> bool {
    v.strip_suffix('%').is_some_and(is_number)
}

fn is_number(v: &str) -> bool {
    let mut chars = v.chars().peekable();
    if matches!(chars.peek(), Some('+') | Some('-')) {
        chars.next();
    }
    let mut digits = 0usize;
    while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
        chars.next();
        digits += 1;
    }
    if chars.peek() == Some(&'.') {
        chars.next();
        while matches!(chars.peek(), Some(c) if c.is_ascii_digit()) {
            chars.next();
            digits += 1;
        }
    }
    digits > 0 && chars.next().is_none()
}

fn is_integer(v: &str) -> bool {
    let body = v.strip_prefix(['+', '-']).unwrap_or(v);
    !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
}

// ---------------------------------------------------------------------------
// Stylesheet parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StyleRule {
    pub selectors: Vec<Selector>,
    pub declarations: Vec<Declaration>,
    /// Source order across all sheets (cascade tiebreak).
    pub order: usize,
    /// KYVELIX-W768A: the `@container` condition this rule is gated on (a
    /// top-level `@container` block). `None` for ordinary rules — the cascade
    /// then does one null-pointer check per candidate. Evaluation happens
    /// per element during the cascade, against real layout geometry in
    /// full-compat mode or the persona stub in extraction mode.
    pub container: Option<Box<ContainerCond>>,
}

impl StyleRule {
    /// Serialized selector list (`", "`-joined) — the CSSOM `selectorText`
    /// of the corresponding CSSStyleRule. KYVELIX-W88C.
    pub fn selector_text(&self) -> String {
        serialize_selector_list(&self.selectors)
    }
}

/// Alias matching the task/API spelling `Stylesheet::is_materialized()`.
pub type Stylesheet = StyleSheet;

/// Deferred raw-source shell used by [`StyleMode::Lazy`] (KYVELIX-W411A).
///
/// Holds the unparsed CSS text; the first real query builds the rules once
/// and caches them. `cache` is a `OnceLock` so `compute_document_styles`
/// (which takes `&[StyleSheet]`) can materialize through a shared reference
/// without cloning or re-tokenizing on every query.
#[derive(Debug)]
struct DeferredSheet {
    /// Raw CSS source, released as soon as the rules are built so a
    /// materialized lazy sheet does not retain both source and rules.
    source: parking_lot::Mutex<Option<Box<str>>>,
    base_order: usize,
    cache: OnceLock<Vec<StyleRule>>,
}

#[derive(Debug, Default)]
pub struct StyleSheet {
    pub rules: Vec<StyleRule>,
    deferred: Option<DeferredSheet>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("CSS parse error: {0}")]
    Css(String),
}

impl StyleSheet {
    /// Parse CSS text into a stylesheet. Unknown/invalid rules are skipped
    /// (CSS error recovery), never fatal.
    ///
    /// In scraping mode (`KYVELIX_SCRAPE_LAZY_CSS=1`) this returns a deferred
    /// shell; call [`StyleSheet::rules`] / [`StyleSheet::ensure_materialized`]
    /// or run the cascade to build the rules.
    pub fn parse(input: &str) -> Result<Self, ParseError> {
        Ok(Self::parse_with_order(input, 0).0)
    }

    /// Parse under an explicit [`StyleMode`] (env-free API for tests/callers).
    pub fn parse_with_mode(input: &str, mode: StyleMode) -> Result<Self, ParseError> {
        Ok(Self::parse_with_order_mode(input, 0, mode).0)
    }

    /// Parse, tagging rules with source order starting at `base`. Returns the
    /// sheet and the next order value so multiple sheets keep global order.
    ///
    /// In lazy mode the sheet is a deferred shell and the returned next-order
    /// value is `base` (the rule count is unknown until materialization);
    /// multi-sheet callers keep the sheets in document order and
    /// [`compute_document_styles`] flattens them in sheet/rule order, which is
    /// equivalent to the eager global-order cursor.
    pub fn parse_with_order(input: &str, base: usize) -> (Self, usize) {
        Self::parse_with_order_mode(input, base, StyleMode::from_env())
    }

    /// Parse with an explicit [`StyleMode`].
    pub fn parse_with_order_mode(
        input: &str,
        base: usize,
        mode: StyleMode,
    ) -> (Self, usize) {
        if mode.is_lazy() {
            if input.trim().is_empty() {
                return (
                    Self {
                        rules: Vec::new(),
                        deferred: None,
                    },
                    base,
                );
            }
            scrape::note_deferred_created();
            let sheet = Self {
                rules: Vec::new(),
                deferred: Some(DeferredSheet {
                    source: parking_lot::Mutex::new(Some(input.into())),
                    base_order: base,
                    cache: OnceLock::new(),
                }),
            };
            return (sheet, base);
        }
        scrape::note_eager_parse();
        let (rules, next) = parse_rules(input, base);
        (
            Self {
                rules,
                deferred: None,
            },
            next,
        )
    }

    /// Build a deferred shell from an owned source string (zero-copy for
    /// callers that already own the CSS text, e.g. cdp `<style>` text).
    pub fn parse_deferred(source: String, base: usize) -> Self {
        if source.trim().is_empty() {
            return Self {
                rules: Vec::new(),
                deferred: None,
            };
        }
        scrape::note_deferred_created();
        Self {
            rules: Vec::new(),
            deferred: Some(DeferredSheet {
                source: parking_lot::Mutex::new(Some(source.into_boxed_str())),
                base_order: base,
                cache: OnceLock::new(),
            }),
        }
    }

    /// Whether the rules are available (always true for eager sheets).
    /// A deferred shell is unmaterialized until its first real query.
    pub fn is_materialized(&self) -> bool {
        match &self.deferred {
            None => true,
            Some(d) => d.cache.get().is_some(),
        }
    }

    /// True while this sheet is a lazy shell (materialized or not), false for
    /// eager sheets and for shells promoted by [`ensure_materialized`].
    pub fn is_deferred(&self) -> bool {
        self.deferred.is_some()
    }

    /// Raw source length retained by a deferred shell (None once the source
    /// was released after materialization, or for an eager sheet).
    pub fn deferred_source_len(&self) -> Option<usize> {
        self.deferred
            .as_ref()
            .and_then(|d| d.source.lock().as_ref().map(|s| s.len()))
    }

    /// Real CSS query: materialize a deferred shell (tokenize/build rules
    /// once, cached) and return the rules. Eager sheets return `self.rules`.
    pub fn rules(&self) -> &[StyleRule] {
        if self.deferred.is_none() {
            return &self.rules;
        }
        let d = self.deferred.as_ref().unwrap();
        let parsed = d.cache.get_or_init(|| {
            let source = d.source.lock().take();
            let rules = match source {
                Some(src) => parse_rules(&src, d.base_order).0,
                None => Vec::new(),
            };
            scrape::note_materialized();
            rules
        });
        &parsed[..]
    }

    /// Non-triggering rule peek for hidden-visibility/geometry helpers that
    /// do not need CSS: returns `&[]` for an unmaterialized deferred shell
    /// (never tokenizes), otherwise the materialized/eager rules.
    pub fn rules_if_materialized(&self) -> &[StyleRule] {
        match &self.deferred {
            None => &self.rules,
            Some(d) => match d.cache.get() {
                Some(rules) => &rules[..],
                None => &[],
            },
        }
    }

    /// Promote a deferred shell's rules into the public `rules` field
    /// (materializing from source if needed). Returns true if this call
    /// tokenized/built the rules; false if the sheet was eager or already
    /// materialized.
    pub fn ensure_materialized(&mut self) -> bool {
        let Some(d) = self.deferred.take() else {
            return false;
        };
        match d.cache.into_inner() {
            Some(rules) => {
                self.rules = rules;
                false
            }
            None => {
                let source = d.source.lock().take();
                let rules = match source {
                    Some(src) => parse_rules(&src, d.base_order).0,
                    None => Vec::new(),
                };
                scrape::note_materialized();
                self.rules = rules;
                true
            }
        }
    }

    /// Count of rules currently available without triggering materialization.
    pub fn rule_count_if_materialized(&self) -> usize {
        self.rules_if_materialized().len()
    }

}

/// Eager rule parser (the pre-W411A `parse_with_order` body).
/// Convert an inline `SmallVec` into a `Vec` with exact capacity (one
/// allocation of `len` elements, or none when empty).
fn exact_vec<T, const N: usize>(sv: SmallVec<[T; N]>) -> Vec<T> {
    let mut v = Vec::with_capacity(sv.len());
    v.extend(sv);
    v
}

fn parse_rules(input: &str, base: usize) -> (Vec<StyleRule>, usize) {
        // KYVELIX-W437A: pre-size from input length (avg rule ≈ 200 B) and
        // move parsed selectors into `StyleRule` without cloning them.
        let mut rules = Vec::with_capacity(input.len() / 192 + 8);
        let mut order = base;
        let mut rest = input;

        while let Some(open) = rest.find('{') {
            let prelude = rest[..open].trim();
            rest = &rest[open + 1..];

            if prelude.starts_with('@') {
                // Find the matching close brace of the at-rule block (string-
                // and nesting-aware), then handle it. KYVELIX-W765A: a top-level
                // `@container` group rule is evaluated against the deterministic
                // stub geometry and its inner style rules are flattened into the
                // cascade; every other at-rule is skipped (unchanged).
                let b = rest.as_bytes();
                let n = b.len();
                let mut depth = 1usize;
                let mut i = 0usize;
                let mut end = None;
                while i < n {
                    while i < n && !BRACE_SPECIAL[b[i] as usize] {
                        i += 1;
                    }
                    if i >= n {
                        break;
                    }
                    match b[i] {
                        b'"' | b'\'' => {
                            let q = b[i];
                            i += 1;
                            while i < n {
                                let c = b[i];
                                if c == b'\\' {
                                    i += 2;
                                } else {
                                    i += 1;
                                    if c == q {
                                        break;
                                    }
                                }
                            }
                        }
                        b'{' => {
                            depth += 1;
                            i += 1;
                        }
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                end = Some(i);
                                break;
                            }
                            i += 1;
                        }
                        _ => i += 1,
                    }
                }
                let Some(end) = end else { break };
                let at_body = &rest[..end];
                rest = &rest[end + 1..];
                // KYVELIX-W765A: top-level `@container` group rules are
                // evaluated against the stub container proxy and flattened;
                // every other top-level at-rule (including `@media`, which the
                // visibility scan handles separately) stays skipped exactly as
                // before, so existing behaviour is unchanged.
                let (name, cond) = split_at_rule_name(prelude);
                // KYVELIX-W765A/W768A: a top-level `@container` block's rules
                // are flattened into the cascade with the condition attached
                // (`StyleRule::container`), so they are evaluated **per
                // element** — against real layout geometry in full-compat
                // mode, against the persona stub in extraction mode. A
                // malformed/empty prelude drops the block (as before). Every
                // other top-level at-rule (including `@media`, which the
                // visibility scan handles separately) stays skipped.
                if name.eq_ignore_ascii_case("container") {
                    if let Some(cc) = ContainerCond::parse(cond) {
                        let (inner, next) = parse_rules(at_body, order);
                        rules.extend(inner.into_iter().map(|mut r| {
                            r.container = Some(match r.container.take() {
                                Some(inner) => Box::new(inner.wrap_outer(cc.clone())),
                                None => Box::new(cc.clone()),
                            });
                            r
                        }));
                        order = next;
                    }
                }
                continue;
            }

            // Find the matching close brace — KYVELIX-W84A: nesting-aware
            // (a nested rule's '}' must not end the outer body). W437A: one
            // byte-level pass also detects a nested rule's top-level '{'.
            let Some((close, top_brace)) = scan_rule_body(rest) else {
                break;
            };
            let body = &rest[..close];
            rest = &rest[close + 1..];

            if prelude.is_empty() {
                continue;
            }
            let mut selectors: SmallVec<[Selector; 2]> = SmallVec::new();
            for part in prelude.split(',') {
                if let Ok(sel) = parse_selector(part) {
                    selectors.push(sel);
                }
            }
            // KYVELIX-W84A: a top-level `&` rule is invalid (no parent) → dropped.
            if selectors
                .iter()
                .any(|s| s.parts.iter().any(|(_, c)| c.parent))
            {
                continue;
            }
            if selectors.is_empty() {
                continue;
            }
            let selectors = exact_vec(selectors);
            parse_style_body(body, selectors, top_brace.is_some(), &mut rules, &mut order);
        }
        // KYVELIX-W473A: release the input-length-based over-reserve (1 MB
        // fixture: cap 5863 vs len 4751 = 62 KB unused StyleRule slots).
        rules.shrink_to_fit();
        (rules, order)
}

static BRACE_SPECIAL: [bool; 256] = special_table(b"\"'{}");
static RULE_SPECIAL: [bool; 256] = special_table(b"\"'()[]{}");

/// One-pass byte scan of a rule body starting just after its opening '{':
/// returns `(index_of_matching_close_brace, first_nested_top_brace)`.
/// Brace matching counts braces outside strings (W84A behavior); the nested
/// brace is only reported at paren/bracket depth 0 outside strings.
fn scan_rule_body(s: &str) -> Option<(usize, Option<usize>)> {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 1usize;
    let mut paren = 0usize;
    let mut top_brace = None;
    let mut i = 0usize;
    while i < n {
        // Skip runs of ordinary bytes in one tight table-lookup loop.
        while i < n && !RULE_SPECIAL[b[i] as usize] {
            i += 1;
        }
        if i >= n {
            break;
        }
        match b[i] {
            b'"' | b'\'' => {
                let q = b[i];
                i += 1;
                while i < n {
                    let c = b[i];
                    if c == b'\\' {
                        i += 2;
                    } else {
                        i += 1;
                        if c == q {
                            break;
                        }
                    }
                }
            }
            b'(' | b'[' => {
                paren += 1;
                i += 1;
            }
            b')' | b']' => {
                paren = paren.saturating_sub(1);
                i += 1;
            }
            b'{' => {
                if paren == 0 && top_brace.is_none() {
                    top_brace = Some(i);
                }
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, top_brace));
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Index of the '}' matching an opening '{' just before `s` (string-aware).
/// KYVELIX-W84A; byte-level since W437A.
fn find_matching_brace(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 1usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Index of the first '{' at paren/bracket depth 0 outside strings.
/// KYVELIX-W84A; byte-level since W437A.
fn find_top_brace(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b'{' if depth == 0 => return Some(i),
            _ => i += 1,
        }
    }
    None
}

/// Index just past the last top-level ';' (paren/bracket depth 0, outside
/// strings). KYVELIX-W84A; byte-level since W437A.
fn last_top_semi(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let n = b.len();
    let mut depth = 0usize;
    let mut quote = 0u8;
    let mut last = None;
    let mut i = 0usize;
    while i < n {
        let c = b[i];
        if quote != 0 {
            if c == b'\\' {
                i += 2;
                continue;
            }
            if c == quote {
                quote = 0;
            }
            i += 1;
            continue;
        }
        match c {
            b'"' | b'\'' => {
                quote = c;
                i += 1;
            }
            b'(' | b'[' => {
                depth += 1;
                i += 1;
            }
            b')' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            b';' if depth == 0 => {
                last = Some(i + 1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    last
}

/// KYVELIX-W765A: scan a style-rule body, appending its own declarations (in
/// source order) to `decl_text` and its nested style rules to `nested`.
///
/// `@media`/`@container` blocks are evaluated against the stub geometry: a
/// matching block's body is scanned *in place* (its declarations join
/// `decl_text` at the block's position, preserving cascade order, and its
/// nested rules join `nested`), a non-matching/unsupported block is dropped.
/// Every other at-rule block (`@supports`, `@font-face`, …) is skipped.
fn collect_style_body<'a>(
    body: &'a str,
    decl_text: &mut String,
    nested: &mut Vec<(&'a str, &'a str)>,
) {
    let mut rest = body;
    loop {
        match find_top_brace(rest) {
            None => {
                decl_text.push_str(rest);
                break;
            }
            Some(b) => {
                let head = &rest[..b];
                let (decl_part, prelude) = match last_top_semi(head) {
                    Some(s) => (&head[..s], head[s..].trim()),
                    None => ("", head.trim()),
                };
                decl_text.push_str(decl_part);
                let after = &rest[b + 1..];
                let Some(close) = find_matching_brace(after) else {
                    break; // unterminated nested block: drop the rest
                };
                let block = &after[..close];
                rest = &after[close + 1..];
                if prelude.starts_with('@') {
                    let (name, cond) = split_at_rule_name(prelude);
                    if (name.eq_ignore_ascii_case("media")
                        || name.eq_ignore_ascii_case("container"))
                        && at_rule_applies(name, cond)
                    {
                        collect_style_body(block, decl_text, nested);
                        // Terminate the block's trailing declaration so it
                        // cannot merge with a declaration that follows the
                        // at-rule in the parent body.
                        decl_text.push(';');
                    }
                    // other at-rules: skipped
                } else if !prelude.is_empty() {
                    nested.push((prelude, block));
                }
            }
        }
    }
}

/// KYVELIX-W84A (css-nesting): parse a style-rule body — its own declarations
/// plus any nested rules. The rule for `selectors` is pushed first (source
/// order), then each nested style rule is desugared against `selectors`
/// (a parent list distributes) and flattened recursively. KYVELIX-W765A:
/// nested `@media`/`@container` group rules are evaluated against the stub
/// geometry; a matching block's declarations are hoisted into this rule and
/// its nested rules desugar against the same parent (a non-matching block is
/// dropped), so `&`-nesting inside a conditional works.
fn parse_style_body(
    body: &str,
    selectors: Vec<Selector>,
    has_nested: bool,
    out: &mut Vec<StyleRule>,
    order: &mut usize,
) {
    // KYVELIX-W299A: fast path — a body with no nested rule (the overwhelming
    // majority) parses in place instead of being copied into a `decl_text`
    // buffer first. A '{' at depth 0 outside a string can only open a nested
    // rule: declaration values keep theirs inside strings or `(...)`.
    // KYVELIX-W437A: `selectors` is moved into the rule (no per-rule clone).
    if !has_nested {
        let declarations = parse_declarations(body);
        out.push(StyleRule {
            selectors,
            declarations,
            order: *order,
            container: None,
        });
        *order += 1;
        return;
    }
    let mut decl_text = String::new();
    let mut nested: Vec<(&str, &str)> = Vec::new();
    collect_style_body(body, &mut decl_text, &mut nested);
    let declarations = parse_declarations(&decl_text);
    // Desugar nested selectors before moving `selectors` into the parent rule
    // (still no clone of the parent selector list).
    let mut nested_rules: Vec<(Vec<Selector>, &str)> = Vec::new();
    for (prelude, block) in nested {
        if prelude.is_empty() || prelude.starts_with('@') {
            // collect_style_body already evaluated/skipped at-rules; this is
            // just a defensive guard.
            continue;
        }
        let mut nested_sels: SmallVec<[Selector; 2]> = SmallVec::new();
        for part in prelude.split(',') {
            if let Ok(sel) = parse_selector_nested(part) {
                nested_sels.push(sel);
            }
        }
        let mut desugared: Vec<Selector> =
            Vec::with_capacity(selectors.len() * nested_sels.len());
        for p in &selectors {
            for n in &nested_sels {
                desugared.push(desugar_nested(p, n));
            }
        }
        if !desugared.is_empty() {
            nested_rules.push((desugared, block));
        }
    }
    out.push(StyleRule {
        selectors,
        declarations,
        order: *order,
        container: None,
    });
    *order += 1;
    for (desugared, block) in nested_rules {
        let nested_has = find_top_brace(block).is_some();
        parse_style_body(block, desugared, nested_has, out, order);
    }
}

// ---------------------------------------------------------------------------
// Cascade + computed style
// ---------------------------------------------------------------------------

/// Resolved computed style for one node.
///
/// Values live in a direct-index table keyed by an interned property slot
/// (see [`prop_intern`]); `order` records insertion order so [`iter`] reports
/// both spellings of a resolved logical declaration in the order they were
/// set. `get` scans `order` (only the ~7 declared props per element, pointer
/// comparisons on `&str` literals — no allocation, no hash, no lock); `set`
/// writes the direct-index table in O(1) — no linear scan, no per-property
/// clone.
///
/// All property names passed to [`get`]/[`set`] are `&str` literals (every
/// call site in `layout` and `cdp` passes a literal or a `prop_names`
/// constant), so interning is sound and the values are owned (`String`)
/// because the declaration strings they are copied from are temporaries that
/// do not outlive the cascade.
#[derive(Debug, Default, Clone)]
pub struct ComputedStyle {
    /// Declared properties in insertion order. One allocation per element
    /// (grown on demand), values inline when short — see [`StyleEntry`] and
    /// [`ValueStr`]. The previous shape (a slot-indexed `Vec<Option<String>>`
    /// sized to the highest slot *plus* an `order` vector) allocated ~1.3 KB
    /// and 4 heap blocks for an element declaring only `display`.
    entries: Vec<StyleEntry>,
    /// KYVELIX-W585A: fallback storage for author properties whose names
    /// could not be interned because the process-global arena reached
    /// `prop_intern::MAX_INTERNED`. `None` (one null pointer) on the normal
    /// path; allocated only on overflow, so no property is silently dropped
    /// while the global interner stays bounded.
    overflow: Option<Box<Vec<(Box<str>, ValueStr)>>>,
    /// KYVELIX-W756A: the user-agent-origin declarations for this element
    /// (lowest cascade priority). Kept out of `entries` so the declared-only
    /// `get()` that layout consumes is byte-identical to the pre-W756A
    /// behaviour; `iter()` — the `getComputedStyle` serialization view —
    /// yields them after the declared entries. `None` for the common
    /// `div`/`span` case (no UA rule), so the struct only grows one pointer.
    ua: Option<Box<[(&'static str, ValueStr)]>>,
}

/// One declared property. `name` is its leaked static spelling (so `get`
/// compares `&str` with no interner lock), and `value` the computed string
/// (inline for the common short value). KYVELIX-W473A: the dense `slot` u16
/// was dropped — it only padded the entry from 40 to 48 bytes; `set` compares
/// the interned `&'static str` name directly (same equality, no slot needed).
#[derive(Debug, Clone)]
struct StyleEntry {
    name: &'static str,
    value: ValueStr,
}

/// KYVELIX-W441A: compact value string. CSS declaration values are
/// overwhelmingly short (`block`, `0`, `#f6f6ef`, `14px`, a color), so values
/// up to 22 bytes live inline in the entry: copying one into a `ComputedStyle`
/// then costs a memcpy, not a heap allocation. Longer values (font stacks,
/// urls, shadows) fall back to one `Box<str>`, exactly as before.
#[derive(Debug, Clone)]
enum ValueStr {
    Inline { len: u8, buf: [u8; 22] },
    Heap(Box<str>),
}

impl ValueStr {
    const INLINE_CAP: usize = 22;

    fn new(value: &str) -> Self {
        if value.len() <= Self::INLINE_CAP {
            let mut buf = [0u8; Self::INLINE_CAP];
            buf[..value.len()].copy_from_slice(value.as_bytes());
            ValueStr::Inline {
                len: value.len() as u8,
                buf,
            }
        } else {
            ValueStr::Heap(value.into())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            ValueStr::Inline { len, buf } => {
                // INVARIANT: `buf[..len]` was copied from a `&str`.
                debug_assert!(std::str::from_utf8(&buf[..*len as usize]).is_ok());
                unsafe { std::str::from_utf8_unchecked(&buf[..*len as usize]) }
            }
            ValueStr::Heap(b) => b,
        }
    }

    /// Overwrite in place, reusing the inline buffer (the cascade's overwrite
    /// path — a later winner for the same property).
    fn assign(&mut self, value: &str) {
        if let ValueStr::Inline { len, buf } = self {
            if value.len() <= Self::INLINE_CAP {
                buf[..value.len()].copy_from_slice(value.as_bytes());
                *len = value.len() as u8;
                return;
            }
        }
        *self = ValueStr::new(value);
    }
}

impl ComputedStyle {
    /// Empty style (usable in `static` contexts).
    pub const fn empty() -> Self {
        Self {
            entries: Vec::new(),
            overflow: None,
            ua: None,
        }
    }

    pub fn get(&self, property: &str) -> Option<&str> {
        // Scan only the declared entries (~7 per element) — an equality test
        // on leaked `&'static str`s, no allocation, no lock.
        for e in &self.entries {
            if e.name == property {
                return Some(e.value.as_str());
            }
        }
        if let Some(overflow) = &self.overflow {
            for (name, value) in overflow.iter() {
                if name.as_ref() == property {
                    return Some(value.as_str());
                }
            }
        }
        None
    }

    /// Every computed property as `(name, value)` pairs, in insertion order.
    ///
    /// KYVELIX-W196A: a logical declaration resolved to its physical
    /// counterpart (see [`crate::logical`]) appears here under **both**
    /// spellings, the way Chrome's `getComputedStyle` reports them.
    ///
    /// KYVELIX-W756A: the user-agent origin layer is yielded last (see
    /// [`crate::ua`]) — it is the `getComputedStyle` serialization view, so
    /// the UA defaults Chrome reports (`body` margin `8px`, heading sizes,
    /// list/table/form defaults, link colours) appear here. The declared-only
    /// [`get`](Self::get) accessor used by layout deliberately does not.
    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        let normal = self.entries.iter().map(|e| (e.name, e.value.as_str()));
        let fallback = self
            .overflow
            .iter()
            .flat_map(|v| v.iter().map(|(n, val)| (n.as_ref(), val.as_str())));
        let ua = self
            .ua
            .iter()
            .flat_map(|v| v.iter().map(|(n, val)| (*n, val.as_str())));
        normal.chain(fallback).chain(ua)
    }

    pub fn display(&self) -> &str {
        self.get("display").unwrap_or("inline")
    }

    /// Set (or overwrite) a property from borrowed key/value — the cascade's
    /// hot path, which resolves every winner straight out of the rule it came
    /// from.
    ///
    /// KYVELIX-W299A: takes `&str` on both sides; the owned-`String` signature
    /// forced every caller to allocate a key and a value up front.
    ///
    /// KYVELIX-W313A: the property name is interned to a dense slot, so the
    /// "already set" probe compares `u16`s instead of names.
    ///
    /// KYVELIX-W441A: values live inline in the entry when short (see
    /// [`ValueStr`]) — the `display` default and most declarations no longer
    /// allocate. The entry vector reuses the overwritten value's storage.
    fn set(&mut self, property: &str, value: &str) {
        if let Some(e) = self.entries.iter_mut().find(|e| e.name == property) {
            e.value.assign(value);
            return;
        }
        if let Some(overflow) = &mut self.overflow {
            if let Some((_, v)) = overflow.iter_mut().find(|(n, _)| n.as_ref() == property) {
                v.assign(value);
                return;
            }
        }
        // KYVELIX-W585A: the interner is bounded; names past MAX_INTERNED are
        // kept in per-style fallback storage instead of being silently
        // dropped (and the diagnostic counter records the overflow).
        let Some(slot) = prop_intern::slot_of(property) else {
            prop_intern::note_fallback_entry();
            let overflow = self.overflow.get_or_insert_with(|| Box::new(Vec::new()));
            overflow.push((property.into(), ValueStr::new(value)));
            return;
        };
        self.entries.push(StyleEntry {
            name: prop_intern::name_of(slot),
            value: ValueStr::new(value),
        });
    }
}

/// KYVELIX-W756A: the user-agent `display` baseline is now a full Chrome-131
/// table (see [`ua::default_display`]); it is applied as the cascade baseline
/// because it is the one UA property layout must keep seeing. The old helper
/// is retained as a thin wrapper for the cascade call site.
fn ua_default_display(node: &dom::node::Node) -> &'static str {
    ua::default_display(node)
}

/// KYVELIX-W756A: does the author cascade already cover `prop`?
///
/// A UA declaration is the lowest origin, so it is dropped when the author
/// declared the property directly, or through a shorthand that covers it
/// (the cascade stores shorthands verbatim, so `margin: 0` does not create a
/// `margin-top` entry). The shorthand checks are intentionally conservative:
/// they only ever drop a UA value, never resurrect one, so the failure mode is
/// "the author's own serialization is missing one UA default", not "a UA value
/// overrides the author".
fn declared_covers(style: &ComputedStyle, prop: &str) -> bool {
    let has = |name: &str| {
        style.entries.iter().any(|e| e.name == name)
            || style
                .overflow
                .as_ref()
                .is_some_and(|o| o.iter().any(|(n, _)| n.as_ref() == name))
    };
    if has(prop) {
        return true;
    }
    let any = |names: &[&str]| names.iter().any(|n| has(*n));
    if prop.starts_with("margin") {
        return any(&["margin", "margin-block", "margin-inline"]);
    }
    if prop.starts_with("padding") {
        return any(&["padding", "padding-block", "padding-inline"]);
    }
    if prop.starts_with("border-") {
        return any(&[
            "border",
            "border-width",
            "border-style",
            "border-color",
            "border-top",
            "border-right",
            "border-bottom",
            "border-left",
            "border-block",
            "border-inline",
            "border-block-start",
            "border-block-end",
            "border-inline-start",
            "border-inline-end",
        ]);
    }
    match prop {
        "font-size" | "font-weight" | "font-style" | "font-family" => any(&["font"]),
        "background-color" => any(&["background"]),
        "text-decoration-line" => any(&["text-decoration"]),
        "list-style-type" => any(&["list-style"]),
        _ => false,
    }
}

/// Winning declaration candidate in the cascade.
///
/// KYVELIX-W299A: `value` borrows from the declaration it came from — a rule's
/// declaration list (borrowed for the whole walk) or the element's own inline
/// declarations (a local that outlives the winner set). The cascade used to
/// clone every considered declaration's value into a `HashMap<String, _>`
/// entry; borrowing removes both the clone and the hashed `String` key.
#[derive(Clone, Copy)]
struct Candidate<'a> {
    value: &'a str,
    important: bool,
    inline: bool,
    specificity: Specificity,
    order: usize,
}

impl Candidate<'_> {
    fn rank(&self) -> (bool, bool, Specificity, usize) {
        (self.important, self.inline, self.specificity, self.order)
    }

    fn beats(&self, other: &Self) -> bool {
        self.rank() >= other.rank()
    }
}

/// The per-element winner set: property name → winning candidate.
///
/// KYVELIX-W299A: a cascade considers at most a few dozen properties per
/// element, so a flat smallvec with a linear probe beats the
/// `HashMap<String, Candidate>` the walk used to build per element — one
/// allocation instead of a hash map plus a `String` key per considered
/// property, and a deterministic (insertion) order, which is also the order
/// [`ComputedStyle::iter`] documents.
type Winners<'a> = SmallVec<[(&'a str, Candidate<'a>); 16]>;

/// Record `cand` for `property` unless an equal-or-better candidate already
/// won it (css-cascade-4 §5: later origin/importance/specificity/order wins).
fn consider<'a>(winners: &mut Winners<'a>, property: &'a str, cand: Candidate<'a>) {
    if let Some(slot) = winners.iter_mut().find(|(k, _)| *k == property) {
        if cand.beats(&slot.1) {
            slot.1 = cand;
        }
    } else {
        winners.push((property, cand));
    }
}

/// Necessary condition a selector's *subject* compound (the rightmost one)
/// places on the element it can match.
enum Subject<'a> {
    Tag(&'a str),
    Id(&'a str),
    Class(&'a str),
    /// The subject constrains nothing this index can key on, but it does
    /// require an attribute to exist (KYVELIX-W441A).
    Attr(&'a str),
    /// The subject compound can never match an element (`::before`, a
    /// leftover nesting `&`) — the rule is not indexed at all.
    Never,
    /// Constrains nothing this index can key on (`*`, `:first-child`,
    /// `:not(…)`, …).
    Any,
}

/// The subject compound of `sel` — a selector matches only elements that
/// compound matches, so its tag/id/class (or, failing those, an attribute it
/// requires) is a necessary condition.
fn subject_key(sel: &Selector) -> Subject<'_> {
    let Some((_, subject)) = sel.parts.last() else {
        return Subject::Any;
    };
    if subject.pseudo_element.is_some() || subject.parent {
        // `Compound::matches` rejects both outright; the rule cannot match an
        // element, so it never needs to be tested (W441A: ~480 such selectors
        // in a bootstrap sheet, each otherwise tested against every element).
        return Subject::Never;
    }
    if let Some(tag) = &subject.tag {
        Subject::Tag(tag)
    } else if let Some(id) = &subject.id {
        Subject::Id(id)
    } else if let Some(class) = subject.classes.first() {
        Subject::Class(class)
    } else if let Some(attr) = subject.attrs.first() {
        // An attribute selector needs the attribute to be present. Bucket on
        // the (parser-lowercased) name; a hand-built non-lowercase name keeps
        // the unconstrained bucket so case-insensitive lookup still applies.
        if attr.name.bytes().all(|b| !b.is_ascii_uppercase()) {
            Subject::Attr(&attr.name)
        } else {
            Subject::Any
        }
    } else {
        Subject::Any
    }
}

/// KYVELIX-W299A: subject-keyed rule index.
///
/// The cascade used to run every rule's selectors against every element —
/// O(elements × rules) `Selector::matches` calls (≈47k on the W299A fixture,
/// >95% of which fail on the subject compound alone: a `.card-7` rule tested
/// against a `<p>`). A rule can only match an element that satisfies its
/// subject compound, so rules are bucketed by a necessary condition of that
/// compound (its tag, else its id, else one of its classes — an element must
/// carry *all* of a compound's classes, so any one of them is necessary) and
/// an element only tests the buckets its own tag/id/classes select, plus the
/// unconstrained bucket. A selector list contributes the union of its
/// selectors' buckets, because the rule matches when any of them does.
///
/// The buckets hold indices into the order-sorted rule vector; collecting
/// them and sorting restores the exact sequence the unscanned cascade walked,
/// so the winner set — and therefore every computed style — is unchanged.
/// Only the rules that cannot match are never tested.
///
/// KYVELIX-W441A: selectors whose subject compound can never match an element
/// (pseudo-elements, leftover nesting `&`) are not indexed at all, and a
/// subject that only requires an attribute to exist is bucketed by that
/// attribute name. On the 1 MB benchmark fixture these two moves take the
/// unconstrained bucket from 247 selectors (2.09 M element tests) to ~116,
/// and drop ~480 dead selectors.
///
/// The buckets are sorted `(key, rule index)` vectors searched by binary
/// partition, not hash maps: the index is rebuilt on every cascade (the
/// engine re-cascades per geometry query), and sorting ~100 short keys costs
/// a fraction of hashing them into three growing `HashMap`s.
/// KYVELIX-W585A: owned sorted key bucket. Keys are concatenated into one
/// `String` and entries store `(start, end, rule_index)`, so caching the
/// component index needs O(buckets) allocations, not one heap allocation per
/// distinct key (the old per-cascade borrowed index allocated none on the
/// borrowed path; owning per-key `Box<str>`s on a cache miss added ~5.4k
/// allocations on the 1 MB fixture).
#[derive(Default)]
struct KeyBucket {
    keys: String,
    entries: Vec<(u32, u32, u32)>,
}

impl KeyBucket {
    fn from_pairs(mut pairs: Vec<(&str, u32)>) -> Self {
        pairs.sort_unstable_by(|a, b| a.0.cmp(b.0));
        let total: usize = pairs.iter().map(|(k, _)| k.len()).sum();
        let mut keys = String::with_capacity(total);
        let mut entries = Vec::with_capacity(pairs.len());
        for (k, rule) in pairs {
            let start = keys.len() as u32;
            keys.push_str(k);
            let end = keys.len() as u32;
            entries.push((start, end, rule));
        }
        Self { keys, entries }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn key(&self, i: usize) -> &str {
        let (start, end, _) = self.entries[i];
        &self.keys[start as usize..end as usize]
    }

    /// Append the rule indices whose key equals `key` (binary partition).
    #[inline]
    fn extend_key<const N: usize>(&self, key: &str, out: &mut SmallVec<[u32; N]>) {
        let mut lo = 0usize;
        let mut hi = self.entries.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.key(mid) < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let start = lo;
        let mut hi = self.entries.len();
        while lo < hi {
            let mid = (lo + hi) / 2;
            if self.key(mid) <= key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        for i in start..lo {
            out.push(self.entries[i].2);
        }
    }
}

struct RuleIndex {
    by_tag: KeyBucket,
    by_id: KeyBucket,
    by_class: KeyBucket,
    by_attr: KeyBucket,
    /// KYVELIX-W441A: selectors with an unconstrained subject whose nearest
    /// left compound is joined by a child combinator (`X > *`, `.input-group
    /// > :not(…)`, …). They can only match an element whose *parent* satisfies
    /// X, so they are bucketed by X's key and looked up against the parent —
    /// instead of sitting in `any` and being tested against every element.
    parent_tag: KeyBucket,
    parent_id: KeyBucket,
    parent_class: KeyBucket,
    parent_attr: KeyBucket,
    any: SmallVec<[u32; 4]>,
}

/// Necessary key of a child-combinator selector's nearest-left compound.
enum ParentKey<'a> {
    Tag(&'a str),
    Id(&'a str),
    Class(&'a str),
    Attr(&'a str),
}

/// For an `Any`-subject selector `X > S`, the parent must match X, so one of
/// X's tag/id/classes/attrs is a necessary condition on the parent. Returns
/// `None` for any other combinator or when X has no usable key.
fn child_parent_key(sel: &Selector) -> Option<ParentKey<'_>> {
    let last = sel.parts.len() - 1;
    if last == 0 || sel.parts[last].0 != Some(Combinator::Child) {
        return None;
    }
    let left = &sel.parts[last - 1].1;
    if left.pseudo_element.is_some() || left.parent {
        return None;
    }
    if let Some(tag) = &left.tag {
        Some(ParentKey::Tag(tag))
    } else if let Some(id) = &left.id {
        Some(ParentKey::Id(id))
    } else if let Some(class) = left.classes.first() {
        Some(ParentKey::Class(class))
    } else if let Some(attr) = left.attrs.first() {
        if attr.name.bytes().all(|b| !b.is_ascii_uppercase()) {
            Some(ParentKey::Attr(&attr.name))
        } else {
            None
        }
    } else {
        None
    }
}

impl RuleIndex {
    fn build(rules: &[&StyleRule]) -> Self {
        // KYVELIX-W473A: count each bucket first so the vectors are allocated
        // at exact capacity (no doubling over-reserve / reallocs during the
        // per-cascade index build).
        let mut n_tag = 0usize;
        let mut n_id = 0usize;
        let mut n_class = 0usize;
        let mut n_attr = 0usize;
        let mut n_parent_tag = 0usize;
        let mut n_parent_id = 0usize;
        let mut n_parent_class = 0usize;
        let mut n_parent_attr = 0usize;
        let mut n_any = 0usize;
        for rule in rules {
            for sel in &rule.selectors {
                match subject_key(sel) {
                    Subject::Tag(_) => n_tag += 1,
                    Subject::Id(_) => n_id += 1,
                    Subject::Class(_) => n_class += 1,
                    Subject::Attr(_) => n_attr += 1,
                    Subject::Never => {}
                    Subject::Any => match child_parent_key(sel) {
                        Some(ParentKey::Tag(_)) => n_parent_tag += 1,
                        Some(ParentKey::Id(_)) => n_parent_id += 1,
                        Some(ParentKey::Class(_)) => n_parent_class += 1,
                        Some(ParentKey::Attr(_)) => n_parent_attr += 1,
                        None => n_any += 1,
                    },
                }
            }
        }
        let mut by_tag: Vec<(&str, u32)> = Vec::with_capacity(n_tag);
        let mut by_id: Vec<(&str, u32)> = Vec::with_capacity(n_id);
        let mut by_class: Vec<(&str, u32)> = Vec::with_capacity(n_class);
        let mut by_attr: Vec<(&str, u32)> = Vec::with_capacity(n_attr);
        let mut parent_tag: Vec<(&str, u32)> = Vec::with_capacity(n_parent_tag);
        let mut parent_id: Vec<(&str, u32)> = Vec::with_capacity(n_parent_id);
        let mut parent_class: Vec<(&str, u32)> = Vec::with_capacity(n_parent_class);
        let mut parent_attr: Vec<(&str, u32)> = Vec::with_capacity(n_parent_attr);
        let mut any: SmallVec<[u32; 4]> = SmallVec::with_capacity(n_any);
        for (i, rule) in rules.iter().enumerate() {
            let i = i as u32;
            for sel in &rule.selectors {
                match subject_key(sel) {
                    Subject::Tag(t) => by_tag.push((t, i)),
                    Subject::Id(v) => by_id.push((v, i)),
                    Subject::Class(c) => by_class.push((c, i)),
                    Subject::Attr(n) => by_attr.push((n, i)),
                    Subject::Never => {}
                    Subject::Any => match child_parent_key(sel) {
                        Some(ParentKey::Tag(t)) => parent_tag.push((t, i)),
                        Some(ParentKey::Id(v)) => parent_id.push((v, i)),
                        Some(ParentKey::Class(c)) => parent_class.push((c, i)),
                        Some(ParentKey::Attr(n)) => parent_attr.push((n, i)),
                        None => any.push(i),
                    },
                }
            }
        }
        Self {
            by_tag: KeyBucket::from_pairs(by_tag),
            by_id: KeyBucket::from_pairs(by_id),
            by_class: KeyBucket::from_pairs(by_class),
            by_attr: KeyBucket::from_pairs(by_attr),
            parent_tag: KeyBucket::from_pairs(parent_tag),
            parent_id: KeyBucket::from_pairs(parent_id),
            parent_class: KeyBucket::from_pairs(parent_class),
            parent_attr: KeyBucket::from_pairs(parent_attr),
            any,
        }
    }

    /// Rule indices that could match `node`, sorted ascending and deduplicated.
    ///
    /// W441A: every bucket range is already sorted by rule index (buckets are
    /// filled in rule order), so the element's tag/id/class/attr ranges are
    /// sorted (usually a handful of entries) and then merged with the
    /// constant `any` bucket — replacing a per-element `sort_unstable` of
    /// ~120 rule indices with a linear two-way merge.
    fn candidates(
        &self,
        doc: &Document,
        id: NodeId,
        node: &dom::node::Node,
        out: &mut SmallVec<[u32; 8]>,
    ) {
        let mut extra: SmallVec<[u32; 64]> = SmallVec::new();
        if let Some(tag) = node.tag_name() {
            self.by_tag.extend_key(tag, &mut extra);
        }
        if let Some(id) = node.get_attr("id") {
            self.by_id.extend_key(id, &mut extra);
        }
        if let Some(list) = node.get_attr("class") {
            for class in list.split_whitespace() {
                self.by_class.extend_key(class, &mut extra);
            }
        }
        if !self.by_attr.is_empty() {
            if let Some(el) = node.data.as_element() {
                for attr in &el.attrs {
                    let name = attr.name.as_str();
                    if name.bytes().all(|b| !b.is_ascii_uppercase()) {
                        self.by_attr.extend_key(name, &mut extra);
                    } else {
                        // `AttrSelector::lookup` falls back to a case-insensitive
                        // scan, so a lowercase subject key can match this
                        // (hand-built) uppercase attribute: test them all.
                        extra.extend(self.by_attr.entries.iter().map(|(_, _, i)| *i));
                        break;
                    }
                }
            }
        }
        if !self.parent_tag.is_empty()
            || !self.parent_id.is_empty()
            || !self.parent_class.is_empty()
            || !self.parent_attr.is_empty()
        {
            if let Some(pnode) = doc.parent(id).and_then(|p| doc.node(p)) {
                if let Some(tag) = pnode.tag_name() {
                    self.parent_tag.extend_key(tag, &mut extra);
                }
                if let Some(pid) = pnode.get_attr("id") {
                    self.parent_id.extend_key(pid, &mut extra);
                }
                if let Some(list) = pnode.get_attr("class") {
                    for class in list.split_whitespace() {
                        self.parent_class.extend_key(class, &mut extra);
                    }
                }
                if !self.parent_attr.is_empty() {
                    if let Some(el) = pnode.data.as_element() {
                        for attr in &el.attrs {
                            let name = attr.name.as_str();
                            if name.bytes().all(|b| !b.is_ascii_uppercase()) {
                                self.parent_attr.extend_key(name, &mut extra);
                            } else {
                                extra.extend(self.parent_attr.entries.iter().map(|(_, _, i)| *i));
                                break;
                            }
                        }
                    }
                }
            }
        }
        extra.sort_unstable();
        extra.dedup();
        out.clear();
        let any = &self.any;
        let (mut i, mut j) = (0usize, 0usize);
        while i < extra.len() || j < any.len() {
            // W585A-R2: the old merge pushed a rule index twice when the same
            // rule had one selector in `any` and another in a keyed bucket
            // (e.g. `.a, *`); `any` can also repeat a rule with two `Any`
            // selectors. Dedup every emitted value.
            let v = if j >= any.len() || (i < extra.len() && extra[i] < any[j]) {
                let v = extra[i];
                i += 1;
                v
            } else if i >= extra.len() || any[j] < extra[i] {
                let v = any[j];
                j += 1;
                v
            } else {
                let v = extra[i];
                i += 1;
                j += 1;
                v
            };
            if out.last() != Some(&v) {
                out.push(v);
            }
        }
    }
}



// ---------------------------------------------------------------------------
// KYVELIX-W441A: ancestor-axis bloom prefilter for complex selectors
// ---------------------------------------------------------------------------
//
// The subject-keyed index can only skip rules whose *subject* compound cannot
// match. A complex selector like `.input-group > *` has a universal subject
// (so it is tested against every element) and fails only when the parent is
// checked. Hashing each node's tag / id / class names / attribute names into
// a 64-bit bloom lets the cascade reject those in O(1) before running the
// full match: a selector's nearest-left compound is a necessary condition on
// the parent (child combinator), the ancestor chain (descendant), or the
// previous element sibling. Bloom collisions only cause a false positive —
// the real `Selector::matches` still decides — so results are unchanged.

/// A 128-bit (two independent 64-bit) bloom signature: one bit per hash per
/// key, so a required key's false-positive rate is ~p^2 rather than p (a
/// single-bit 64-bit bloom left ~15% of bounded-context selectors falling
/// through to the full match on the benchmark fixture).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Bloom(u64, u64);

impl Bloom {
    const ALL: Bloom = Bloom(u64::MAX, u64::MAX);
    const ZERO: Bloom = Bloom(0, 0);

    #[inline]
    fn bit(salt: u8, s: &str, second: bool) -> u64 {
        let mut h: u64 = if second {
            0x9e37_79b9_7f4a_7c15 ^ (salt as u64).wrapping_mul(0x100_0000_01b3)
        } else {
            0xcbf2_9ce4_8422_2325 ^ salt as u64
        };
        for b in s.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h ^= h >> 33;
        h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
        h ^= h >> 33;
        1u64 << (h & 63)
    }

    #[inline]
    fn insert(&mut self, salt: u8, s: &str) {
        self.0 |= Self::bit(salt, s, false);
        self.1 |= Self::bit(salt, s, true);
    }

    #[inline]
    fn union(self, other: Bloom) -> Bloom {
        Bloom(self.0 | other.0, self.1 | other.1)
    }

    #[inline]
    fn contains(self, need: Bloom) -> bool {
        (self.0 & need.0) == need.0 && (self.1 & need.1) == need.1
    }

    #[inline]
    fn is_zero(self) -> bool {
        self.0 == 0 && self.1 == 0
    }
}

const SALT_TAG: u8 = 1;
const SALT_CLASS: u8 = 2;
const SALT_ID: u8 = 3;
const SALT_ATTR: u8 = 4;

/// Bloom a compound requires on the node it is tested against (tag, id,
/// classes, attribute names — the cheap positive conditions).
fn compound_bloom(c: &Compound) -> Bloom {
    let mut bits = Bloom::ZERO;
    if let Some(tag) = &c.tag {
        bits.insert(SALT_TAG, tag);
    }
    if let Some(id) = &c.id {
        bits.insert(SALT_ID, id);
    }
    for class in &c.classes {
        bits.insert(SALT_CLASS, class);
    }
    for attr in &c.attrs {
        bits.insert(SALT_ATTR, &attr.name);
    }
    bits
}

/// Bloom of a node's own identifying names. An attribute name that is not
/// all-lowercase returns all bits: the attribute selector's case-insensitive
/// fallback could match it and we cannot hash a lowercased copy here.
fn node_own_bloom(node: &dom::node::Node) -> Bloom {
    let mut bits = Bloom::ZERO;
    if let Some(tag) = node.tag_name() {
        bits.insert(SALT_TAG, tag);
    }
    if let Some(id) = node.get_attr("id") {
        bits.insert(SALT_ID, id);
    }
    if let Some(list) = node.get_attr("class") {
        for class in list.split_whitespace() {
            bits.insert(SALT_CLASS, class);
        }
    }
    if let Some(el) = node.data.as_element() {
        for attr in &el.attrs {
            let name = attr.name.as_str();
            if name.bytes().all(|b| !b.is_ascii_uppercase()) {
                bits.insert(SALT_ATTR, name);
            } else {
                return Bloom::ALL;
            }
        }
    }
    bits
}

/// Blooms a complex selector requires: `near` is the nearest-left compound
/// (checked on the parent / previous sibling / ancestor chain), `anc` the
/// union of the compounds further left whose whole chain to the subject is
/// ancestor-only (child/descendant combinators), which must therefore match
/// some ancestor too.
fn selector_axis_need(sel: &Selector) -> (Bloom, Bloom) {
    if sel.parts.len() < 2 {
        return (Bloom::ZERO, Bloom::ZERO);
    }
    let last = sel.parts.len() - 1;
    let near = compound_bloom(&sel.parts[last - 1].1);
    let mut anc = Bloom::ZERO;
    for j in (0..last - 1).rev() {
        let chain_ancestor_only = (j + 1..=last).all(|k| {
            matches!(
                sel.parts[k].0.unwrap_or(Combinator::Descendant),
                Combinator::Child | Combinator::Descendant
            )
        });
        if !chain_ancestor_only {
            break;
        }
        anc = anc.union(compound_bloom(&sel.parts[j].1));
    }
    (near, anc)
}

/// Whether the axis neighbour required by `sel`'s nearest-left compound
/// carries every bloom bit in `need` (a necessary condition — false positives
/// fall through to the real `Selector::matches`).
#[inline]
fn axis_bloom_ok(
    sel: &Selector,
    doc: &Document,
    id: NodeId,
    own: &[Bloom],
    anc: &[Bloom],
    near: Bloom,
    anc_need: Bloom,
) -> bool {
    let last = sel.parts.len() - 1;
    let comb = sel.parts[last].0.unwrap_or(Combinator::Descendant);
    if !near.is_zero() && comb != Combinator::SubsequentSibling {
        let have = match comb {
            Combinator::Child => doc
                .parent(id)
                .and_then(|p| own.get(p.as_u32() as usize))
                .copied()
                .unwrap_or(Bloom::ZERO),
            Combinator::Descendant => {
                anc.get(id.as_u32() as usize).copied().unwrap_or(Bloom::ZERO)
            }
            Combinator::NextSibling => prev_element_sibling(doc, id)
                .and_then(|p| own.get(p.as_u32() as usize))
                .copied()
                .unwrap_or(Bloom::ZERO),
            Combinator::SubsequentSibling => Bloom::ALL,
        };
        if !have.contains(near) {
            return false;
        }
    }
    if !anc_need.is_zero() {
        let have = anc.get(id.as_u32() as usize).copied().unwrap_or(Bloom::ZERO);
        if !have.contains(anc_need) {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// KYVELIX-W585A: per-content cascade plan cache + reusable scratch buffers
// ---------------------------------------------------------------------------
//
// compute_document_styles used to re-flatten rules, rebuild RuleIndex (copying
// no strings), recompute specificity/bloom requirements for every selector,
// and allocate four node-sized arrays on every call. The rule-derived pieces
// are pure functions of the stylesheet contents, so they are compiled once
// into a `CachedCascade` and reused while a 128-bit content fingerprint of the
// flattened rules (plus the deferred-sheet flattening mode) matches. Any
// sheet/rule mutation — including in-place edits through the public `rules`
// field — changes the fingerprint and forces a rebuild. The cache holds at
// most `CASCADE_CACHE_SLOTS` plans in a process-global mutex; doc-sized
// scratch arrays are reused per thread (bounded retain size).

const CASCADE_CACHE_SLOTS: usize = 4;
/// Bumped by W768A: the fingerprint now mixes each rule's `@container`
/// condition, so pre-W768A cached plans are invalid.
const CASCADE_FP_VERSION: u64 = 0x768a_0000_0000_0002;
/// Retain scratch buffers up to this many nodes per thread (~9 MB worst case);
/// larger documents drop their scratch buffers on return instead of pinning
/// them to the thread.
const SCRATCH_RETAIN_MAX: usize = 262_144;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CascadeFingerprint {
    lo: u64,
    hi: u64,
}

/// Fast two-lane content hasher for the cascade fingerprint (not a security
/// hash; collisions would need to collide both 64-bit lanes).
struct FpHasher {
    lo: u64,
    hi: u64,
}

impl FpHasher {
    #[inline]
    fn new() -> Self {
        Self {
            lo: 0xcbf2_9ce4_8422_2325,
            hi: 0x8422_2325_cbf2_9ce4,
        }
    }

    #[inline]
    fn mix(&mut self, v: u64) {
        self.lo = (self.lo ^ v)
            .wrapping_mul(0x0000_0100_0000_01b3)
            .rotate_left(13);
        self.hi = (self.hi ^ v.rotate_left(29))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(7);
    }

    #[inline]
    fn usize(&mut self, v: usize) {
        self.mix(v as u64);
    }

    #[inline]
    fn bool(&mut self, v: bool) {
        self.mix(v as u64);
    }

    /// Mix two 8-byte words into both lanes with one multiply per lane
    /// (W585A-R2: halves the per-word work of the old two-mix loop; the
    /// 128-bit state + final avalanche still make accidental collisions
    /// impractical for a content key).
    #[inline]
    fn mix_pair(&mut self, a: u64, b: u64) {
        self.lo = (self.lo ^ a)
            .wrapping_mul(0x0000_0100_0000_01b3)
            .rotate_left(13)
            ^ b.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.hi = (self.hi ^ b.rotate_left(29))
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(7)
            ^ a.rotate_left(23);
    }

    #[inline]
    fn bytes(&mut self, s: &str) {
        self.mix(s.len() as u64);
        let b = s.as_bytes();
        let n = b.len();
        let mut i = 0usize;
        let read8 = |at: usize| -> u64 {
            let mut arr = [0u8; 8];
            arr.copy_from_slice(&b[at..at + 8]);
            u64::from_le_bytes(arr)
        };
        // 16-byte body: two words per step (most CSS names/values are 8-24 B).
        while i + 16 <= n {
            let a = read8(i);
            let c = read8(i + 8);
            self.mix_pair(a, c);
            i += 16;
        }
        if i + 8 <= n {
            let a = read8(i);
            i += 8;
            if i < n {
                let mut arr = [0u8; 8];
                arr[..n - i].copy_from_slice(&b[i..]);
                self.mix_pair(a, u64::from_le_bytes(arr));
            } else {
                self.mix_pair(a, 0);
            }
        } else if i < n {
            let mut arr = [0u8; 8];
            arr[..n - i].copy_from_slice(&b[i..]);
            self.mix_pair(u64::from_le_bytes(arr), 0);
        }
    }

    #[inline]
    fn opt_str(&mut self, s: &Option<String>) {
        match s {
            Some(s) => {
                self.mix(1);
                self.bytes(s);
            }
            None => self.mix(0),
        }
    }

    fn finish(&self) -> CascadeFingerprint {
        let finish = |mut x: u64| {
            x ^= x >> 33;
            x = x.wrapping_mul(0xff51_afd7_ed55_8ccd);
            x ^= x >> 33;
            x
        };
        CascadeFingerprint {
            lo: finish(self.lo),
            hi: finish(self.hi),
        }
    }
}

fn hash_selector(sel: &Selector, h: &mut FpHasher) {
    h.usize(sel.parts.len());
    for (comb, c) in &sel.parts {
        h.mix(match comb {
            None => 0,
            Some(Combinator::Descendant) => 1,
            Some(Combinator::Child) => 2,
            Some(Combinator::NextSibling) => 3,
            Some(Combinator::SubsequentSibling) => 4,
        });
        h.bool(c.universal);
        h.opt_str(&c.tag);
        h.opt_str(&c.id);
        h.usize(c.classes.len());
        for class in &c.classes {
            h.bytes(class);
        }
        h.usize(c.attrs.len());
        for a in &c.attrs {
            h.bytes(&a.name);
            h.mix(match a.op {
                None => 0,
                Some(AttrOp::Equals) => 1,
                Some(AttrOp::Includes) => 2,
                Some(AttrOp::DashMatch) => 3,
                Some(AttrOp::Prefix) => 4,
                Some(AttrOp::Suffix) => 5,
                Some(AttrOp::Substring) => 6,
            });
            h.bytes(&a.value);
            h.bool(a.case_insensitive);
        }
        h.usize(c.pseudos.len());
        for p in &c.pseudos {
            hash_pseudo(p, h);
        }
        h.opt_str(&c.pseudo_element);
        h.bool(c.parent);
        h.bool(c.scope);
    }
}

fn hash_selector_list(list: &[Selector], h: &mut FpHasher) {
    h.usize(list.len());
    for s in list {
        hash_selector(s, h);
    }
}

fn hash_pseudo(p: &Pseudo, h: &mut FpHasher) {
    match p {
        Pseudo::Is(l) => {
            h.mix(1);
            hash_selector_list(l, h);
        }
        Pseudo::Where(l) => {
            h.mix(2);
            hash_selector_list(l, h);
        }
        Pseudo::Not(l) => {
            h.mix(3);
            hash_selector_list(l, h);
        }
        Pseudo::Has(l) => {
            h.mix(4);
            hash_selector_list(l, h);
        }
        Pseudo::NthChild(a, b) => {
            h.mix(5);
            h.mix(*a as i64 as u64);
            h.mix(*b as i64 as u64);
        }
        Pseudo::NthLastChild(a, b) => {
            h.mix(6);
            h.mix(*a as i64 as u64);
            h.mix(*b as i64 as u64);
        }
        Pseudo::NthOfType(a, b) => {
            h.mix(7);
            h.mix(*a as i64 as u64);
            h.mix(*b as i64 as u64);
        }
        Pseudo::NthLastOfType(a, b) => {
            h.mix(8);
            h.mix(*a as i64 as u64);
            h.mix(*b as i64 as u64);
        }
        Pseudo::FirstChild => h.mix(9),
        Pseudo::LastChild => h.mix(10),
        Pseudo::OnlyChild => h.mix(11),
        Pseudo::FirstOfType => h.mix(12),
        Pseudo::LastOfType => h.mix(13),
        Pseudo::OnlyOfType => h.mix(14),
        Pseudo::Root => h.mix(15),
        Pseudo::Empty => h.mix(16),
        Pseudo::Dynamic(s) => {
            h.mix(17);
            h.bytes(s);
        }
    }
}

/// Fingerprint the flattened rules in natural (sheet/rule) order. `order` is
/// included because it drives the stable sort and the cascade tiebreak.
fn cascade_fingerprint(natural: &[&StyleRule], has_deferred: bool) -> CascadeFingerprint {
    let mut h = FpHasher::new();
    h.mix(CASCADE_FP_VERSION);
    h.bool(has_deferred);
    h.usize(natural.len());
    for r in natural {
        h.usize(r.order);
        h.usize(r.selectors.len());
        for s in &r.selectors {
            hash_selector(s, &mut h);
        }
        h.usize(r.declarations.len());
        for d in &r.declarations {
            h.bytes(&d.property);
            h.bytes(&d.value);
            h.bool(d.important);
        }
        // KYVELIX-W768A: the `@container` condition is part of the rule's
        // identity — two sheets differing only in a condition must not share a
        // cached cascade plan.
        let mut cond = r.container.as_deref();
        h.bool(cond.is_some());
        while let Some(c) = cond {
            h.bytes(c.name.as_deref().unwrap_or(""));
            h.bytes(&c.prelude);
            h.bool(c.needs_block);
            cond = c.inner.as_deref();
        }
    }
    h.finish()
}

struct CachedCascade {
    fp: CascadeFingerprint,
    /// sorted position -> natural position in the flattened sheet/rule order.
    sort_perm: Vec<u32>,
    rule_sel_base: Vec<u32>,
    sel_near: Vec<Bloom>,
    sel_anc: Vec<Bloom>,
    sel_spec: Vec<Specificity>,
    index: Option<RuleIndex>,
}

static CASCADE_CACHE: OnceLock<parking_lot::Mutex<Vec<Arc<CachedCascade>>>> = OnceLock::new();
static CACHE_HITS: AtomicU64 = AtomicU64::new(0);
static CACHE_MISSES: AtomicU64 = AtomicU64::new(0);
static CACHE_BUILDS: AtomicU64 = AtomicU64::new(0);
/// W585A-R2: thread-local scratch buffer reuse counters (diagnostics).
static SCRATCH_REUSES: AtomicU64 = AtomicU64::new(0);
static SCRATCH_FRESH: AtomicU64 = AtomicU64::new(0);

/// KYVELIX-W585A: cascade plan-cache counters (diagnostics/tests/bench).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CascadeCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub builds: u64,
    pub entries: usize,
    /// Calls that reused the retained thread-local cascade scratch buffers.
    pub scratch_reuses: u64,
    /// Calls that had to allocate fresh scratch buffers (first call on a
    /// thread, or after a >`SCRATCH_RETAIN_MAX` document drop).
    pub scratch_fresh: u64,
}

pub fn cascade_cache_stats() -> CascadeCacheStats {
    let entries = CASCADE_CACHE
        .get()
        .map(|m| m.lock().len())
        .unwrap_or(0);
    CascadeCacheStats {
        hits: CACHE_HITS.load(Ordering::Relaxed),
        misses: CACHE_MISSES.load(Ordering::Relaxed),
        builds: CACHE_BUILDS.load(Ordering::Relaxed),
        entries,
        scratch_reuses: SCRATCH_REUSES.load(Ordering::Relaxed),
        scratch_fresh: SCRATCH_FRESH.load(Ordering::Relaxed),
    }
}

/// KYVELIX-W585A: drop all cached cascade plans (counters are retained).
pub fn clear_cascade_cache() {
    if let Some(cache) = CASCADE_CACHE.get() {
        cache.lock().clear();
    }
}

fn cached_cascade_lookup(fp: CascadeFingerprint) -> Option<Arc<CachedCascade>> {
    let cache = CASCADE_CACHE.get_or_init(|| parking_lot::Mutex::new(Vec::new()));
    let mut guard = cache.lock();
    if let Some(pos) = guard.iter().position(|p| p.fp == fp) {
        let plan = guard.remove(pos);
        guard.insert(0, plan.clone());
        CACHE_HITS.fetch_add(1, Ordering::Relaxed);
        return Some(plan);
    }
    CACHE_MISSES.fetch_add(1, Ordering::Relaxed);
    None
}

fn cached_cascade_store(plan: Arc<CachedCascade>) {
    let cache = CASCADE_CACHE.get_or_init(|| parking_lot::Mutex::new(Vec::new()));
    let mut guard = cache.lock();
    if let Some(pos) = guard.iter().position(|p| p.fp == plan.fp) {
        guard.remove(pos);
    }
    guard.insert(0, plan);
    guard.truncate(CASCADE_CACHE_SLOTS);
    CACHE_BUILDS.fetch_add(1, Ordering::Relaxed);
}

fn build_cascade_plan(
    natural: &[&StyleRule],
    has_deferred: bool,
    fp: CascadeFingerprint,
) -> Arc<CachedCascade> {
    let mut sort_perm: Vec<u32> = (0..natural.len() as u32).collect();
    if !has_deferred {
        // Stable sort, matching the pre-W585A `rules.sort_by_key(|r| r.order)`.
        sort_perm.sort_by_key(|&i| natural[i as usize].order);
    }
    let sorted: Vec<&StyleRule> = sort_perm.iter().map(|&i| natural[i as usize]).collect();
    let index = if sorted.is_empty() {
        None
    } else {
        Some(RuleIndex::build(&sorted))
    };
    let total_sels: usize = sorted.iter().map(|r| r.selectors.len()).sum();
    let mut rule_sel_base: Vec<u32> = Vec::with_capacity(sorted.len() + 1);
    let mut sel_near: Vec<Bloom> = Vec::with_capacity(total_sels);
    let mut sel_anc: Vec<Bloom> = Vec::with_capacity(total_sels);
    let mut sel_spec: Vec<Specificity> = Vec::with_capacity(total_sels);
    rule_sel_base.push(0);
    for r in &sorted {
        for s in &r.selectors {
            let (near, anc) = selector_axis_need(s);
            sel_near.push(near);
            sel_anc.push(anc);
            sel_spec.push(s.specificity());
        }
        rule_sel_base.push(sel_near.len() as u32);
    }
    Arc::new(CachedCascade {
        fp,
        sort_perm,
        rule_sel_base,
        sel_near,
        sel_anc,
        sel_spec,
        index,
    })
}

#[derive(Default)]
struct CascadeScratch {
    modes: Vec<logical::WritingMode>,
    visited: Vec<bool>,
    own_blooms: Vec<Bloom>,
    anc_blooms: Vec<Bloom>,
    stack: Vec<NodeId>,
    cands: SmallVec<[u32; 8]>,
    /// KYVELIX-W756A: reused UA declaration / entry buffers (per-thread, so a
    /// repeated cascade does not allocate them per element).
    ua_decls: Vec<(&'static str, &'static str)>,
    ua_entries: Vec<(&'static str, ValueStr)>,
}

thread_local! {
    static CASCADE_SCRATCH: RefCell<Option<CascadeScratch>> =
        const { RefCell::new(None) };
}

/// Compute styles for every element in the document. Returned vec is indexed
/// by `NodeId`; non-element nodes get a default (empty) style.
///
/// KYVELIX-W196A: after the cascade, every logical longhand a matching rule or
/// the inline style declares is also reported under the physical property it
/// denotes in the element's effective writing mode (css-logical-1 §4 — the
/// computed value of a logical property *is* the computed value of the
/// corresponding physical property). The logical entry is kept alongside it,
/// the way Chrome's `getComputedStyle` reports both spellings. See
/// [`crate::logical`].
fn flatten_sheet_rules<'a>(sheets: &'a [StyleSheet]) -> (Vec<&'a StyleRule>, bool) {
    let has_deferred_shell = sheets.iter().any(|s| s.is_deferred());
    // Flatten in natural sheet/rule order (materializing deferred shells once
    // through their cached accessor).
    let total_rules: usize = sheets.iter().map(|s| s.rules().len()).sum();
    let mut natural: Vec<&StyleRule> = Vec::with_capacity(total_rules);
    for s in sheets {
        natural.extend(s.rules().iter());
    }
    (natural, has_deferred_shell)
}

/// KYVELIX-W585A-R2: diagnostic entry point returning the 128-bit content
/// fingerprint `compute_document_styles` keys its plan cache on (including
/// the flatten pass). Not a security hash; exposed for benchmarks/tests.
pub fn cascade_fingerprint_of(sheets: &[StyleSheet]) -> (u64, u64) {
    let (natural, has_deferred_shell) = flatten_sheet_rules(sheets);
    let fp = cascade_fingerprint(&natural, has_deferred_shell);
    (fp.lo, fp.hi)
}

/// KYVELIX-W768A: does any rule in `sheets` carry an `@container` condition?
/// Lets a caller (layout's two-pass container-query entry point) skip the
/// second style+layout pass entirely on pages without container queries.
pub fn has_container_rules(sheets: &[StyleSheet]) -> bool {
    sheets
        .iter()
        .any(|s| s.rules().iter().any(|r| r.container.is_some()))
}

/// Compute styles for every element in the document (extraction/stub lane:
/// `@container` rules evaluate against the persona stub proxy).
pub fn compute_document_styles(doc: &Document, sheets: &[StyleSheet]) -> Vec<ComputedStyle> {
    compute_document_styles_with_containers(doc, sheets, None)
}

/// KYVELIX-W768A: compute styles with a real container-geometry provider.
///
/// `provider = None` keeps the deterministic extraction behaviour (stub
/// container proxy, no layout). `Some(p)` evaluates every `@container` rule
/// against the nearest eligible query-container ancestor's measured content box
/// — the full-compat path. The provider is a trait object, so css never
/// depends on layout (readme.md §5.0 seam).
pub fn compute_document_styles_with_containers(
    doc: &Document,
    sheets: &[StyleSheet],
    provider: Option<&dyn ContainerSizeProvider>,
) -> Vec<ComputedStyle> {
    // KYVELIX-W411A: the cascade is a real CSS consumer — record the touch
    // and materialize any lazy deferred shells through the cached accessor.
    scrape::mark_css_consumer_touched();
    scrape::note_cascade_query();
    let (natural, has_deferred_shell) = flatten_sheet_rules(sheets);
    // KYVELIX-W585A: reuse the compiled RuleIndex + selector blooms/spec/
    // bounds while the sheet contents are unchanged; any mutation changes the
    // 128-bit content fingerprint and rebuilds.
    let fp = cascade_fingerprint(&natural, has_deferred_shell);
    let plan = match cached_cascade_lookup(fp) {
        Some(plan) => plan,
        None => {
            let plan = build_cascade_plan(&natural, has_deferred_shell, fp);
            cached_cascade_store(plan.clone());
            plan
        }
    };
    let plan = &*plan;

    // KYVELIX-W473A: reusable scratch style; each element's entries are
    // moved into an exact-capacity Vec (no clone of heap ValueStr).
    let mut scratch = ComputedStyle::default();
    let len = doc.arena.len();
    let mut out: Vec<ComputedStyle> = Vec::with_capacity(len);
    out.resize_with(len, ComputedStyle::default);
    // KYVELIX-W585A: doc-sized transient arrays live in a per-thread scratch
    // buffer so repeated cascades do not allocate/free ~600 KB each call.
    let mut scratch_buf = match CASCADE_SCRATCH.with(|s| s.borrow_mut().take()) {
        Some(buf) => {
            SCRATCH_REUSES.fetch_add(1, Ordering::Relaxed);
            buf
        }
        None => {
            SCRATCH_FRESH.fetch_add(1, Ordering::Relaxed);
            CascadeScratch::default()
        }
    };
    {
    let CascadeScratch {
        modes,
        visited,
        own_blooms,
        anc_blooms,
        stack,
        cands,
        ua_decls,
        ua_entries,
    } = &mut scratch_buf;
    // KYVELIX-W196A: each element's effective writing mode (the keyword plus
    // the inline base direction — both inherited), filled by the walk below.
    modes.clear();
    modes.resize(len, logical::WritingMode::default());
    // Walk parents before children: `writing-mode`/`direction` are inherited,
    // so a child's effective mode needs its parent's, and arena order does not
    // guarantee a parent precedes its children (a node can be attached to a
    // parent that was created later). `visited` keeps a malformed arena (a
    // cycle) from looping forever.
    visited.clear();
    visited.resize(len, false);
    // KYVELIX-W441A: own/ancestor-axis bloom signatures (see `bloom_bit`).
    own_blooms.clear();
    own_blooms.resize(len, Bloom::ZERO);
    anc_blooms.clear();
    anc_blooms.resize(len, Bloom::ZERO);
    stack.clear();
    for idx in 0..len {
        let id = NodeId::new(idx as u32);
        // A root is a live node with no live parent. Checking the parent's
        // liveness (not just its presence) keeps a child attached to a vacant
        // slot reachable instead of silently losing its style.
        let rooted =
            doc.node(id).is_some() && doc.parent(id).map_or(true, |p| doc.node(p).is_none());
        if rooted {
            stack.push(id);
        }
    }
    while let Some(id) = stack.pop() {
        let idx = id.as_u32() as usize;
        if visited[idx] {
            continue;
        }
        visited[idx] = true;
        let Some(node) = doc.node(id) else { continue };
        let own = node_own_bloom(node);
        let anc = doc.parent(id).map_or(Bloom::ZERO, |p| {
            let pi = p.as_u32() as usize;
            own_blooms
                .get(pi)
                .copied()
                .unwrap_or(Bloom::ZERO)
                .union(anc_blooms.get(pi).copied().unwrap_or(Bloom::ZERO))
        });
        own_blooms[idx] = own;
        anc_blooms[idx] = anc;
        if let Some(children) = doc.children(id) {
            stack.extend(children.iter().copied());
        }
        if !node.is_element() {
            continue;
        }
        scratch.entries.clear();
        scratch.overflow = None;
        scratch.ua = None;
        // KYVELIX-W756A: `display` is the one UA property layout must see, so
        // it stays in the declared view as the cascade baseline (first entry,
        // so it leads `iter`). Every other UA declaration goes to `ua`.
        scratch.set("display", ua_default_display(node));

        // KYVELIX-W299A: the winner set borrows its values — the inline
        // declarations must outlive it, hence the binding before the set.
        let inline_decls = node.get_attr("style").map(parse_declarations);
        let mut winners: Winners = SmallVec::new();

        // KYVELIX-W299A: only the rules whose subject compound this element could
        // satisfy. Sorting the collected indices restores the order-sorted
        // sequence the unscanned cascade walked, so the winners are identical.
        cands.clear();
        if let Some(index) = &plan.index {
            index.candidates(doc, id, node, cands);
        }
        // KYVELIX-W768A: per-element `@container` memo (condition address ->
        // resolved nearest-container size; one entry per conditional rule).
        let mut cq_memo: SmallVec<[(usize, Option<ContainerSize>); 2]> = SmallVec::new();
        for &r in cands.iter() {
            let rule = natural[plan.sort_perm[r as usize] as usize];
            // KYVELIX-W768A: a container-gated rule applies only when the
            // element's nearest eligible query container matches the condition.
            if let Some(cond) = &rule.container {
                if !container_cond_applies(doc, &out, provider, id, cond, &mut cq_memo) {
                    continue;
                }
            }
            let base = plan.rule_sel_base[r as usize] as usize;
            for (si, sel) in rule.selectors.iter().enumerate() {
                let near = plan.sel_near[base + si];
                let anc_need = plan.sel_anc[base + si];
                if !(near.is_zero() && anc_need.is_zero())
                    && !axis_bloom_ok(sel, doc, id, own_blooms, anc_blooms, near, anc_need)
                {
                    continue;
                }
                if sel.matches(doc, id) {
                    let spec = plan.sel_spec[base + si];
                    for d in &rule.declarations {
                        consider(
                            &mut winners,
                            &d.property,
                            Candidate {
                                value: &d.value,
                                important: d.important,
                                inline: false,
                                specificity: spec,
                                // W585A-R2: cascade order is the rule's
                                // position in the order-sorted plan, not the
                                // raw per-sheet `rule.order`. For eager
                                // sheets the sort is monotonic in `order`, so
                                // relative precedence is unchanged; for
                                // deferred shells (natural order, per-sheet
                                // orders all start at base_order 0 from cdp)
                                // this fixes later `<style>` sheets losing
                                // ties to earlier sheets' higher-index rules.
                                order: r as usize,
                            },
                        );
                    }
                    break; // one matching selector per rule is enough
                }
            }
        }

        // Inline style attribute: above author-normal, below author-important.
        // `inline_decls` outlives `winners` (both are per-element, and `winners`
        // is consumed right after this block), so `Candidate` can borrow
        // `d.value` directly — no clone or leak needed.
        if let Some(decls) = &inline_decls {
            for d in decls {
                consider(
                    &mut winners,
                    &d.property,
                    Candidate {
                        value: &d.value,
                        important: d.important,
                        inline: true,
                        specificity: (u32::MAX, u32::MAX, u32::MAX),
                        order: usize::MAX,
                    },
                );
            }
        }

        for (prop, cand) in &winners {
            scratch.set(prop, cand.value);
        }

        // KYVELIX-W196A: effective writing mode — the element's own
        // `writing-mode` / `direction` (or the `-webkit-writing-mode` alias
        // Chrome still honours) where declared, else the parent's.
        let parent_mode = doc
            .parent(id)
            .map(|p| modes[p.as_u32() as usize])
            .unwrap_or_default();
        let own_mode = winners
            .iter()
            .find(|(k, _)| *k == "writing-mode")
            .or_else(|| winners.iter().find(|(k, _)| *k == "-webkit-writing-mode"))
            .map(|(_, c)| c.value);
        let own_direction = winners
            .iter()
            .find(|(k, _)| *k == "direction")
            .map(|(_, c)| c.value);
        let mode = logical::WritingMode::inherited(own_mode, own_direction, parent_mode);
        modes[idx] = mode;

        // Logical → physical resolution. A logical declaration competes with a
        // physical one for the same physical property (css-cascade-4 §2.4:
        // logical properties take part in the cascade *as* their physical
        // counterparts), so the winner keeps the slot and the loser is dropped
        // from it — the logical spelling itself always survives.
        for (prop, cand) in &winners {
            let Some(physical) = logical::logical_to_physical_property(prop, mode) else {
                continue;
            };
            let physical_already_won = winners
                .iter()
                .any(|(k, p)| *k == physical && !cand.beats(p));
            if !physical_already_won {
                scratch.set(physical, cand.value);
            }
        }

        // KYVELIX-W756A: build the user-agent-origin layer. A UA declaration is
        // dropped when the author already declared the property (directly or
        // through a covering shorthand), so author styles always win
        // regardless of specificity — the origin rule.
        ua_decls.clear();
        ua::push_declarations(doc, id, node, ua_decls);
        ua_entries.clear();
        if !ua_decls.is_empty() {
            for (k, v) in ua_decls.iter().copied() {
                if declared_covers(&scratch, k) {
                    continue;
                }
                ua_entries.push((k, ValueStr::new(v)));
            }
        }

        // Move (not clone) the entries into an exact-capacity Vec: cloning
        // would duplicate every heap-backed ValueStr; `append` moves the
        // StyleEntry values and leaves the scratch capacity for the next
        // element.
        let mut exact = Vec::with_capacity(scratch.entries.len());
        exact.append(&mut scratch.entries);
        let ua_boxed: Option<Box<[(&'static str, ValueStr)]>> = if ua_entries.is_empty() {
            None
        } else {
            // Clone the reused scratch buffer into one boxed slice (the only
            // allocation on this path); the buffer keeps its capacity for the
            // next element.
            Some((*ua_entries).clone().into_boxed_slice())
        };
        out[idx] = ComputedStyle {
            entries: exact,
            overflow: scratch.overflow.take(),
            ua: ua_boxed,
        };
    }
    }
    // Retain scratch buffers for reasonable document sizes; cap adversarial
    // memory pinning per thread.
    if len <= SCRATCH_RETAIN_MAX {
        CASCADE_SCRATCH.with(|s| *s.borrow_mut() = Some(scratch_buf));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use dom::parse_html;

    #[test]
    fn w154a_css_mime_type_gate() {
        assert!(is_css_mime_type("text/css"));
        assert!(is_css_mime_type("text/css; charset=utf-8"));
        assert!(is_css_mime_type("TEXT/CSS"));
        assert!(is_css_mime_type("  text/css  "));
        assert!(!is_css_mime_type("text/plain"));
        assert!(!is_css_mime_type("text/html"));
        assert!(!is_css_mime_type("application/octet-stream"));
        assert!(!is_css_mime_type("text/javascript"));
        assert!(!is_css_mime_type(""));
    }

    #[test]
    fn tokenizer_basic() {
        let mut t = Tokenizer::new("div { color: red; } /* c */");
        assert_eq!(t.next_token(), Some(Token::Ident("div".into())));
        assert_eq!(t.next_token(), Some(Token::LBrace));
        assert_eq!(t.next_token(), Some(Token::Ident("color".into())));
        assert_eq!(t.next_token(), Some(Token::Colon));
        assert_eq!(t.next_token(), Some(Token::Ident("red".into())));
        assert_eq!(t.next_token(), Some(Token::Semicolon));
        assert_eq!(t.next_token(), Some(Token::RBrace));
        assert_eq!(t.next_token(), None);
    }

    #[test]
    fn declarations_with_important() {
        let d = parse_declarations("width: 10px; color: blue !important; junk; : nope");
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].property, "width");
        assert_eq!(d[0].value, "10px");
        assert!(!d[0].important);
        assert!(d[1].important);
        assert_eq!(d[1].value, "blue");
    }

    #[test]
    fn selector_parse_and_specificity() {
        let sel = parse_selector("div.foo #bar > [data-x=1]").unwrap();
        assert_eq!(sel.parts.len(), 3);
        assert_eq!(sel.parts[2].0, Some(Combinator::Child));
        let spec = sel.specificity();
        assert_eq!(spec, (1, 2, 1)); // #bar, .foo+[data-x], div
    }

    #[test]
    fn selector_matching_descendant_and_child() {
        let doc = parse_html("<div class='a'><span id='s'><b></b></span></div>");
        let b = doc.query_selector_all("b").unwrap()[0];
        let sel = parse_selector("div.a b").unwrap();
        assert!(sel.matches(&doc, b));
        let child = parse_selector("div.a > b").unwrap();
        assert!(!child.matches(&doc, b));
        let child2 = parse_selector("span > b").unwrap();
        assert!(child2.matches(&doc, b));
    }

    #[test]
    fn stylesheet_parse_skips_at_rules() {
        let sheet = StyleSheet::parse("@media x { a { color: red } } p { margin: 0 }").unwrap();
        assert_eq!(sheet.rules.len(), 1);
    }

    #[test]
    fn cascade_specificity_and_order() {
        let doc = parse_html("<div id='x' class='y'></div>");
        let sheet = StyleSheet::parse(
            "div { color: red } .y { color: green } #x { color: blue } div.y { color: black }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let div = doc.get_element_by_id("x").unwrap();
        assert_eq!(styles[div.as_u32() as usize].get("color"), Some("blue"));
    }

    #[test]
    fn cascade_source_order_tiebreak() {
        let doc = parse_html("<div id='x'></div>");
        let sheet = StyleSheet::parse("#x { color: red } #x { color: green }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let div = doc.get_element_by_id("x").unwrap();
        assert_eq!(styles[div.as_u32() as usize].get("color"), Some("green"));
    }

    #[test]
    fn important_beats_inline_and_normal() {
        let doc = parse_html("<div id='x' style='color: pink; width: 5px'></div>");
        let sheet = StyleSheet::parse("#x { color: teal !important; height: 9px }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let div = doc.get_element_by_id("x").unwrap();
        let s = &styles[div.as_u32() as usize];
        assert_eq!(s.get("color"), Some("teal")); // important beats inline
        assert_eq!(s.get("width"), Some("5px")); // inline kept
        assert_eq!(s.get("height"), Some("9px"));
    }

    #[test]
    fn ua_display_defaults() {
        let doc = parse_html("<div><span></span><script></script></div>");
        let styles = compute_document_styles(&doc, &[]);
        let div = doc.query_selector_all("div").unwrap()[0];
        let span = doc.query_selector_all("span").unwrap()[0];
        let script = doc.query_selector_all("script").unwrap()[0];
        assert_eq!(styles[div.as_u32() as usize].display(), "block");
        assert_eq!(styles[span.as_u32() as usize].display(), "inline");
        assert_eq!(styles[script.as_u32() as usize].display(), "none");
    }

    // ---- KYVELIX-W84A: css-nesting --------------------------------------

    #[test]
    fn nesting_basic_desugar() {
        // `.a { color: red; .b { color: blue } }` → own rule + flattened `.a .b`.
        let sheet = StyleSheet::parse(".a { color: red; .b { color: blue } }").unwrap();
        assert_eq!(sheet.rules.len(), 2);
        assert_eq!(sheet.rules[0].selectors.len(), 1);
        assert_eq!(sheet.rules[0].declarations.len(), 1);
        assert_eq!(sheet.rules[0].declarations[0].property, "color");
        assert_eq!(sheet.rules[0].declarations[0].value, "red");
        assert_eq!(sheet.rules[1].declarations[0].value, "blue");
        let doc = parse_html("<div class='a'><span class='b'></span></div>");
        let span = doc.query_selector_all("span").unwrap()[0];
        let div = doc.query_selector_all("div").unwrap()[0];
        assert!(sheet.rules[1].selectors[0].matches(&doc, span));
        assert!(!sheet.rules[1].selectors[0].matches(&doc, div));
        // source order: parent first, nested second
        assert!(sheet.rules[0].order < sheet.rules[1].order);
    }

    #[test]
    fn nesting_amp_forms() {
        // `&.b` → `.a.b`; `> .b` → `.a > .b`; `& .b` → `.a .b`
        let sheet = StyleSheet::parse(".a { &.b { x: 1 } > .c { x: 2 } & .d { x: 3 } }").unwrap();
        assert_eq!(sheet.rules.len(), 4);
        let doc = parse_html("<div class='a b'><span class='c'></span><i class='d'></i></div>");
        let div = doc.query_selector_all("div").unwrap()[0];
        let span = doc.query_selector_all("span").unwrap()[0];
        let i = doc.query_selector_all("i").unwrap()[0];
        // &.b matches the div itself
        assert!(sheet.rules[1].selectors[0].matches(&doc, div));
        // > .c matches the span (child of .a)
        assert!(sheet.rules[2].selectors[0].matches(&doc, span));
        // & .d matches the i (descendant of .a)
        assert!(sheet.rules[3].selectors[0].matches(&doc, i));
        assert!(!sheet.rules[2].selectors[0].matches(&doc, i)); // not a child
    }

    #[test]
    fn nesting_parent_list_distributes() {
        // `.p, .q { .r { x: 1 } }` → parent rule + one nested rule whose
        // selector list is the desugared `.p .r, .q .r` (a parent list
        // distributes into the nested rule's selector list, like a top-level
        // comma list).
        let sheet = StyleSheet::parse(".p, .q { .r { x: 1 } }").unwrap();
        assert_eq!(sheet.rules.len(), 2);
        assert_eq!(sheet.rules[1].selectors.len(), 2);
        let doc = parse_html("<div class='p'><span class='r'></span></div><div class='q'><span class='r'></span></div>");
        let spans = doc.query_selector_all("span").unwrap();
        assert_eq!(spans.len(), 2);
        assert!(sheet.rules[1].selectors[0].matches(&doc, spans[0])); // .p .r
        assert!(sheet.rules[1].selectors[1].matches(&doc, spans[1])); // .q .r
        assert!(!sheet.rules[1].selectors[0].matches(&doc, spans[1]));
        assert!(!sheet.rules[1].selectors[1].matches(&doc, spans[0]));
    }

    #[test]
    fn nesting_deep_recursion() {
        // `.a { .b { .c { x: 1 } } }` → `.a .b .c`
        let sheet = StyleSheet::parse(".a { .b { .c { x: 1 } } }").unwrap();
        assert_eq!(sheet.rules.len(), 3);
        let doc = parse_html("<div class='a'><div class='b'><span class='c'></span></div></div>");
        let span = doc.query_selector_all("span").unwrap()[0];
        assert!(sheet.rules[2].selectors[0].matches(&doc, span));
        let b = doc.query_selector_all("div.b").unwrap()[0];
        assert!(!sheet.rules[2].selectors[0].matches(&doc, b));
    }

    #[test]
    fn nesting_toplevel_amp_dropped_and_atrules_skipped() {
        let sheet = StyleSheet::parse(
            "& { color: red } .ok { color: blue } .a { @media x { .b { x: 1 } } }",
        )
        .unwrap();
        // top-level `&` rule dropped; `.ok` kept; `.a` kept (its nested
        // @media block is skipped like top-level at-rules)
        assert_eq!(sheet.rules.len(), 2);
        assert_eq!(sheet.rules[0].declarations[0].value, "blue");
    }

    #[test]
    fn nesting_cascade_computed() {
        let doc = parse_html("<div class='a' id='x'><span class='b' id='s'></span></div>");
        let sheet = StyleSheet::parse(".a { color: red; .b { color: blue } }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let div = doc.get_element_by_id("x").unwrap();
        let span = doc.get_element_by_id("s").unwrap();
        assert_eq!(styles[div.as_u32() as usize].get("color"), Some("red"));
        assert_eq!(styles[span.as_u32() as usize].get("color"), Some("blue"));
    }

    #[test]
    fn nesting_specificity_includes_parent() {
        // desugared `.a .b` has specificity (0,2,0) — parent part counts.
        let sheet = StyleSheet::parse(".a { .b { color: blue } }").unwrap();
        let nested = &sheet.rules[1].selectors[0];
        assert_eq!(nested.specificity(), (0, 2, 0));
    }

    // ---- KYVELIX-W765A: :has() relative selectors --------------------------

    #[test]
    fn w765a_has_relative_forms() {
        let doc = parse_html(
            "<div id='list'><span id='l1'></span><p id='p1'></p><span id='l2'></span></div>\
             <div id='outer'><div class='a'><span class='b' id='s'></span></div></div>\
             <div id='d'><b></b></div><div id='d2'><span></span></div>\
             <div id='cb'><b></b></div><div id='ci'><i></i></div><div id='cs'><span></span></div>",
        );
        let id = |s: &str| doc.get_element_by_id(s).unwrap();
        let m = |sel: &str, n: NodeId| parse_selector(sel).unwrap().matches(&doc, n);
        // `+` relative: l1's next element sibling is a <p>; l2 has none.
        assert!(m("span:has(+ p)", id("l1")));
        assert!(!m("span:has(+ p)", id("l2")));
        // descendant chain inside :has().
        assert!(m("#outer:has(.a .b)", id("outer")));
        assert!(m("#outer:has(.b)", id("outer")));
        assert!(!m("#s:has(.a .b)", id("s")));
        // :has(:not(...)).
        assert!(m("#d:has(:not(span))", id("d")));
        assert!(!m("#d2:has(:not(span))", id("d2")));
        // comma list of relatives.
        assert!(m("#cb:has(> b, > i)", id("cb")));
        assert!(m("#ci:has(> b, > i)", id("ci")));
        assert!(!m("#cs:has(> b, > i)", id("cs")));
        // :has() nested in :is() / :where().
        let doc2 = parse_html("<div id='x'><img></div><div id='y'></div>");
        let x = doc2.get_element_by_id("x").unwrap();
        let y = doc2.get_element_by_id("y").unwrap();
        let m2 = |sel: &str, n: NodeId| parse_selector(sel).unwrap().matches(&doc2, n);
        assert!(m2("div:is(:has(> img), .nope)", x));
        assert!(!m2("div:is(:has(> img), .nope)", y));
        assert!(m2("div:where(:has(> img))", x));
    }

    #[test]
    fn w765a_has_specificity() {
        // :has() takes the specificity of its most specific argument.
        assert_eq!(parse_selector(":has(> img)").unwrap().specificity(), (0, 0, 1));
        assert_eq!(parse_selector(":has(#x)").unwrap().specificity(), (1, 0, 0));
        assert_eq!(
            parse_selector(":has(.a, #b)").unwrap().specificity(),
            (1, 0, 0)
        );
        // :where(:has(...)) contributes nothing; :is(:has(...)) counts.
        assert_eq!(
            parse_selector(":where(:has(#x))").unwrap().specificity(),
            (0, 0, 0)
        );
        assert_eq!(
            parse_selector(":is(:has(#x))").unwrap().specificity(),
            (1, 0, 0)
        );
    }

    // ---- KYVELIX-W765A: nesting pseudo preservation + nested at-rules ------

    #[test]
    fn w765a_nesting_pseudo_preserved() {
        let doc = parse_html("<div class='a' id='d1'></div><div class='a x' id='d2'></div>");
        let sheet =
            StyleSheet::parse(".a { &:hover { color: red } &:not(.x) { color: blue } }").unwrap();
        // The `&` compound's pseudos must survive desugaring.
        assert_eq!(sheet.rules[1].selectors[0].to_string(), ".a:hover");
        assert_eq!(sheet.rules[2].selectors[0].to_string(), ".a:not(.x)");
        let styles = compute_document_styles(&doc, &[sheet]);
        let d1 = doc.get_element_by_id("d1").unwrap();
        let d2 = doc.get_element_by_id("d2").unwrap();
        // `:hover` never matches statically, so no element gets red.
        assert_eq!(styles[d1.as_u32() as usize].get("color"), Some("blue"));
        assert_eq!(styles[d2.as_u32() as usize].get("color"), None);
    }

    #[test]
    fn w765a_nesting_at_media() {
        let doc = parse_html("<div class='a' id='d'><span class='b' id='s'></span></div>");
        let sheet = StyleSheet::parse(
            ".a { color: red; @media (min-width: 600px) { color: blue; .b { color: green } } \
             @media (min-width: 5000px) { color: black } }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let d = doc.get_element_by_id("d").unwrap();
        let s = doc.get_element_by_id("s").unwrap();
        // matching @media: its declaration wins over the earlier one.
        assert_eq!(styles[d.as_u32() as usize].get("color"), Some("blue"));
        // its nested `.b` desugared to `.a .b`.
        assert_eq!(styles[s.as_u32() as usize].get("color"), Some("green"));
        // the non-matching @media never applied.
        assert_ne!(styles[d.as_u32() as usize].get("color"), Some("black"));
    }

    // ---- KYVELIX-W765A: container queries ---------------------------------

    fn rule_color(sheet: &StyleSheet, sel_index: usize) -> Option<String> {
        sheet.rules.get(sel_index).and_then(|r| {
            r.declarations
                .iter()
                .find(|d| d.property == "color")
                .map(|d| d.value.clone())
        })
    }

    #[test]
    fn w765a_container_basic() {
        let sheet = StyleSheet::parse(
            "@container (min-width: 600px) { .a { color: red } }\
             @container (min-width: 5000px) { .b { color: blue } }\
             @container (width > 100px) { .c { color: green } }",
        )
        .unwrap();
        // .a applies (stub 1280 >= 600); .b does not (5000 > 1280); .c applies.
        let doc = parse_html("<i class='a'></i><i class='b'></i><i class='c'></i>");
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.query_selector_all("i.a").unwrap()[0];
        let b = doc.query_selector_all("i.b").unwrap()[0];
        let c = doc.query_selector_all("i.c").unwrap()[0];
        assert_eq!(styles[a.as_u32() as usize].get("color"), Some("red"));
        assert_eq!(styles[b.as_u32() as usize].get("color"), None);
        assert_eq!(styles[c.as_u32() as usize].get("color"), Some("green"));
    }

    #[test]
    fn w765a_container_named_and_logic() {
        let sheet = StyleSheet::parse(
            "@container card (min-width: 600px) and (max-width: 2000px) { .a { color: red } }\
             @container (min-width: 5000px) or (min-width: 100px) { .b { color: blue } }\
             @container not (min-width: 5000px) { .c { color: green } }\
             @container (inline-size > 500px) { .d { color: teal } }",
        )
        .unwrap();
        let doc =
            parse_html("<i class='a'></i><i class='b'></i><i class='c'></i><i class='d'></i>");
        let styles = compute_document_styles(&doc, &[sheet]);
        for (cls, want) in [("a", "red"), ("b", "blue"), ("c", "green"), ("d", "teal")] {
            let n = doc.query_selector_all(&format!("i.{cls}")).unwrap()[0];
            assert_eq!(
                styles[n.as_u32() as usize].get("color"),
                Some(want),
                "container .{cls}"
            );
        }
    }

    #[test]
    fn w765a_container_unsupported_fails_open() {
        // Unsupported conditions must not apply (and must never panic).
        let sheet = StyleSheet::parse(
            "@container style(--x: 1) { .a { color: red } }\
             @container (min-width: 600px) and (bogus-feature: 1) { .b { color: blue } }\
             @container { .c { color: green } }",
        )
        .unwrap();
        let doc = parse_html("<i class='a'></i><i class='b'></i><i class='c'></i>");
        let styles = compute_document_styles(&doc, &[sheet]);
        for cls in ["a", "b", "c"] {
            let n = doc.query_selector_all(&format!("i.{cls}")).unwrap()[0];
            assert_eq!(
                styles[n.as_u32() as usize].get("color"),
                None,
                "unsupported container .{cls} must not apply"
            );
        }
    }

    #[test]
    fn w765a_container_nested_and_toplevel() {
        // Top-level @container flattens its rules; a nested @container inside a
        // style rule applies to that rule.
        let sheet = StyleSheet::parse(
            "@container (min-width: 600px) { .a { color: red } \
             .b { @container (min-width: 100px) { color: blue } } }",
        )
        .unwrap();
        let doc = parse_html("<i class='a'></i><i class='b'></i>");
        let styles = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let a = doc.query_selector_all("i.a").unwrap()[0];
        let b = doc.query_selector_all("i.b").unwrap()[0];
        assert_eq!(styles[a.as_u32() as usize].get("color"), Some("red"));
        assert_eq!(styles[b.as_u32() as usize].get("color"), Some("blue"));
        // rule_color is a small sanity check that declarations landed on the
        // expected rule (not a synthetic/parallel rule object).
        assert_eq!(rule_color(&sheet, 0).as_deref(), Some("red"));
    }

    // ---- KYVELIX-W88C: WPT css/cssom-derived conformance ------------------
    // Ported from the vendored corpus (third_party/wpt/css/cssom). These
    // exercise the css crate directly: the live engine's CSSOM surface is
    // prelude.js (see report), so the cases are re-expressed against the
    // crate API.

    /// css/cssom/selectorSerialize.html — selectorText canonical form.
    #[test]
    fn wpt_selector_serialize_canonical() {
        let cases = [
            ("*", "*"),
            (" * ", "*"),
            ("div", "div"),
            (" div ", "div"),
            (".class", ".class"),
            (" .class    ", ".class"),
            ("#id", "#id"),
            ("     #id ", "#id"),
            (":hover", ":hover"),
            ("    :hover    ", ":hover"),
            (":not( abc )", ":not(abc)"),
            (":not(  .head )", ":not(.head)"),
            (":not(  #head   )", ":not(#head)"),
            (":not(  :hover   )", ":not(:hover)"),
            // An+B canonicalization (run_tests_on_anplusb_selector).
            (":nth-child( even   )", ":nth-child(2n)"),
            (":nth-child(   odd )", ":nth-child(2n+1)"),
            (":nth-child( +10  )", ":nth-child(10)"),
            (":nth-child(   -10 )", ":nth-child(-10)"),
            (":nth-child( +4n  )", ":nth-child(4n)"),
            (":nth-child( -3n   )", ":nth-child(-3n)"),
            (":nth-child( 1n + 5  )", ":nth-child(n+5)"),
            (":nth-child( -1n +     5 )", ":nth-child(-n+5)"),
            (":nth-child( -1n     - 5 )", ":nth-child(-n-5)"),
            (":nth-child(  3n - 0)", ":nth-child(3n)"),
            (":nth-child(  1n - 0)", ":nth-child(n)"),
            (":nth-of-type(2n+1)", ":nth-of-type(2n+1)"),
            (":nth-last-of-type( odd )", ":nth-last-of-type(2n+1)"),
            // Combinators serialize with surrounding spaces.
            ("a b", "a b"),
            ("a > b", "a > b"),
            ("a+b", "a + b"),
            ("a~b", "a ~ b"),
            (".a > .b + .c", ".a > .b + .c"),
            // A universal selector alongside other simple selectors is
            // dropped (CSSOM-1 §5.2).
            ("*.foo", ".foo"),
            ("*#x", "#x"),
            // Pseudo-element serializes on the last part.
            ("a::before", "a::before"),
            (":before", "::before"),
            ("div::part(x)", "div::part(x)"),
            // Functional pseudo-classes round-trip their argument lists.
            (":is(a, .b)", ":is(a, .b)"),
            (":where(  a ,b )", ":where(a, b)"),
            (":has(> img)", ":has(> img)"),
        ];
        for (src, want) in cases {
            let sel = parse_selector(src).unwrap_or_else(|e| panic!("{src}: {e}"));
            assert_eq!(sel.to_string(), want, "serialize {src:?}");
        }
    }

    /// css/cssom/selectorSerialize.html — StyleRule::selector_text() is the
    /// CSSOM `selectorText` (comma-separated group serialization).
    #[test]
    fn wpt_style_rule_selector_text() {
        let sheet = StyleSheet::parse("a, div > .b { color: red }").unwrap();
        assert_eq!(sheet.rules[0].selector_text(), "a, div > .b");
    }

    /// Sibling combinators parse and match (the parser only knew `>`; the
    /// matching side for `+`/`~` existed but was unreachable).
    #[test]
    fn wpt_sibling_combinators() {
        let doc = parse_html("<ul><li id='a'></li><li id='b'></li><li id='c'></li></ul>");
        let a = doc.get_element_by_id("a").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let c = doc.get_element_by_id("c").unwrap();
        let next = parse_selector("#a + li").unwrap();
        assert!(next.matches(&doc, b));
        assert!(!next.matches(&doc, c));
        let sub = parse_selector("#a ~ li").unwrap();
        assert!(sub.matches(&doc, b));
        assert!(sub.matches(&doc, c));
        assert!(!sub.matches(&doc, a));
        // `+`/`~` are only combinators at top level: `[a~=b]` still parses
        // as an attribute selector.
        let attr = parse_selector("[data-x~=y]").unwrap();
        assert_eq!(attr.parts[0].1.attrs[0].op, Some(AttrOp::Includes));
        // A trailing combinator with no compound is an error.
        assert!(parse_selector("a >").is_err());
        assert!(parse_selector("a +").is_err());
    }

    /// Structural pseudo-classes (none of these parsed before W88C).
    #[test]
    fn wpt_structural_pseudo_classes() {
        let doc = parse_html(
            "<div><p id='p1'></p><p id='p2'></p><span id='s1'></span><p id='p3'></p></div>",
        );
        let p1 = doc.get_element_by_id("p1").unwrap();
        let p2 = doc.get_element_by_id("p2").unwrap();
        let s1 = doc.get_element_by_id("s1").unwrap();
        let p3 = doc.get_element_by_id("p3").unwrap();
        let m = |sel: &str, id: NodeId| parse_selector(sel).unwrap().matches(&doc, id);
        // :nth-child (1-based among element siblings; 4 children total).
        assert!(m(":nth-child(1)", p1));
        // odd = p1(1) and s1(3); p2(2) and p3(4) are even.
        assert!(m(":nth-child(odd)", p1) && m(":nth-child(odd)", s1));
        assert!(!m(":nth-child(odd)", p2) && !m(":nth-child(odd)", p3));
        assert!(m(":nth-child(2n)", p2) && m(":nth-child(2n)", p3));
        assert!(m(":nth-child(n+3)", s1) && m(":nth-child(n+3)", p3));
        assert!(!m(":nth-child(n+3)", p2));
        assert!(m(":nth-child(-n+2)", p1) && m(":nth-child(-n+2)", p2));
        assert!(!m(":nth-child(-n+2)", s1));
        // :nth-last-child counts from the end.
        assert!(m(":nth-last-child(1)", p3));
        assert!(m(":nth-last-child(2)", s1));
        // :first-child / :last-child / :only-child.
        assert!(m(":first-child", p1) && !m(":first-child", p2));
        assert!(m(":last-child", p3) && !m(":last-child", s1));
        assert!(!m(":only-child", p1));
        // :nth-of-type counts among same-tag siblings (3 <p> + 1 <span>).
        assert!(m(":nth-of-type(1)", p1) && m(":nth-of-type(1)", s1));
        assert!(m(":nth-of-type(2)", p2));
        assert!(m(":nth-of-type(3)", p3));
        assert!(!m(":nth-of-type(3)", s1));
        assert!(m(":nth-last-of-type(1)", p3));
        assert!(m(":first-of-type", p1) && m(":first-of-type", s1));
        assert!(m(":last-of-type", p3) && m(":last-of-type", s1));
        assert!(!m(":only-of-type", p1));
        // :root / :empty.
        let html = parse_html("<html><body></body></html>");
        let root = html.query_selector_all("html").unwrap()[0];
        assert!(parse_selector(":root").unwrap().matches(&html, root));
        let body = html.query_selector_all("body").unwrap()[0];
        assert!(parse_selector(":empty").unwrap().matches(&html, body));
    }

    /// `:is()` / `:where()` / `:not()` / `:has()` matching + specificity.
    #[test]
    fn wpt_functional_pseudo_classes() {
        let doc = parse_html(
            "<div class='a'><span id='s'></span><img id='i' src='x'><b id='b'></b></div>",
        );
        let s = doc.get_element_by_id("s").unwrap();
        let i = doc.get_element_by_id("i").unwrap();
        let b = doc.get_element_by_id("b").unwrap();
        let div = doc.query_selector_all("div").unwrap()[0];
        let m = |sel: &str, id: NodeId| parse_selector(sel).unwrap().matches(&doc, id);
        assert!(m(":is(span, b)", s) && m(":is(span, b)", b) && !m(":is(span, b)", i));
        assert!(m(":where(.a)", div));
        assert!(m(":not(span)", i) && !m(":not(span)", s));
        // :has() with a relative (child) selector.
        assert!(m("div:has(> img)", div));
        assert!(!m("div:has(> b)", div) == false); // has(> b) is true
        assert!(m("div:has(img)", div));
        assert!(!m("span:has(img)", s));
        // Specificity: :is() takes its most specific argument, :where()
        // contributes nothing (selectors-4 §17).
        assert_eq!(
            parse_selector(":is(#a, .b)").unwrap().specificity(),
            (1, 0, 0)
        );
        assert_eq!(
            parse_selector(":where(#a, .b)").unwrap().specificity(),
            (0, 0, 0)
        );
        assert_eq!(parse_selector(":not(.a)").unwrap().specificity(), (0, 1, 0));
        assert_eq!(parse_selector(":hover").unwrap().specificity(), (0, 1, 0));
        assert_eq!(
            parse_selector(":nth-child(2n+1)").unwrap().specificity(),
            (0, 1, 0)
        );
        // Dynamic pseudo-classes parse but never match in a static cascade.
        assert!(!m(":hover", s));
        assert!(!m("a:focus", s));
        // Unknown pseudo-classes are invalid (rule dropped, not silently
        // kept) — mirrors WPT invalid-pseudo-elements.html strictness.
        assert!(parse_selector(":not-a-real-pseudo").is_err());
    }

    /// css/cssom/invalid-pseudo-elements.html — a rule whose selector carries
    /// a pseudo-element is dropped from the cascade (it matches no element).
    #[test]
    fn wpt_pseudo_element_rules_dropped() {
        let doc = parse_html("<style>::before { color: red } ::part(x) { color: blue } div { color: green }</style><div id='d'></div>");
        let sheet = StyleSheet::parse(
            "::before { color: red } ::part(x) { color: blue } div { color: green }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let d = doc.get_element_by_id("d").unwrap();
        assert_eq!(styles[d.as_u32() as usize].get("color"), Some("green"));
        // The pseudo-element rules still parse (they are not syntax errors),
        // they simply never match.
        assert_eq!(sheet.rules.len(), 3);
        assert_eq!(sheet.rules[0].selectors[0].to_string(), "::before");
    }

    /// Attribute selector operators and the case-sensitivity flag.
    #[test]
    fn wpt_attribute_selectors() {
        let doc =
            parse_html("<a id='x' href='http://e.com/p' title='hello world' lang='en-US'></a>");
        let a = doc.query_selector_all("a").unwrap()[0];
        let m = |sel: &str| parse_selector(sel).unwrap().matches(&doc, a);
        // Existence.
        assert!(m("[href]"));
        assert!(!m("[missing]"));
        // Equals.
        assert!(m("[href='http://e.com/p']"));
        assert!(m("[href=\"http://e.com/p\"]"));
        assert!(!m("[href='http://e.com']"));
        // Whitespace around the operator is allowed.
        assert!(m("[ href = 'http://e.com/p' ]"));
        // Includes (~=): whitespace-separated word.
        assert!(m("[title~='world']"));
        assert!(m("[title~='hello']"));
        assert!(!m("[title~='hell']"));
        // DashMatch (|=): equal or followed by '-'.
        assert!(m("[lang|='en']"));
        assert!(m("[lang|='en-US']"));
        assert!(!m("[lang|='e']"));
        // Prefix / suffix / substring.
        assert!(m("[href^='http']"));
        assert!(!m("[href^='ftp']"));
        assert!(m("[href$='/p']"));
        assert!(!m("[href$='.p']"));
        assert!(m("[href*='e.com']"));
        assert!(!m("[href*='e.org']"));
        // Case-sensitivity flag.
        assert!(m("[href='HTTP://E.COM/P' i]"));
        assert!(!m("[href='HTTP://E.COM/P']"));
        assert!(m("[title~='WORLD' i]"));
        // `s` flag is the default (case-sensitive) and parses.
        assert!(m("[title~='world' s]"));
        // An unquoted value must be an ident.
        assert!(m("[title=hello]") == false); // 'hello world' != 'hello'
                                              // Attribute names are ASCII-case-insensitive in HTML.
        assert!(m("[HREF]"));
        // Specificity: an attribute selector counts as one class.
        assert_eq!(parse_selector("[href]").unwrap().specificity(), (0, 1, 0));
        assert_eq!(parse_selector("a[href]").unwrap().specificity(), (0, 1, 1));
    }

    // -----------------------------------------------------------------------
    // KYVELIX-W88C: CSSOM declaration blocks / value serialization
    // -----------------------------------------------------------------------

    /// WPT style-attr-stray-braces.tentative.html — a stray `}`, `{` or
    /// at-keyword at the start of a declaration discards the rest of that
    /// declaration (up to the next `;` / the end of the at-rule) instead of
    /// terminating the block.
    #[test]
    fn wpt_style_attr_stray_braces() {
        let cases = [
            ("}color: red", ""),
            ("} color: red; z-index: 1", "z-index: 1;"),
            ("}; z-index: 1", "z-index: 1;"),
            ("z-index: 1; }color: red", "z-index: 1;"),
            ("z-index: 1; }", "z-index: 1;"),
            ("{}color: red", ""),
            ("{}color: red; z-index: 1", "z-index: 1;"),
            ("@foo{}z-index: 1", "z-index: 1;"),
        ];
        for (input, expected) in cases {
            assert_eq!(
                serialize_declaration_block(&parse_declarations(input)),
                expected,
                "style attribute: {input}"
            );
        }
        // A statement at-rule (no block) ends at the next `;`.
        assert_eq!(
            serialize_declaration_block(&parse_declarations("@import url(x); color: red")),
            "color: red;"
        );
        // An unterminated at-rule block swallows the rest of the block.
        assert_eq!(
            serialize_declaration_block(&parse_declarations("@foo{ color: red")),
            ""
        );
    }

    /// WPT cssstyledeclaration-csstext-final-delimiter.html,
    /// serialization-CSSDeclaration-with-important.html and
    /// css-style-attr-decl-block.html — declaration block serialization.
    #[test]
    fn wpt_declaration_block_serialization() {
        // Zero / one / two declarations.
        assert_eq!(serialize_declaration_block(&[]), "");
        assert_eq!(
            serialize_declaration_block(&parse_declarations("left: 10px")),
            "left: 10px;"
        );
        assert_eq!(
            serialize_declaration_block(&parse_declarations("left: 10px; right: 20px")),
            "left: 10px; right: 20px;"
        );
        // Source order is preserved (no alphabetical sorting).
        assert_eq!(
            serialize_declaration_block(&parse_declarations(
                "font-weight: bold; color: red; font-size: 10pt"
            )),
            "font-weight: bold; color: red; font-size: 10pt;"
        );
        // Whitespace around values is trimmed.
        assert_eq!(
            serialize_declaration_block(&parse_declarations("color:   red;  font-size: 10pt   ")),
            "color: red; font-size: 10pt;"
        );
        // `!important` is normalized (whitespace between `!` and `important`
        // is accepted on input and dropped on output).
        assert_eq!(
            serialize_declaration_block(&parse_declarations("display: inline !important")),
            "display: inline !important;"
        );
        assert_eq!(
            serialize_declaration_block(&parse_declarations(
                "background-color: blue !important; color: red ! important"
            )),
            "background-color: blue !important; color: red !important;"
        );
        // A trailing invalid declaration is dropped, the valid one survives.
        assert_eq!(
            serialize_declaration_block(&parse_declarations("z-index: 50; invalid")),
            "z-index: 50;"
        );
        // A declaration without a value is dropped.
        assert_eq!(
            serialize_declaration_block(&parse_declarations("color:")),
            ""
        );
        // Property names are ASCII-case-insensitive; values keep their case.
        let decls = parse_declarations("COLOR: RED");
        assert_eq!(decls[0].property, "color");
        assert_eq!(decls[0].value, "RED");
    }

    /// WPT functional-values-comma.html + serialize-whitespace.html — commas
    /// are followed by exactly one space and whitespace runs collapse.
    #[test]
    fn wpt_value_serialization_commas() {
        let cases = [
            ("color", "rgb(255,255,255)", "rgb(255, 255, 255)"),
            ("color", "rgba(0,0,0,0.5)", "rgba(0, 0, 0, 0.5)"),
            ("color", "rgb(255, 255, 255)", "rgb(255, 255, 255)"),
            ("padding", "clamp(10px,20%,3em)", "clamp(10px, 20%, 3em)"),
            ("width", "min(50%,100px)", "min(50%, 100px)"),
            ("width", "min(50%,  100px)", "min(50%, 100px)"),
            (
                "background-image",
                "linear-gradient(to right,red,blue)",
                "linear-gradient(to right, red, blue)",
            ),
            (
                "transform",
                "translate(calc(10%), 10%)",
                "translate(calc(10%), 10%)",
            ),
            (
                "transform",
                "translate(  calc(10%) ,   10%  )",
                "translate(calc(10%), 10%)",
            ),
            ("font", "var(--a)", "var(--a)"),
        ];
        for (property, input, expected) in cases {
            let decls = parse_declarations(&format!("{property}: {input}"));
            assert_eq!(decls.len(), 1, "{property}: {input}");
            assert_eq!(
                decls[0].to_css(),
                format!("{property}: {expected}"),
                "{input}"
            );
        }
    }

    /// WPT serialize-values.html — the number / string / url normalizations
    /// the serializer implements (property-specific serializations such as
    /// font-family unquoting are out of scope).
    #[test]
    fn wpt_value_serialization_numbers() {
        let cases = [
            ("width", ".5%", "0.5%"),
            ("width", "-.5%", "-0.5%"),
            ("width", ".1em", "0.1em"),
            ("width", "-.1em", "-0.1em"),
            ("margin-left", "-0px", "0px"),
            ("z-index", "-0", "0"),
            ("z-index", "+5", "5"),
            ("z-index", "5.0", "5"),
            ("z-index", "0.50", "0.5"),
            ("z-index", "101", "101"),
            ("z-index", "-5123", "-5123"),
            ("z-index", "0.9", "0.9"),
            ("z-index", "-0.09", "-0.09"),
            ("color", "rgb(50, 75, 100)", "rgb(50, 75, 100)"),
            ("color", "rgba(5, 7, 10, 0.5)", "rgba(5, 7, 10, 0.5)"),
            (
                "clip",
                "rect(1em, auto, 0.5px, 2000em)",
                "rect(1em, auto, 0.5px, 2000em)",
            ),
            ("content", "counter(par-num)", "counter(par-num)"),
            ("content", "'string'", "\"string\""),
            (
                "background-image",
                "url(\"http://localhost/\")",
                "url(\"http://localhost/\")",
            ),
            (
                "background-image",
                "url(http://localhost/)",
                "url(\"http://localhost/\")",
            ),
            ("background-image", "url( ./a.png )", "url(\"./a.png\")"),
            ("color", "black", "black"),
            ("color", "red", "red"),
            ("color", "transparent", "transparent"),
            ("color", "currentcolor", "currentcolor"),
            ("color", "#fff", "#fff"),
            ("width", "calc(100% - 10px)", "calc(100% - 10px)"),
        ];
        for (property, input, expected) in cases {
            let decls = parse_declarations(&format!("{property}: {input}"));
            assert_eq!(decls.len(), 1, "{property}: {input}");
            assert_eq!(
                decls[0].to_css(),
                format!("{property}: {expected}"),
                "{input}"
            );
        }
        // Custom property values are preserved verbatim (after the block parser's
        // outer trim) — no whitespace collapsing, no comma spacing.
        let decls = parse_declarations("--x:  .5%  rgb( 1 , 2 )  ");
        assert_eq!(decls[0].to_css(), "--x: .5%  rgb( 1 , 2 )");
    }

    /// WPT variable-names.html — custom property names are unescaped on parse
    /// and re-escaped on serialization, so the round-trip is stable.
    #[test]
    fn wpt_custom_property_names() {
        // (unescaped name, escaped source form).
        let cases = [
            ("--a", "--a"),
            ("--a;b", "--a\\;b"),
            ("---", "---"),
            ("--\\", "--\\\\"),
            ("--ab", "--\\61 b"),
            ("--0", "--\\30 "),
        ];
        for (name, escaped) in cases {
            let decls = parse_declarations(&format!("{escaped}:value"));
            assert_eq!(decls.len(), 1, "{escaped}");
            assert_eq!(decls[0].property, name, "name from {escaped}");
            assert_eq!(decls[0].value, "value");
            // Re-feeding the serialized declaration yields the same name.
            let again = parse_declarations(&decls[0].to_css());
            assert_eq!(again.len(), 1, "refeed {escaped}");
            assert_eq!(again[0].property, name, "refed name from {escaped}");
            assert_eq!(again[0].value, "value");
        }
        // An escaped colon is part of the name, not a separator.
        let decls = parse_declarations("--a\\:b: value");
        assert_eq!(decls.len(), 1);
        assert_eq!(decls[0].property, "--a:b");
        // Standard property names are still case-folded after unescaping.
        let decls = parse_declarations("COLOR: red");
        assert_eq!(decls[0].property, "color");
    }

    /// WPT MediaList-parsing.html — media query list parsing and
    /// normalization (the MediaList *API* surface lives in prelude.js).
    #[test]
    fn wpt_media_list_parsing() {
        let m = |text: &str| MediaQueryList::parse(text);
        // A single type.
        assert_eq!(m("screen").media_text(), "screen");
        assert_eq!(m("screen").queries.len(), 1);
        // Media types are lowercased.
        assert_eq!(m("SCREEN").media_text(), "screen");
        // Whitespace around commas is trimmed, internal runs collapse.
        assert_eq!(m("  screen  ,  print  ").media_text(), "screen, print");
        assert_eq!(m("  screen  ,  print  ").queries.len(), 2);
        assert_eq!(m("NOT  PRINT").media_text(), "not print");
        // An empty list has no queries and serializes to the empty string.
        assert!(m("").is_empty());
        assert_eq!(m("").media_text(), "");
        assert!(m("   ").is_empty());
        // Unparseable queries become `not all`.
        let list = m("screen, bad$, print");
        assert_eq!(list.queries.len(), 3);
        assert_eq!(list.media_text(), "screen, not all, print");
        assert_eq!(m("bad$").media_text(), "not all");
        // Order and duplicates are preserved.
        assert_eq!(
            m("print, screen, print").media_text(),
            "print, screen, print"
        );
    }

    /// WPT serialize-media-rule.html + mediaquery-sort-dedup.html — media
    /// query serialization: no sorting, no de-duplication, `all` omitted only
    /// when unqualified and features follow.
    #[test]
    fn wpt_media_query_serialization() {
        let css = |media: &str| serialize_media_rule(&MediaQueryList::parse(media));
        // Empty list.
        assert_eq!(css(""), "@media  {\n}");
        // Type, no features: `all` is kept.
        assert_eq!(css("all"), "@media all {\n}");
        assert_eq!(css("print"), "@media print {\n}");
        assert_eq!(css("aLL"), "@media all {\n}");
        assert_eq!(css("pRiNt"), "@media print {\n}");
        // Negated `all` is kept.
        assert_eq!(css("not all"), "@media not all {\n}");
        assert_eq!(css("not print"), "@media not print {\n}");
        // Unqualified `all` with features is omitted.
        assert_eq!(css("all and (color)"), "@media (color) {\n}");
        assert_eq!(
            css("not all and (color)"),
            "@media not all and (color) {\n}"
        );
        // Feature names are lowercased.
        assert_eq!(css("screen and (Color)"), "@media screen and (color) {\n}");
        assert_eq!(css("screen and (cOLor)"), "@media screen and (color) {\n}");
        // Overspecified features are preserved verbatim.
        assert_eq!(
            css("print and (max-width: 23px) and (max-width: 45px)"),
            "@media print and (max-width: 23px) and (max-width: 45px) {\n}"
        );
        // No lexicographical sorting of features.
        assert_eq!(
            css("screen and (max-width: 0px) and (color)"),
            "@media screen and (max-width: 0px) and (color) {\n}"
        );
        assert_eq!(
            css("screen and (color) and (max-width: 0px)"),
            "@media screen and (color) and (max-width: 0px) {\n}"
        );
        // A query list keeps its order.
        assert_eq!(
            css("screen and (max-width: 0px), screen and (color)"),
            "@media screen and (max-width: 0px), screen and (color) {\n}"
        );
        // Feature values are normalized (one space after the colon).
        assert_eq!(
            css("screen and (max-width:10px)"),
            "@media screen and (max-width: 10px) {\n}"
        );
        // `mediaText` of a leading-feature query.
        assert_eq!(
            MediaQueryList::parse("(min-width: 10px) and (min-height: 10px)").media_text(),
            "(min-width: 10px) and (min-height: 10px)"
        );
        // Not de-duplicated.
        assert_eq!(
            MediaQueryList::parse("(color) and (color)").media_text(),
            "(color) and (color)"
        );
    }

    /// WPT CSS-supports.html — `CSS.supports(property, value)` and
    /// `CSS.supports(conditionText)`.
    #[test]
    fn wpt_css_supports() {
        let s = |p: &str, v: &str| supports_property_value(p, v);
        let c = |t: &str| supports_condition(t);
        // Valid property/value pairs.
        assert!(s("color", "red"));
        assert!(s("display", "block"));
        assert!(s("margin", "10px 20px"));
        assert!(s("--my-custom-color", "blue"));
        // Invalid ones.
        assert!(!s("not-a-real-property", "red"));
        assert!(!s("color", "rainbow"));
        assert!(!s("display", "10px"));
        // Edge cases.
        assert!(!s("  color  ", "red"));
        assert!(s("color", "  red  "));
        assert!(!s("color", ""));
        assert!(!s("", "red"));
        // Condition text with parentheses.
        assert!(c("(color: red)"));
        assert!(!c("(color: rainbow)"));
        assert!(!c("(not-a-real-property: red)"));
        // Logical operators (case-insensitive).
        assert!(c("not (color: rainbow)"));
        assert!(c("(color: red) and (display: block)"));
        assert!(c("(color: red) or (not-a-real-property: red)"));
        assert!(c("NOT (color: rainbow)"));
        assert!(!c("(color: red) and (not-a-real-property: red)"));
        // Truncated input is false.
        assert!(!c("not"));
        assert!(!c("(color: red) and"));
        assert!(!c("(color: red) or"));
        assert!(!c(""));
        assert!(!c(";"));
        // A bare declaration is a valid condition.
        assert!(c("color: red"));
        assert!(!c("not-a-real-property: red"));
        // Nested conditions.
        assert!(c("(not (color: rainbow))"));
        assert!(c("((color: red))"));
        // Global keywords and math functions.
        assert!(s("font", "revert"));
        assert!(s("width", "min(100px, 50%)"));
        assert!(s("margin", "10px"));
        assert!(!s("margin-top", "!invalid"));
        // A few more per-property grammars.
        assert!(s("width", "auto"));
        // `width` takes a single value (Chrome 131 rejects `10px 20px`).
        assert!(!s("width", "10px 20px"));
        assert!(s("width", "min-content"));
        assert!(!s("width", "none"));
        assert!(!s("width", "red"));
        assert!(s("position", "absolute"));
        assert!(!s("position", "10px"));
        assert!(s("font-weight", "bold"));
        assert!(s("font-weight", "700"));
        assert!(!s("font-weight", "bolderish"));
        assert!(s("border-top-style", "dashed"));
        assert!(!s("border-top-style", "thick"));
        assert!(s("z-index", "auto"));
        assert!(s("z-index", "3"));
        assert!(!s("z-index", "3.5"));
    }

    /// WPT getComputedStyle-important.html — `!important` in a stylesheet
    /// beats a later non-important rule and an inline style.
    #[test]
    fn wpt_cascade_important() {
        // Stylesheet !important overrides the inline style.
        let doc = parse_html("<div id='testElement' style='display: block;'></div>");
        let sheet = StyleSheet::parse("#testElement { display: none !important; }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let el = doc.query_selector_all("#testElement").unwrap()[0];
        assert_eq!(styles[el.as_u32() as usize].display(), "none");

        // A later non-important rule does not override an earlier
        // !important rule.
        let doc = parse_html("<div id='e2'></div>");
        let sheet =
            StyleSheet::parse("#e2 { display: none !important; } #e2 { display: inline-block; }")
                .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let el = doc.query_selector_all("#e2").unwrap()[0];
        assert_eq!(styles[el.as_u32() as usize].display(), "none");
    }

    /// Chrome 131 system colors — the CreepJS `hasKnownBgColor` regression.
    ///
    /// Real Chrome 131 headless resolves `ActiveText` to `rgb(0, 0, 238)`
    /// (the same blue as `LinkText`/`VisitedText`), **not** `rgb(255, 0, 0)`.
    /// A wrong value here makes CreepJS's "known background color" probe
    /// succeed, which is a headless signal.
    #[test]
    fn system_colors_match_chrome131() {
        // The regression itself.
        assert_eq!(system_color_rgb("ActiveText"), Some((0, 0, 238, 255)));
        assert_eq!(system_color_rgb("activetext"), Some((0, 0, 238, 255)));
        assert_eq!(system_color_rgb("ACTIVETEXT"), Some((0, 0, 238, 255)));
        assert_eq!(system_color_rgb("LinkText"), Some((0, 0, 238, 255)));
        assert_eq!(system_color_rgb("VisitedText"), Some((0, 0, 238, 255)));
        // Opaque neutrals.
        assert_eq!(system_color_rgb("Canvas"), Some((255, 255, 255, 255)));
        assert_eq!(system_color_rgb("CanvasText"), Some((0, 0, 0, 255)));
        assert_eq!(system_color_rgb("ButtonFace"), Some((239, 239, 239, 255)));
        assert_eq!(system_color_rgb("GrayText"), Some((128, 128, 128, 255)));
        // Chrome-specific values that differ from the CSS2 defaults.
        assert_eq!(system_color_rgb("Highlight"), Some((0, 65, 198, 204)));
        assert_eq!(system_color_rgb("SelectedItem"), Some((25, 103, 210, 255)));
        assert_eq!(system_color_rgb("Mark"), Some((255, 255, 0, 255)));
        // Fully transparent.
        assert_eq!(system_color_rgb("AccentColor"), Some((0, 0, 0, 0)));
        assert_eq!(system_color_rgb("AccentColorText"), Some((0, 0, 0, 0)));
        // Not a system color.
        assert_eq!(system_color_rgb("rainbow"), None);
        assert_eq!(system_color_rgb(""), None);
        // Every entry is lowercase and unique.
        let mut names: Vec<&str> = SYSTEM_COLORS.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        assert_eq!(names.len(), SYSTEM_COLORS.len());
        for (n, _) in SYSTEM_COLORS {
            assert_eq!(*n, n.to_ascii_lowercase());
        }
        // System colors are valid `<color>` values for `CSS.supports`.
        for (n, _) in SYSTEM_COLORS {
            assert!(supports_property_value("color", n), "{n}");
        }
    }

    /// Chrome 131 `<color>` grammar — `CSS.supports("color", …)`.
    #[test]
    fn color_grammar_matches_chrome131() {
        let s = |v: &str| supports_property_value("color", v);
        // Named / hex.
        assert!(s("red"));
        assert!(s("transparent"));
        assert!(s("currentColor"));
        assert!(s("#abc"));
        assert!(s("#abcd"));
        assert!(s("#aabbcc"));
        assert!(s("#aabbccdd"));
        assert!(!s("#abcde"));
        assert!(!s("#aabbccd"));
        // Legacy comma syntax.
        assert!(s("rgb(1, 2, 3)"));
        assert!(s("rgba(1, 2, 3, 0.5)"));
        assert!(s("hsl(120, 50%, 50%)"));
        // Modern space syntax.
        assert!(s("rgb(1 2 3)"));
        assert!(s("rgb(1 2 3 / 50%)"));
        assert!(s("rgb(none none none)"));
        assert!(s("hwb(120 0% 0%)"));
        assert!(!s("hwb(120, 0%, 0%)"));
        assert!(s("oklch(0.5 0.1 200)"));
        assert!(s("lab(50% 40 59.5)"));
        assert!(!s("lab(50, 40, 59.5)"));
        assert!(s("lch(50% 40 200)"));
        assert!(s("oklab(50% 0.1 200)"));
        assert!(s("color(display-p3 1 0 0)"));
        assert!(s("color(srgb 1 0 0 / 0.5)"));
        assert!(!s("color(invalid 1 0 0)"));
        // Relative color syntax.
        assert!(s("rgb(from red r g b)"));
        assert!(s("hsl(from red h s l)"));
        assert!(!s("rgb(from red)"));
        // Color mixing / conditional colors.
        assert!(s("color-mix(in srgb, red, blue)"));
        assert!(!s("color-mix(red, blue)"));
        assert!(s("light-dark(white, black)"));
        assert!(!s("light-dark(white)"));
        // Not colors.
        assert!(!s("device-cmyk(0 0 0 0)"));
        assert!(!s("10px"));
        assert!(!s("rainbow"));
        // Case-insensitive keywords and function names.
        assert!(s("RED"));
        assert!(s("ActiveText"));
        assert!(s("RGB(1 2 3)"));
        assert!(s("CurrentColor"));
    }

    /// `background-color`'s initial value is `transparent` (Chrome 131 reports
    /// `rgba(0, 0, 0, 0)` for an unstyled element).
    #[test]
    fn background_color_initial_is_transparent() {
        // `compute_document_styles` only records *declared* properties, so an
        // unstyled element has no `background-color` entry at all. That is the
        // initial value (`transparent`), which is what Chrome reports for
        // `getComputedStyle(div).backgroundColor` — and, critically, NOT a
        // system colour. This is the regression that made CreepJS's
        // `hasKnownBgColor` probe flip to `true`.
        let doc = parse_html("<div id='t'></div>");
        let styles = compute_document_styles(&doc, &[]);
        let el = doc.query_selector_all("#t").unwrap()[0];
        let style = &styles[el.as_u32() as usize];
        assert!(
            style.get("background-color").is_none(),
            "unstyled div must not declare background-color; got {:?}",
            style.get("display")
        );
        // A declared `background-color: transparent` still round-trips.
        let sheet = StyleSheet::parse("#t { background-color: transparent }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let style = &styles[el.as_u32() as usize];
        assert_eq!(style.get("background-color"), Some("transparent"));
        // And a system colour round-trips verbatim: the css crate's
        // `compute_document_styles` records declared tokens, and the
        // keyword→RGB resolution happens in the CDP prelude
        // (`__kyCssCanonColor` + `__KY_CSS_SYSTEM_RGB`). The table this crate
        // owns (`SYSTEM_COLORS`) is the reference for that mapping — it is
        // asserted by `system_colors_match_chrome131`.
        let sheet = StyleSheet::parse("#t { background-color: ActiveText }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let style = &styles[el.as_u32() as usize];
        assert_eq!(style.get("background-color"), Some("ActiveText"));
        assert_eq!(system_color_rgb("activetext"), Some((0, 0, 238, 255)));
    }

    /// Full Chrome-131 `CSS.supports` parity table (1680 captured cases).
    ///
    /// Mismatches are collected so one run reports every divergence instead
    /// of stopping at the first one.
    #[test]
    fn chrome_parity_supports() {
        let mut bad: Vec<(&str, &str, bool, bool)> = Vec::new();
        for (p, v, expected) in chrome_parity::CHROME_SUPPORTS_CASES {
            let got = supports_property_value(p, v);
            if got != *expected {
                bad.push((p, v, *expected, got));
            }
        }
        assert!(
            bad.is_empty(),
            "{} of {} Chrome-131 cases diverged:\n{}",
            bad.len(),
            chrome_parity::CHROME_SUPPORTS_CASES.len(),
            bad.iter()
                .map(|(p, v, e, g)| format!("  {p}: {v} — chrome={e} css={g}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    // ---- KYVELIX-W196A: logical properties in computed values --------------

    use crate::logical::{BaseDirection, WritingMode, WritingModeKind};

    /// `vertical-rl`: every logical longhand is reported under the physical
    /// property css-writing-modes-4 §6.4 gives it, and the logical spelling
    /// survives alongside (Chrome reports both).
    #[test]
    fn w196a_computed_logical_vertical_rl() {
        let doc = parse_html(
            "<div id='t' style='writing-mode: vertical-rl; inset-inline-start: 10px; \
             margin-inline-start: 4px; padding-inline-start: 6px; inline-size: 50%'></div>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        // Logical spellings are kept.
        assert_eq!(s.get("inset-inline-start"), Some("10px"));
        assert_eq!(s.get("margin-inline-start"), Some("4px"));
        assert_eq!(s.get("padding-inline-start"), Some("6px"));
        assert_eq!(s.get("inline-size"), Some("50%"));
        // …and so are their physical counterparts (inline axis = physical y).
        assert_eq!(s.get("top"), Some("10px"));
        assert_eq!(s.get("margin-top"), Some("4px"));
        assert_eq!(s.get("padding-top"), Some("6px"));
        assert_eq!(s.get("height"), Some("50%"));
        // Nothing else appeared.
        assert_eq!(s.get("left"), None);
        assert_eq!(s.get("width"), None);
        assert_eq!(s.get("margin-left"), None);
    }

    /// The effective writing mode is inherited: a child that declares no
    /// `writing-mode` of its own resolves against its parent's.
    #[test]
    fn w196a_computed_logical_inherited_mode() {
        let doc = parse_html(
            "<div class='p'><span id='c' style='margin-inline-start: 8px'></span></div>",
        );
        let sheet = StyleSheet::parse(".p { writing-mode: vertical-rl; direction: rtl }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let parent = doc.query_selector_all(".p").unwrap()[0];
        let child = doc.query_selector_all("#c").unwrap()[0];
        // vertical-rl + rtl: inline-start is the physical bottom edge.
        assert_eq!(
            styles[child.as_u32() as usize].get("margin-bottom"),
            Some("8px")
        );
        assert_eq!(styles[child.as_u32() as usize].get("margin-top"), None);
        // The parent itself keeps its own declaration.
        assert_eq!(
            styles[parent.as_u32() as usize].get("writing-mode"),
            Some("vertical-rl")
        );
    }

    /// `horizontal-tb` is the identity mapping: `inline-start` is `left`
    /// (LTR), `block-start` is `top`, `inline-size` is `width`.
    #[test]
    fn w196a_computed_logical_horizontal_identity() {
        let doc = parse_html(
            "<div id='t' style='margin-inline-start: 2px; inset-block-end: 3px; block-size: 4px'></div>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        assert_eq!(s.get("margin-left"), Some("2px"));
        assert_eq!(s.get("bottom"), Some("3px"));
        assert_eq!(s.get("height"), Some("4px"));
        assert_eq!(s.get("margin-top"), None);
        assert_eq!(s.get("top"), None);
        assert_eq!(s.get("width"), None);
    }

    /// A logical declaration and a physical one compete for the same physical
    /// property (css-cascade-4 §2.4): the cascade winner takes the slot.
    #[test]
    fn w196a_computed_logical_cascade_competition() {
        // The logical declaration comes later, so it wins `margin-top`.
        let doc = parse_html("<div id='t'></div>");
        let sheet = StyleSheet::parse(
            "#t { writing-mode: vertical-rl; margin-top: 1px } #t { margin-inline-start: 9px }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        assert_eq!(s.get("margin-top"), Some("9px"));
        assert_eq!(s.get("margin-inline-start"), Some("9px"));

        // Reversed: the physical declaration comes later and keeps the slot.
        let sheet = StyleSheet::parse(
            "#t { writing-mode: vertical-rl; margin-inline-start: 9px } #t { margin-top: 1px }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        assert_eq!(s.get("margin-top"), Some("1px"));
        assert_eq!(s.get("margin-inline-start"), Some("9px"));

        // `!important` outranks source order, whichever spelling carries it.
        let sheet = StyleSheet::parse(
            "#t { writing-mode: vertical-rl; margin-inline-start: 9px !important } \
             #t { margin-top: 1px }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        assert_eq!(s.get("margin-top"), Some("9px"));
    }

    /// An inline `style` attribute participates like any other declaration.
    #[test]
    fn w196a_computed_logical_inline_style() {
        let doc = parse_html(
            "<div id='t' style='writing-mode: vertical-lr; inset-inline-end: 7px'></div>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        // vertical-lr: the inline axis is still vertical, so inline-end = bottom.
        assert_eq!(s.get("bottom"), Some("7px"));
        assert_eq!(s.get("inset-inline-end"), Some("7px"));
    }

    /// `-webkit-writing-mode` is honoured as the alias Chrome still accepts.
    #[test]
    fn w196a_computed_logical_webkit_alias() {
        let doc = parse_html(
            "<div id='t' style='-webkit-writing-mode: vertical-rl; padding-block-start: 5px'></div>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        // vertical-rl: block-start is the physical right edge.
        assert_eq!(s.get("padding-right"), Some("5px"));
    }

    /// Non-element nodes and vacant slots still get the default style, and the
    /// walk visits every element exactly once.
    #[test]
    fn w196a_computed_styles_cover_every_node() {
        let doc = parse_html("<div id='a'><span id='b'>text</span><!-- c --></div>");
        let sheet = StyleSheet::parse("#a { color: red } #b { color: blue }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        assert_eq!(styles.len(), doc.arena.len());
        let a = doc.query_selector_all("#a").unwrap()[0];
        let b = doc.query_selector_all("#b").unwrap()[0];
        assert_eq!(styles[a.as_u32() as usize].get("color"), Some("red"));
        assert_eq!(styles[b.as_u32() as usize].get("color"), Some("blue"));
        // A node created before its parent (so its arena index is lower) is
        // still reached by the parents-first walk.
        assert_eq!(styles[a.as_u32() as usize].display(), "block");
    }

    /// KYVELIX-W756A: the UA origin layer is visible to `getComputedStyle`
    /// (`iter`) but not to layout's declared-only `get`, and an author
    /// declaration always wins.
    #[test]
    fn w756a_ua_layer_visible_to_iter_only_and_author_wins() {
        let doc = parse_html(
            "<html><body id='b'><p id='p'>x</p><h1 id='h'>y</h1><table><tr><td id='c'>z</td></tr></table></body></html>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let at = |id: &str| {
            let n = doc.query_selector_all(&format!("#{id}")).unwrap()[0];
            &styles[n.as_u32() as usize]
        };
        // body: UA 8px margin in the serialization view ...
        let body = at("b");
        let pairs: Vec<(&str, &str)> = body.iter().collect();
        assert!(pairs.contains(&("margin-top", "8px")), "{pairs:?}");
        // ... but not in the declared-only view layout consumes.
        assert_eq!(body.get("margin-top"), None);
        // heading size + table cell defaults.
        assert!(at("h").iter().any(|(k, v)| k == "font-size" && v == "32px"));
        assert!(at("c").iter().any(|(k, v)| k == "padding-top" && v == "1px"));
        // Author wins over the UA origin regardless of specificity.
        let sheet = StyleSheet::parse("p { margin-top: 3px }").unwrap();
        let styles2 = compute_document_styles(&doc, &[sheet]);
        let p = doc.query_selector_all("#p").unwrap()[0].as_u32() as usize;
        let pairs2: Vec<(&str, &str)> = styles2[p].iter().collect();
        assert!(pairs2.contains(&("margin-top", "3px")), "{pairs2:?}");
        assert!(!pairs2.contains(&("margin-top", "16px")), "{pairs2:?}");
        // A shorthand also covers its longhands.
        let sheet = StyleSheet::parse("p { margin: 5px }").unwrap();
        let styles3 = compute_document_styles(&doc, &[sheet]);
        let pairs3: Vec<(&str, &str)> = styles3[p].iter().collect();
        assert!(!pairs3.contains(&("margin-top", "16px")), "{pairs3:?}");
    }

    /// The `iter` accessor exposes both spellings of a resolved logical
    /// declaration, so a consumer can report the physical one too.
    #[test]
    fn w196a_computed_style_iter_reports_both_spellings() {
        let doc = parse_html(
            "<div id='t' style='writing-mode: vertical-rl; margin-inline-start: 4px'></div>",
        );
        let styles = compute_document_styles(&doc, &[]);
        let s = &styles[doc.query_selector_all("#t").unwrap()[0].as_u32() as usize];
        let pairs: Vec<(&str, &str)> = s.iter().collect();
        assert!(pairs.contains(&("margin-inline-start", "4px")));
        assert!(pairs.contains(&("margin-top", "4px")));
        assert!(pairs.contains(&("display", "block")));
    }

    /// The writing-mode context type used by the computed path is the same
    /// table `resolve_logical` answers from.
    #[test]
    fn w196a_computed_path_mode_type() {
        let mode = WritingMode::inherited(
            Some("vertical-rl"),
            Some("rtl"),
            WritingMode::horizontal_tb(),
        );
        assert_eq!(mode.kind(), WritingModeKind::VerticalRl);
        assert_eq!(mode.direction(), BaseDirection::Rtl);
        assert_eq!(
            crate::logical::resolve_logical("inset-inline-start", "1px", mode),
            Some(("bottom", "1px"))
        );
    }

    // ---- KYVELIX-W411A: scraping-mode lazy stylesheet layer ----

    fn w411a_rules_equal(a: &[StyleRule], b: &[StyleRule]) -> bool {
        a.len() == b.len()
            && a.iter().zip(b.iter()).all(|(x, y)| {
                x.order == y.order
                    && x.selectors == y.selectors
                    && x.declarations == y.declarations
            })
    }

    #[test]
    fn w411a_lazy_shell_defers_and_matches_eager() {
        crate::reset_css_diagnostics();
        let css_text = "div > .a, #b { color: red; margin: 4px } .c { display: none }";
        let (eager, next_eager) = StyleSheet::parse_with_order_mode(css_text, 0, StyleMode::Eager);
        assert!(eager.is_materialized());
        assert!(!eager.is_deferred());

        crate::reset_css_diagnostics();
        let (lazy, next_lazy) = StyleSheet::parse_with_order_mode(css_text, 0, StyleMode::Lazy);
        assert!(!lazy.is_materialized());
        assert!(lazy.is_deferred());
        assert_eq!(lazy.deferred_source_len(), Some(css_text.len()));
        assert_eq!(lazy.rule_count_if_materialized(), 0);
        assert!(lazy.rules_if_materialized().is_empty());
        assert!(!lazy.rules_if_materialized().iter().any(|_| true));
        let d = crate::css_diagnostics();
        assert_eq!(d.deferred_sheets_created, 1);
        assert_eq!(d.sheets_materialized, 0);
        assert!(!crate::css_consumer_touched());
        assert_eq!(next_lazy, 0, "lazy next-order is unknown until parse");
        assert_eq!(next_eager, eager.rules.len());

        // Hidden-visibility/geometry helper peek must not materialize.
        for _ in 0..10 {
            assert!(lazy.rules_if_materialized().is_empty());
        }
        assert!(!lazy.is_materialized());
        assert_eq!(crate::css_diagnostics().sheets_materialized, 0);

        // First real query materializes once; rules are identical to eager.
        let before = crate::css_diagnostics();
        let _ = lazy.rules();
        let after = crate::css_diagnostics();
        assert!(lazy.is_materialized());
        assert_eq!(after.sheets_materialized, before.sheets_materialized + 1);
        assert!(crate::css_consumer_touched());
        assert_eq!(lazy.deferred_source_len(), None, "source released after parse");
        assert!(w411a_rules_equal(lazy.rules(), &eager.rules));
        // Subsequent queries are cached (no new materialization).
        let _ = lazy.rules();
        let _ = lazy.rules();
        assert_eq!(crate::css_diagnostics().sheets_materialized, after.sheets_materialized);
        assert!(w411a_rules_equal(lazy.rules(), &eager.rules));

        // ensure_materialized promotes rules into the public `rules` field.
        let mut lazy2 = StyleSheet::parse_with_order_mode(css_text, 0, StyleMode::Lazy).0;
        assert!(lazy2.ensure_materialized());
        assert!(!lazy2.ensure_materialized());
        assert!(lazy2.is_materialized());
        assert!(!lazy2.is_deferred());
        assert!(w411a_rules_equal(&lazy2.rules, &eager.rules));
    }

    #[test]
    fn w411a_lazy_alias_and_owned_constructor() {
        let css_text = ".x { padding-left: 3px }";
        let owned = StyleSheet::parse_deferred(css_text.to_string(), 5);
        assert!(owned.is_deferred());
        assert_eq!(owned.deferred_source_len(), Some(css_text.len()));
        let eager = StyleSheet::parse_with_order_mode(css_text, 5, StyleMode::Eager).0;
        assert!(w411a_rules_equal(owned.rules(), &eager.rules));
        assert_eq!(owned.rules()[0].order, 5);

        // The task/API alias `Stylesheet` exposes the same methods.
        let lazy: crate::Stylesheet =
            StyleSheet::parse_with_order_mode(css_text, 0, StyleMode::Lazy).0;
        assert!(!crate::Stylesheet::is_materialized(&lazy));
        let mut lazy = lazy;
        assert!(lazy.ensure_materialized());

        // Empty CSS is not a deferred shell.
        let empty = StyleSheet::parse_with_order_mode("  \n", 0, StyleMode::Lazy).0;
        assert!(empty.is_materialized());
        assert!(!empty.is_deferred());
        assert_eq!(empty.rules().len(), 0);
    }

    #[test]
    fn w411a_style_mode_flag_and_eager_default() {
        assert_eq!(StyleMode::default(), StyleMode::Eager);
        for v in ["1", "true", "TRUE", "yes", "on", " On "] {
            assert_eq!(StyleMode::from_flag(v), StyleMode::Lazy, "flag {v}");
        }
        for v in ["", "0", "false", "no", "off", "2"] {
            assert_eq!(StyleMode::from_flag(v), StyleMode::Eager, "flag {v}");
        }
        // Explicit eager parse (full_compat path) still parses immediately.
        crate::reset_css_diagnostics();
        let sheet = StyleSheet::parse_with_mode("p { color: blue }", StyleMode::Eager).unwrap();
        assert!(sheet.is_materialized());
        assert_eq!(sheet.rules.len(), 1);
        assert_eq!(crate::css_diagnostics().eager_sheet_parses, 1);
        assert!(crate::css_consumer_touched());
    }

    #[test]
    fn w411a_env_gate_controls_parse() {
        let prev = std::env::var(LAZY_CSS_ENV).ok();
        std::env::set_var(LAZY_CSS_ENV, "1");
        let sheet = StyleSheet::parse("a { color: red }").unwrap();
        assert!(sheet.is_deferred());
        assert!(!sheet.is_materialized());
        assert_eq!(sheet.rules_if_materialized().len(), 0);
        std::env::set_var(LAZY_CSS_ENV, "0");
        let sheet2 = StyleSheet::parse("a { color: red }").unwrap();
        assert!(sheet2.is_materialized());
        assert!(!sheet2.is_deferred());
        match prev {
            Some(v) => std::env::set_var(LAZY_CSS_ENV, v),
            None => std::env::remove_var(LAZY_CSS_ENV),
        }
    }

    #[test]
    fn w411a_cascade_materializes_and_matches_eager_styles() {
        let doc = parse_html(
            "<div id='a' class='card'><span id='b' class='price'>1</span></div>",
        );
        let css_a = "#a { color: red; margin: 2px } .card { color: green }";
        let css_b = ".card { padding-left: 7px } .price { color: blue }";

        // Eager: global order cursor chained across sheets.
        let (ea, n1) = StyleSheet::parse_with_order_mode(css_a, 0, StyleMode::Eager);
        let (eb, _) = StyleSheet::parse_with_order_mode(css_b, n1, StyleMode::Eager);
        let eager_styles = compute_document_styles(&doc, &[ea, eb]);

        // Lazy: shells return base as next order; cascade flattens sheets.
        crate::reset_css_diagnostics();
        let (la, ln1) = StyleSheet::parse_with_order_mode(css_a, 0, StyleMode::Lazy);
        let (lb, _) = StyleSheet::parse_with_order_mode(css_b, ln1, StyleMode::Lazy);
        assert!(!la.is_materialized() && !lb.is_materialized());
        let lazy_styles = compute_document_styles(&doc, &[la, lb]);
        let diag = crate::css_diagnostics();
        assert_eq!(diag.deferred_sheets_created, 2);
        assert_eq!(diag.sheets_materialized, 2);
        assert_eq!(diag.cascade_queries, 1);
        assert!(crate::css_consumer_touched());

        assert_eq!(eager_styles.len(), lazy_styles.len());
        for (a, b) in eager_styles.iter().zip(lazy_styles.iter()) {
            let ea: Vec<_> = a.iter().collect();
            let lb: Vec<_> = b.iter().collect();
            assert_eq!(ea, lb);
        }
        // The actual winning values (.price blue, .card color green, padding 7px).
        let a = doc.query_selector_all("#a").unwrap()[0].as_u32() as usize;
        let b = doc.query_selector_all("#b").unwrap()[0].as_u32() as usize;
        assert_eq!(lazy_styles[a].get("color"), Some("red"));
        assert_eq!(lazy_styles[a].get("padding-left"), Some("7px"));
        assert_eq!(lazy_styles[b].get("color"), Some("blue"));

        // A second cascade reuses the cached rules (no re-materialization).
        let _ = compute_document_styles(&doc, &[StyleSheet::parse_with_order_mode(css_a, 0, StyleMode::Lazy).0]);
        // Fresh sheet above materializes once more; counters stay consistent.
        assert_eq!(crate::css_diagnostics().sheets_materialized, 3);
    }

    // ---- KYVELIX-W441A: cascade fast paths ----

    #[test]
    fn w441a_child_universal_subject_bucketed_by_parent() {
        // `X > *` (unconstrained subject) is only a candidate where the parent
        // carries X; the parent-keyed bucket must be a pure prefilter.
        let doc = parse_html("<div class='row'><p id='in'></p></div><p id='out'></p>");
        let sheet = StyleSheet::parse(".row > * { color: red }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let inside = doc.get_element_by_id("in").unwrap().as_u32() as usize;
        let outside = doc.get_element_by_id("out").unwrap().as_u32() as usize;
        assert_eq!(styles[inside].get("color"), Some("red"));
        assert_eq!(styles[outside].get("color"), None);
    }

    #[test]
    fn w441a_child_universal_subject_with_pseudo_parent_key() {
        // `.input-group > :not(:first-child)` — the parent class is the only
        // indexable condition on a pseudo-heavy universal subject.
        let doc = parse_html(
            "<div class='input-group'><span id='a'></span><span id='b'></span></div><span id='c'></span>",
        );
        let sheet =
            StyleSheet::parse(".input-group > :not(:first-child) { color: red }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.get_element_by_id("a").unwrap().as_u32() as usize;
        let b = doc.get_element_by_id("b").unwrap().as_u32() as usize;
        let c = doc.get_element_by_id("c").unwrap().as_u32() as usize;
        assert_eq!(styles[a].get("color"), None); // first child
        assert_eq!(styles[b].get("color"), Some("red"));
        assert_eq!(styles[c].get("color"), None);
    }

    #[test]
    fn w441a_attribute_subject_bucket() {
        let doc = parse_html("<input type='text' id='a'><div id='b'></div>");
        let sheet = StyleSheet::parse("[type] { color: red } [type=text] { color: blue }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.get_element_by_id("a").unwrap().as_u32() as usize;
        let b = doc.get_element_by_id("b").unwrap().as_u32() as usize;
        assert_eq!(styles[a].get("color"), Some("blue"));
        assert_eq!(styles[b].get("color"), None);
    }

    #[test]
    fn w441a_sibling_pseudos_match_like_the_child_list_scan() {
        let doc = parse_html(
            "<ul><li id='a'></li><li id='b'></li><li id='c'></li></ul><section><div id='solo'></div></section>",
        );
        let sheet = StyleSheet::parse(
            ":first-child { color: red } :last-child { background-color: green } \
             :nth-child(2) { width: 2px } :nth-last-child(1) { height: 1px } \
             :only-child { opacity: 0.5 } li:nth-of-type(3) { z-index: 3 } \
             :first-of-type { position: relative } :last-of-type { top: 0px }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let px = |id: &str| doc.get_element_by_id(id).unwrap().as_u32() as usize;
        let (a, b, c, solo) = (px("a"), px("b"), px("c"), px("solo"));
        assert_eq!(styles[a].get("color"), Some("red")); // first child
        assert_eq!(styles[b].get("color"), None);
        assert_eq!(styles[b].get("width"), Some("2px")); // nth-child(2)
        assert_eq!(styles[c].get("height"), Some("1px")); // nth-last-child(1)
        assert_eq!(styles[b].get("height"), None);
        assert_eq!(styles[solo].get("opacity"), Some("0.5")); // only child
        assert_eq!(styles[c].get("z-index"), Some("3")); // nth-of-type(3)
        assert_eq!(styles[a].get("position"), Some("relative")); // first of type
        assert_eq!(styles[c].get("top"), Some("0px")); // last of type
        assert_eq!(styles[solo].get("background-color"), Some("green")); // last child
    }

    #[test]
    fn w441a_pseudo_element_selectors_never_enter_the_index() {
        let doc = parse_html("<p id='a'>x</p>");
        let sheet = StyleSheet::parse("*::before { color: red } p::after { color: blue }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.get_element_by_id("a").unwrap().as_u32() as usize;
        assert_eq!(styles[a].get("color"), None);
    }

    #[test]
    fn w441a_descendant_ancestor_bloom_is_only_a_prefilter() {
        let doc = parse_html(
            "<div class='a'><section><p id='x'></p></section></div><p id='y'></p>",
        );
        let sheet =
            StyleSheet::parse(".a p { color: red } .zzz p { color: blue }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let x = doc.get_element_by_id("x").unwrap().as_u32() as usize;
        let y = doc.get_element_by_id("y").unwrap().as_u32() as usize;
        assert_eq!(styles[x].get("color"), Some("red"));
        assert_eq!(styles[y].get("color"), None);
    }

    #[test]
    fn w441a_child_chain_with_unconstrained_middle_compounds() {
        // `.table > :not(caption) > tr > td` — the deep `.table` ancestor key
        // is the bloom condition; the middle `:not(caption)` is unconstrained.
        let doc = parse_html(
            "<table class='table'><tbody><tr><td id='x'></td></tr></tbody></table>\
             <table class='other'><tbody><tr><td id='y'></td></tr></tbody></table>",
        );
        let sheet = StyleSheet::parse(".table > :not(caption) > tr > td { color: red }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let x = doc.get_element_by_id("x").unwrap().as_u32() as usize;
        let y = doc.get_element_by_id("y").unwrap().as_u32() as usize;
        assert_eq!(styles[x].get("color"), Some("red"));
        assert_eq!(styles[y].get("color"), None);
    }

    #[test]
    fn w441a_compact_value_storage_roundtrips_short_and_long_values() {
        let long = "font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif";
        let doc = parse_html("<p id='a' style='color: #f6f6ef'></p><p id='b'></p>");
        let sheet = StyleSheet::parse(&format!(
            "#a {{ {long} }} #b {{ {long} }} #b {{ color: red }} #a {{ color: blue }}"
        ))
        .expect("sheet");
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.get_element_by_id("a").unwrap().as_u32() as usize;
        let b = doc.get_element_by_id("b").unwrap().as_u32() as usize;
        // Inline author-normal beats sheet-normal; both spellings round-trip.
        assert_eq!(styles[a].get("color"), Some("#f6f6ef"));
        assert_eq!(styles[b].get("color"), Some("red"));
        assert_eq!(
            styles[a].get("font-family"),
            Some("-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif")
        );
        // Overwrite path: a later short value reuses the entry's inline buffer.
        let sheet2 = StyleSheet::parse(&format!("#b {{ {long} }} #b {{ color: green }}")).unwrap();
        let styles2 = compute_document_styles(&doc, std::slice::from_ref(&sheet2));
        assert_eq!(styles2[b].get("font-family"), Some("-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif"));
        assert_eq!(styles2[b].get("color"), Some("green"));
    }

    #[test]
    fn w505a_computed_style_unknown_author_property_roundtrips() {
        let doc = parse_html("<p id='a' style='--w505a-custom: 7px; color: red'></p>");
        let sheet = StyleSheet::parse("#a { --w505a-custom: 9px; display: block }").unwrap();
        let styles = compute_document_styles(&doc, &[sheet]);
        let a = doc.get_element_by_id("a").unwrap().as_u32() as usize;
        assert_eq!(styles[a].get("--w505a-custom"), Some("7px"));
        assert_eq!(styles[a].get("color"), Some("red"));
        assert_eq!(styles[a].get("display"), Some("block"));
        // Unknown property absent from the style still returns None.
        assert_eq!(styles[a].get("--w505a-not-set"), None);
    }

    #[test]
    fn w585a_cascade_plan_cache_reuses_and_invalidates() {
        clear_cascade_cache();
        let doc = parse_html("<div id='x' class='a'></div>");
        let x = doc.get_element_by_id("x").unwrap().as_u32() as usize;

        let sheet = StyleSheet::parse("#x { color: red }").unwrap();
        let b0 = cascade_cache_stats();
        let st1 = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let b1 = cascade_cache_stats();
        assert_eq!(st1[x].get("color"), Some("red"));
        assert_eq!(b1.misses, b0.misses + 1);
        assert_eq!(b1.builds, b0.builds + 1);

        // Same sheet reference -> cache hit, identical result. The second
        // call also reuses the scratch buffers retained by the first.
        let st2 = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let b2 = cascade_cache_stats();
        assert_eq!(st2[x].get("color"), Some("red"));
        assert_eq!(b2.hits, b1.hits + 1);
        assert_eq!(b2.misses, b1.misses);
        assert_eq!(b2.builds, b1.builds);
        assert_eq!(b2.scratch_reuses, b1.scratch_reuses + 1);

        // Fresh-parsed, content-identical sheet (different object/address,
        // as cdp's document_sheets produces) also hits the content cache.
        let fresh = StyleSheet::parse("#x { color: red }").unwrap();
        let st3 = compute_document_styles(&doc, std::slice::from_ref(&fresh));
        let b3 = cascade_cache_stats();
        assert_eq!(st3[x].get("color"), Some("red"));
        assert_eq!(b3.hits, b2.hits + 1);
        assert_eq!(b3.misses, b2.misses);

        // In-place declaration mutation through the public `rules` field
        // changes the fingerprint -> rebuild and new value wins.
        let mut edited = StyleSheet::parse("#x { color: red }").unwrap();
        let _ = compute_document_styles(&doc, std::slice::from_ref(&edited));
        let b4 = cascade_cache_stats();
        edited.rules[0].declarations[0].value = "green".to_string();
        let st4 = compute_document_styles(&doc, std::slice::from_ref(&edited));
        let b5 = cascade_cache_stats();
        assert_eq!(st4[x].get("color"), Some("green"));
        assert_eq!(b5.misses, b4.misses + 1);
        assert_eq!(b5.builds, b4.builds + 1);

        // Pushing a later-order rule invalidates the index buckets too.
        let mut pushed = StyleSheet::parse(".a { color: red }").unwrap();
        let s0 = compute_document_styles(&doc, std::slice::from_ref(&pushed));
        assert_eq!(s0[x].get("color"), Some("red"));
        let b6 = cascade_cache_stats();
        let mut extra = StyleSheet::parse("#x { color: blue }").unwrap();
        extra.rules[0].order = 1;
        pushed.rules.push(extra.rules.remove(0));
        let s1 = compute_document_styles(&doc, std::slice::from_ref(&pushed));
        let b7 = cascade_cache_stats();
        assert_eq!(s1[x].get("color"), Some("blue"));
        assert_eq!(b7.misses, b6.misses + 1);

        // Selector mutation (class key) invalidates the RuleIndex buckets.
        let mut sel_sheet = StyleSheet::parse(".a { color: purple }").unwrap();
        let sp0 = compute_document_styles(&doc, std::slice::from_ref(&sel_sheet));
        assert_eq!(sp0[x].get("color"), Some("purple"));
        sel_sheet.rules[0].selectors[0].parts[0].1.classes[0] = "zzz".to_string();
        let sp1 = compute_document_styles(&doc, std::slice::from_ref(&sel_sheet));
        assert_eq!(sp1[x].get("color"), None);
    }

    #[test]
    fn w585a_interner_overflow_uses_fallback_storage_and_diagnostics() {
        let before = prop_intern::overflow_diagnostics();
        let doc = parse_html("<div class='x'></div>");
        let sheet = StyleSheet::parse(
            ".x { color: blue; --w585a-overflow-a: red; --w585a-overflow-b: 1px; --w585a-overflow-a: green }",
        )
        .unwrap();
        let styles = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let x = doc.query_selector_all("div").unwrap()[0].as_u32() as usize;
        let s = &styles[x];
        // Standard interned properties still resolve alongside overflow ones.
        assert_eq!(s.get("color"), Some("blue"));
        // Overflow properties are preserved (not silently dropped); the later
        // declaration wins and is stored once.
        assert_eq!(s.get("--w585a-overflow-a"), Some("green"));
        assert_eq!(s.get("--w585a-overflow-b"), Some("1px"));
        assert_eq!(
            s.iter().filter(|(k, _)| *k == "--w585a-overflow-a").count(),
            1
        );
        assert!(s
            .iter()
            .any(|(k, v)| k == "--w585a-overflow-b" && v == "1px"));
        // Clone keeps fallback entries.
        let cloned = s.clone();
        assert_eq!(cloned.get("--w585a-overflow-a"), Some("green"));
        let after = prop_intern::overflow_diagnostics();
        assert!(after.rejected_lookups >= before.rejected_lookups + 2);
        assert!(after.fallback_entries >= before.fallback_entries + 2);
        // The global interner arena did not grow for refused names.
        assert_eq!(after.author_interned, before.author_interned);
        assert_eq!(after.max_interned, 65_536);
        assert!(after.cap_reached);
        assert_eq!(prop_intern::slot_of("color"), Some(0));
        assert_eq!(prop_intern::slot_of("display"), Some(53));
    }

    /// W585A-R2: a rule with selectors in two buckets (or two `Any` selectors)
    /// must appear once in the candidate list.
    #[test]
    fn w585a_candidates_dedup_across_buckets() {
        let doc = parse_html("<div class='a b'></div>");
        let div = doc.query_selector_all("div").unwrap()[0];
        let node = doc.node(div).unwrap();
        let rules_src = [
            ".a, * { color: red }",
            "* , * { color: blue }",
            ".b, #nope { color: green }",
        ];
        for src in rules_src {
            let sheet = StyleSheet::parse(src).unwrap();
            let rules: Vec<&StyleRule> = sheet.rules.iter().collect();
            let index = RuleIndex::build(&rules);
            let mut cands: SmallVec<[u32; 8]> = SmallVec::new();
            index.candidates(&doc, div, node, &mut cands);
            assert_eq!(cands.len(), 1, "duplicate candidate for {src}: {cands:?}");
            assert_eq!(cands[0], 0);
        }
    }

    fn w585a_digest(styles: &[ComputedStyle]) -> (u64, u64) {
        let mut h = FpHasher::new();
        h.usize(styles.len());
        for s in styles {
            h.usize(s.entries.len());
            for e in &s.entries {
                h.bytes(e.name);
                h.bytes(e.value.as_str());
            }
            match &s.overflow {
                Some(v) => {
                    h.mix(1);
                    h.usize(v.len());
                    for (k, val) in v.iter() {
                        h.bytes(k);
                        h.bytes(val.as_str());
                    }
                }
                None => h.mix(0),
            }
        }
        let fp = h.finish();
        (fp.lo, fp.hi)
    }

    /// W585A-R2: cached plan output must be byte-for-byte the same as a
    /// forced rebuild across in-place mutations, fresh parses, lazy shells
    /// and multi-sheet order/cascade cases.
    #[test]
    fn w585a_cache_parity_across_mutations_and_modes() {
        clear_cascade_cache();
        let doc = parse_html(
            "<div id='a' class='x y'><span class='s'>t</span><p id='b' class='x' style='color: teal'></p></div>",
        );
        let css = "#a { color: red } .x { color: blue } .x.y { background-color: green } span { font-size: 12px } div > span { opacity: .5 } [class~=y] { width: 10px } #a:first-child { height: 2px } #a:not(.z) { margin-top: 3px }";
        let mut sheet = StyleSheet::parse(css).unwrap();

        let st0 = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let d0 = w585a_digest(&st0);
        let b0 = cascade_cache_stats();
        let st1 = compute_document_styles(&doc, std::slice::from_ref(&sheet));
        let b1 = cascade_cache_stats();
        assert_eq!(w585a_digest(&st1), d0);
        assert_eq!(b1.hits, b0.hits + 1);

        // Fresh parse of the same text hits the content cache and matches.
        let fresh = StyleSheet::parse(css).unwrap();
        let st_fresh = compute_document_styles(&doc, std::slice::from_ref(&fresh));
        assert_eq!(w585a_digest(&st_fresh), d0);
        let b2 = cascade_cache_stats();
        assert_eq!(b2.hits, b1.hits + 1);

        // Lazy shell (deferred flatten mode) matches eager output.
        let lazy = StyleSheet::parse_with_mode(css, StyleMode::Lazy).unwrap();
        let st_lazy = compute_document_styles(&doc, std::slice::from_ref(&lazy));
        assert_eq!(w585a_digest(&st_lazy), d0);

        // Each in-place mutation must miss once, then match a forced rebuild.
        let mutations: Vec<Box<dyn Fn(&mut StyleSheet)>> = vec![
            Box::new(|s| s.rules[0].declarations[0].value = "purple".into()),
            Box::new(|s| s.rules[0].declarations[0].important = true),
            Box::new(|s| s.rules[1].declarations[0].property = "background-color".into()),
            Box::new(|s| s.rules[3].selectors[0].parts[0].1.tag = Some("em".into())),
            Box::new(|s| s.rules[2].selectors[0].parts[0].1.classes.clear()),
            Box::new(|s| s.rules[4].selectors[0].parts[1].0 = None),
            Box::new(|s| s.rules[6].selectors[0].parts[0].1.pseudos.clear()),
            Box::new(|s| s.rules[7].order = 99),
            Box::new(|s| {
                let mut extra = StyleSheet::parse("#a { color: orange }").unwrap();
                extra.rules[0].order = s.rules.len();
                s.rules.push(extra.rules.remove(0));
            }),
            Box::new(|s| {
                s.rules.pop();
            }),
        ];
        for (i, mutate) in mutations.iter().enumerate() {
            mutate(&mut sheet);
            let before = cascade_cache_stats();
            let cached = compute_document_styles(&doc, std::slice::from_ref(&sheet));
            let mid = cascade_cache_stats();
            assert_eq!(mid.misses, before.misses + 1, "mutation {i} did not invalidate");
            clear_cascade_cache();
            let rebuilt = compute_document_styles(&doc, std::slice::from_ref(&sheet));
            assert_eq!(
                w585a_digest(&cached),
                w585a_digest(&rebuilt),
                "cached vs rebuilt digest mismatch after mutation {i}"
            );
            if i == 0 {
                assert_ne!(w585a_digest(&rebuilt), d0, "mutation must change output");
            }
        }

        // Multi-sheet lazy shells (all base_order 0, as cdp's document_sheets
        // emits): natural sheet order must win over the per-sheet `order`
        // sort, matching eager sheets with a global order cursor.
        clear_cascade_cache();
        let doc2 = parse_html("<div id='a' class='x'></div>");
        let a = doc2.get_element_by_id("a").unwrap().as_u32() as usize;
        let css_a = ".x { color: red } .x { color: green }";
        let css_b = ".x { color: blue }";
        let (l1, _) = StyleSheet::parse_with_order_mode(css_a, 0, StyleMode::Lazy);
        let (l2, _) = StyleSheet::parse_with_order_mode(css_b, 0, StyleMode::Lazy);
        let st_lazy = compute_document_styles(&doc2, &[l1, l2]);
        assert_eq!(st_lazy[a].get("color"), Some("blue"));
        let (e1, next) = StyleSheet::parse_with_order_mode(css_a, 0, StyleMode::Eager);
        let (e2, _) = StyleSheet::parse_with_order_mode(css_b, next, StyleMode::Eager);
        let st_eager = compute_document_styles(&doc2, &[e1, e2]);
        assert_eq!(st_eager[a].get("color"), Some("blue"));
        assert_eq!(w585a_digest(&st_lazy), w585a_digest(&st_eager));
    }

    /// W585A-R2: using the sorted plan position as the tiebreak must preserve
    /// the public `StyleRule.order` cascade contract for eager sheets.
    #[test]
    fn w585a_cascade_order_uses_sorted_position() {
        let doc = parse_html("<div class='x'></div>");
        let x = doc.query_selector_all("div").unwrap()[0].as_u32() as usize;
        // Natural order [a(order1), b(order0)] -> sorted [b, a] -> a wins.
        let mut a = StyleSheet::parse(".x { color: red }").unwrap();
        let mut b = StyleSheet::parse(".x { color: blue }").unwrap();
        a.rules[0].order = 1;
        b.rules[0].order = 0;
        let s = compute_document_styles(&doc, &[a, b]);
        assert_eq!(s[x].get("color"), Some("red"));
        let mut a = StyleSheet::parse(".x { color: red }").unwrap();
        let mut b = StyleSheet::parse(".x { color: blue }").unwrap();
        a.rules[0].order = 0;
        b.rules[0].order = 2;
        let s = compute_document_styles(&doc, &[a, b]);
        assert_eq!(s[x].get("color"), Some("blue"));
        // Equal orders: natural order decides (later rule wins).
        let a = StyleSheet::parse(".x { color: red }").unwrap();
        let b = StyleSheet::parse(".x { color: blue }").unwrap();
        let s = compute_document_styles(&doc, &[a, b]);
        assert_eq!(s[x].get("color"), Some("blue"));
    }

    /// W585A-R2: the plan cache and thread-local scratch must be safe under
    /// concurrent cascades on multiple threads (same content hits across them).
    #[test]
    fn w585a_cache_concurrent_threads() {
        clear_cascade_cache();
        let doc = parse_html("<div class='a' id='x'></div>");
        let sheet = std::sync::Arc::new(StyleSheet::parse(".a { color: red } #x { width: 7px }").unwrap());
        let x = doc.get_element_by_id("x").unwrap().as_u32() as usize;
        // Warm the cache so every spawned call is a hit.
        let _ = compute_document_styles(&doc, std::slice::from_ref(&*sheet));
        let b0 = cascade_cache_stats();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let doc = &doc;
                let sheet = sheet.clone();
                scope.spawn(move || {
                    for _ in 0..8 {
                        let st = compute_document_styles(doc, std::slice::from_ref(&*sheet));
                        assert_eq!(st[x].get("color"), Some("red"));
                        assert_eq!(st[x].get("width"), Some("7px"));
                    }
                });
            }
        });
        let b1 = cascade_cache_stats();
        assert_eq!(b1.hits, b0.hits + 32);
        assert_eq!(b1.misses, b0.misses);
        assert!(b1.scratch_fresh >= b0.scratch_fresh);
    }
}
