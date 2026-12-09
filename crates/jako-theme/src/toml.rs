// SPDX-License-Identifier: MIT OR Apache-2.0
//! The subset of TOML a theme file uses.
//!
//! Supported: `# comments`, `[table]` headers (one level), and
//! `key = value` lines where the key is bare (`A-Za-z0-9_-`) or a basic
//! quoted string, and the value is a basic string (`"..."` with `\"`,
//! `\\`, `\n`, `\t`), an integer, or `true`/`false`. That is valid TOML,
//! so the same files can be edited with any TOML tool.
//!
//! Errors are per line and never stop the parse: a theme with a broken
//! line still renders, with its defaults (ARCHITECTURE §16).

use alloc::string::String;
use alloc::vec::Vec;

/// A value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    /// A string.
    Str(String),
    /// An integer.
    Int(i64),
    /// A boolean.
    Bool(bool),
}

/// One `key = value` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The table it is in (`""` before the first header).
    pub table: String,
    /// The key, unquoted.
    pub key: String,
    /// The value.
    pub value: Value,
    /// 1-based line number.
    pub line: usize,
}

/// A line that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineError {
    /// 1-based line number.
    pub line: usize,
    /// What is wrong.
    pub what: &'static str,
}

/// Parse `text` into entries, collecting per-line errors.
pub fn parse(text: &str) -> (Vec<Entry>, Vec<LineError>) {
    let mut entries = Vec::new();
    let mut errors = Vec::new();
    let mut table = String::new();
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let s = raw.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if let Some(rest) = s.strip_prefix('[') {
            let Some(end) = rest.find(']') else {
                errors.push(LineError {
                    line,
                    what: "unterminated table header",
                });
                continue;
            };
            let name = rest[..end].trim();
            let after = rest[end + 1..].trim();
            if !after.is_empty() && !after.starts_with('#') {
                errors.push(LineError {
                    line,
                    what: "text after a table header",
                });
                continue;
            }
            if name.is_empty() || !name.chars().all(bare) {
                errors.push(LineError {
                    line,
                    what: "bad table name",
                });
                continue;
            }
            table = String::from(name);
            continue;
        }
        match entry(s) {
            Ok((key, value)) => entries.push(Entry {
                table: table.clone(),
                key,
                value,
                line,
            }),
            Err(what) => errors.push(LineError { line, what }),
        }
    }
    (entries, errors)
}

fn bare(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

fn entry(s: &str) -> Result<(String, Value), &'static str> {
    let (key, rest) = if let Some(q) = s.strip_prefix('"') {
        let (k, used) = string(q)?;
        (k, &q[used..])
    } else {
        let end = s.find(|c: char| !bare(c)).unwrap_or(s.len());
        if end == 0 {
            return Err("missing key");
        }
        (String::from(&s[..end]), &s[end..])
    };
    let rest = rest.trim_start();
    let rest = rest.strip_prefix('=').ok_or("expected `=`")?.trim_start();
    let (value, used) = if let Some(q) = rest.strip_prefix('"') {
        let (v, used) = string(q)?;
        (Value::Str(v), used + 1)
    } else {
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '#')
            .unwrap_or(rest.len());
        let word = &rest[..end];
        let v = match word {
            "true" => Value::Bool(true),
            "false" => Value::Bool(false),
            _ => Value::Int(int(word).ok_or("expected a string, integer or boolean")?),
        };
        (v, end)
    };
    let tail = rest[used..].trim();
    if !tail.is_empty() && !tail.starts_with('#') {
        return Err("text after the value");
    }
    Ok((key, value))
}

/// A basic string after its opening quote: the string and the bytes used,
/// including the closing quote.
fn string(s: &str) -> Result<(String, usize), &'static str> {
    let mut out = String::new();
    let mut chars = s.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Ok((out, i + 1)),
            '\\' => match chars.next() {
                Some((_, '"')) => out.push('"'),
                Some((_, '\\')) => out.push('\\'),
                Some((_, 'n')) => out.push('\n'),
                Some((_, 't')) => out.push('\t'),
                _ => return Err("unsupported escape"),
            },
            c => out.push(c),
        }
    }
    Err("unterminated string")
}

fn int(w: &str) -> Option<i64> {
    let w = w.replace('_', "");
    let (neg, digits) = match w.strip_prefix('-') {
        Some(d) => (true, d),
        None => (false, w.strip_prefix('+').unwrap_or(&w)),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut v: i64 = 0;
    for b in digits.bytes() {
        v = v.checked_mul(10)?.checked_add(i64::from(b - b'0'))?;
    }
    Some(if neg { -v } else { v })
}

/// Quote `s` as a TOML basic string.
pub fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}
