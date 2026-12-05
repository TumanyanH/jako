// SPDX-License-Identifier: GPL-2.0-only
//! The M9a acceptance-case format (`initramfs/defaults/etc/m9a/cases.txt`), shared
//! by the kernel's boot test and `cargo xtask m9a-reference`, which checks
//! the same cases against a Linux host.
//!
//! ```text
//! # comment
//! $ echo hello         run `/bin/busybox echo hello` (split on spaces)
//! > hello              one expected output line (a newline follows it)
//! \ no newline         the output does not end with a newline
//! ? 0                  the expected exit status (ends the case)
//! ```

use alloc::string::String;
use alloc::vec::Vec;

/// Marker for output that does not end in a newline.
pub const NO_NEWLINE: &str = "\\ no newline";

/// One case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Case<'a> {
    /// The arguments after `busybox`.
    pub args: &'a str,
    /// The expected output bytes.
    pub output: String,
    /// The expected exit status.
    pub status: u64,
    /// The line number of its `$` line (1-based).
    pub line: usize,
}

/// A malformed line: its number and what is wrong.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError {
    /// 1-based line number.
    pub line: usize,
    /// What is wrong.
    pub what: &'static str,
}

/// Parse a cases file.
pub fn parse(text: &str) -> Result<Vec<Case<'_>>, ParseError> {
    let mut cases = Vec::new();
    let mut cur: Option<Case<'_>> = None;
    for (i, raw) in text.lines().enumerate() {
        let line = i + 1;
        let err = |what| ParseError { line, what };
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        if let Some(args) = raw.strip_prefix("$ ") {
            if cur.is_some() {
                return Err(err("case without `?` status"));
            }
            cur = Some(Case {
                args,
                output: String::new(),
                status: 0,
                line,
            });
        } else if let Some(out) = raw.strip_prefix('>') {
            let c = cur.as_mut().ok_or(err("`>` outside a case"))?;
            c.output.push_str(out.strip_prefix(' ').unwrap_or(out));
            c.output.push('\n');
        } else if raw == NO_NEWLINE {
            let c = cur.as_mut().ok_or(err("marker outside a case"))?;
            if c.output.pop() != Some('\n') {
                return Err(err("marker without output"));
            }
        } else if let Some(s) = raw.strip_prefix("? ") {
            let mut c = cur.take().ok_or(err("`?` outside a case"))?;
            c.status = s.trim().parse().map_err(|_| err("bad status"))?;
            cases.push(c);
        } else {
            return Err(err("unknown line"));
        }
    }
    if cur.is_some() {
        return Err(ParseError {
            line: text.lines().count(),
            what: "last case has no `?` status",
        });
    }
    Ok(cases)
}

/// Render one case's expectation lines (for rewriting the file).
pub fn render(args: &str, output: &str, status: u64) -> String {
    let mut s = String::new();
    s.push_str("$ ");
    s.push_str(args);
    s.push('\n');
    let body = output.strip_suffix('\n');
    if let Some(b) = body.or((!output.is_empty()).then_some(output)) {
        for l in b.split('\n') {
            s.push('>');
            if !l.is_empty() {
                s.push(' ');
                s.push_str(l);
            }
            s.push('\n');
        }
    }
    if body.is_none() && !output.is_empty() {
        s.push_str(NO_NEWLINE);
        s.push('\n');
    }
    s.push_str(&alloc::format!("? {status}\n"));
    s
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn parses_cases() {
        let text = "# c\n$ echo a b\n> a b\n? 0\n\n$ false\n? 1\n$ printf x\n> x\n\\ no newline\n? 0\n$ e\n>\n> y\n? 0\n";
        let c = parse(text).unwrap();
        assert_eq!(c.len(), 4);
        assert_eq!(
            (c[0].args, c[0].output.as_str(), c[0].status),
            ("echo a b", "a b\n", 0)
        );
        assert_eq!((c[1].output.as_str(), c[1].status, c[1].line), ("", 1, 6));
        assert_eq!(c[2].output, "x");
        assert_eq!(c[3].output, "\ny\n");
    }

    #[test]
    fn rejects_malformed() {
        assert_eq!(parse("> x\n").unwrap_err().line, 1);
        assert!(parse("$ a\n$ b\n? 0\n").is_err());
        assert!(parse("$ a\n").is_err());
        assert!(parse("$ a\n? x\n").is_err());
    }

    #[test]
    fn render_roundtrips() {
        for out in ["", "a\n", "a\n\nb\n", "x", "a\nb"] {
            let r = render("cmd", out, 3);
            let c = parse(&r).unwrap();
            assert_eq!((c[0].output.as_str(), c[0].status), (out, 3), "{r:?}");
        }
    }
}
