// SPDX-License-Identifier: GPL-2.0-only
//! The trace fixture format: line-based text, so recorded traces can be
//! reviewed (and their scrubbing checked) by eye and in diffs.
//!
//! ```text
//! # comment
//! jako-trace 1
//! app nvim
//! session
//! 0 T start
//! 812 open ok /usr/share/nvim/runtime/filetype.lua
//! 35 stat noent /home/<user>/.config/nvim/init.lua
//! 640012 T idle
//! ```
//!
//! - `jako-trace 1` is the version line, followed by `app <name>`.
//! - `session` starts one run of the app. Each record starts with the
//!   time since the previous record of the session, in microseconds.
//! - `T <trigger>`: `start`, `idle` or `input:<code>`.
//! - `<op> <outcome> <path>`: `op` is an [`OpKind::name`], `outcome` is
//!   `ok`, `noent`, `acces` or `err`, and the path is the rest of the
//!   line with `\\`, `\n`, `\r`, `\t` and `\xHH` escapes.

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use jako_intent_graph::{OpKind, Trigger};

/// The format version this module reads and writes.
pub const FORMAT_VERSION: u32 = 1;

/// How a recorded operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Success.
    Ok,
    /// No such file or directory.
    NoEnt,
    /// Permission denied.
    Denied,
    /// Any other error.
    Err,
}

impl Outcome {
    /// The fixture spelling.
    pub const fn name(self) -> &'static str {
        match self {
            Outcome::Ok => "ok",
            Outcome::NoEnt => "noent",
            Outcome::Denied => "acces",
            Outcome::Err => "err",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        [Outcome::Ok, Outcome::NoEnt, Outcome::Denied, Outcome::Err]
            .into_iter()
            .find(|o| o.name() == s)
    }
}

/// One record, with its absolute time within the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// A trigger.
    Trigger {
        /// Nanoseconds since the session start.
        ts_ns: u64,
        /// The trigger.
        trigger: Trigger,
    },
    /// An operation.
    Op {
        /// Nanoseconds since the session start.
        ts_ns: u64,
        /// The kind.
        op: OpKind,
        /// How it ended.
        outcome: Outcome,
        /// The path (scrubbed, untemplated).
        path: String,
    },
}

/// One run of the app.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Session {
    /// Records in order.
    pub records: Vec<Record>,
}

/// A parsed fixture.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Trace {
    /// The app name.
    pub app: String,
    /// Its sessions.
    pub sessions: Vec<Session>,
}

impl Trace {
    /// Number of operation records.
    pub fn ops(&self) -> usize {
        self.sessions
            .iter()
            .flat_map(|s| &s.records)
            .filter(|r| matches!(r, Record::Op { .. }))
            .count()
    }
}

/// What went wrong, and on which (1-based) line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParseError {
    /// Line number.
    pub line: usize,
    /// The problem.
    pub kind: ParseErrorKind,
}

/// Kinds of parse error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseErrorKind {
    /// Missing or unsupported version line.
    Version,
    /// Missing `app` line.
    App,
    /// A record before the first `session`.
    NoSession,
    /// A malformed record.
    Record,
    /// A bad escape in a path.
    Escape,
    /// Allocation failed.
    OutOfMemory,
}

fn trigger_name(t: Trigger, out: &mut String) {
    match t {
        Trigger::AppStart => out.push_str("start"),
        Trigger::IdleResume => out.push_str("idle"),
        Trigger::Input(c) => {
            let _ = write!(out, "input:{c}");
        }
    }
}

fn parse_trigger(s: &str) -> Option<Trigger> {
    match s {
        "start" => Some(Trigger::AppStart),
        "idle" => Some(Trigger::IdleResume),
        _ => s.strip_prefix("input:")?.parse().ok().map(Trigger::Input),
    }
}

/// Parses a fixture.
pub fn parse(text: &str) -> Result<Trace, ParseError> {
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(i, l)| (i + 1, l))
        .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'));
    let err = |line, kind| ParseError { line, kind };

    let (n, v) = lines.next().ok_or(err(1, ParseErrorKind::Version))?;
    if v != "jako-trace 1" {
        return Err(err(n, ParseErrorKind::Version));
    }
    let (n, a) = lines.next().ok_or(err(n, ParseErrorKind::App))?;
    let app = a
        .strip_prefix("app ")
        .filter(|s| !s.is_empty())
        .ok_or(err(n, ParseErrorKind::App))?;
    let mut trace = Trace {
        app: app.into(),
        sessions: Vec::new(),
    };
    let mut ts_ns = 0u64;
    for (n, line) in lines {
        if line == "session" {
            trace
                .sessions
                .try_reserve(1)
                .map_err(|_| err(n, ParseErrorKind::OutOfMemory))?;
            trace.sessions.push(Session::default());
            ts_ns = 0;
            continue;
        }
        let session = trace
            .sessions
            .last_mut()
            .ok_or(err(n, ParseErrorKind::NoSession))?;
        let mut parts = line.splitn(3, ' ');
        let delta: u64 = parts
            .next()
            .and_then(|d| d.parse().ok())
            .ok_or(err(n, ParseErrorKind::Record))?;
        ts_ns = ts_ns.saturating_add(delta.saturating_mul(1000));
        let head = parts.next().ok_or(err(n, ParseErrorKind::Record))?;
        let rest = parts.next().ok_or(err(n, ParseErrorKind::Record))?;
        let rec = if head == "T" {
            Record::Trigger {
                ts_ns,
                trigger: parse_trigger(rest).ok_or(err(n, ParseErrorKind::Record))?,
            }
        } else {
            let op = OpKind::from_name(head).ok_or(err(n, ParseErrorKind::Record))?;
            let (outcome, path) = rest.split_once(' ').ok_or(err(n, ParseErrorKind::Record))?;
            let outcome = Outcome::parse(outcome).ok_or(err(n, ParseErrorKind::Record))?;
            let path = unescape(path).ok_or(err(n, ParseErrorKind::Escape))?;
            Record::Op {
                ts_ns,
                op,
                outcome,
                path,
            }
        };
        session
            .records
            .try_reserve(1)
            .map_err(|_| err(n, ParseErrorKind::OutOfMemory))?;
        session.records.push(rec);
    }
    Ok(trace)
}

fn unescape(s: &str) -> Option<String> {
    let mut bytes: Vec<u8> = Vec::new();
    bytes.try_reserve(s.len()).ok()?;
    let mut it = s.bytes();
    while let Some(b) = it.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        let out = match it.next()? {
            b'\\' => b'\\',
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'x' => {
                let hi = char::from(it.next()?).to_digit(16)?;
                let lo = char::from(it.next()?).to_digit(16)?;
                (hi * 16 + lo) as u8
            }
            _ => return None,
        };
        bytes.push(out);
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Appends `path` (raw bytes) to `out` in escaped form.
pub fn escape_into(path: &[u8], out: &mut String) {
    // Valid UTF-8 runs are copied; everything else is `\xHH`.
    for chunk in path.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c.is_control() => {
                    let mut buf = [0u8; 4];
                    for b in c.encode_utf8(&mut buf).bytes() {
                        let _ = write!(out, "\\x{b:02x}");
                    }
                }
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
}

/// Incremental fixture writer.
#[derive(Debug, Default)]
pub struct Writer {
    /// The text written so far.
    pub out: String,
    last_ns: u64,
}

impl Writer {
    /// Starts a fixture for `app`, after optional `#` comment lines.
    pub fn new(app: &str, comments: &[&str]) -> Self {
        let mut w = Self::default();
        for c in comments {
            let _ = writeln!(w.out, "# {c}");
        }
        let _ = writeln!(w.out, "jako-trace {FORMAT_VERSION}\napp {app}");
        w
    }

    /// Continues an existing fixture (already validated by the caller).
    pub fn append_to(existing: String) -> Self {
        let mut out = existing;
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        Self { out, last_ns: 0 }
    }

    /// Starts a session at time `ts_ns` (any clock).
    pub fn session(&mut self, ts_ns: u64) {
        self.out.push_str("session\n");
        self.last_ns = ts_ns;
    }

    fn delta(&mut self, ts_ns: u64) {
        let d = ts_ns.saturating_sub(self.last_ns) / 1000;
        // Keep sub-microsecond remainders so deltas do not drift.
        self.last_ns = self.last_ns.saturating_add(d * 1000);
        let _ = write!(self.out, "{d} ");
    }

    /// Writes a trigger.
    pub fn trigger(&mut self, ts_ns: u64, t: Trigger) {
        self.delta(ts_ns);
        self.out.push_str("T ");
        trigger_name(t, &mut self.out);
        self.out.push('\n');
    }

    /// Writes an operation.
    pub fn op(&mut self, ts_ns: u64, op: OpKind, outcome: Outcome, path: &[u8]) {
        self.delta(ts_ns);
        let _ = write!(self.out, "{} {} ", op.name(), outcome.name());
        escape_into(path, &mut self.out);
        self.out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn round_trip() {
        let mut w = Writer::new("ed", &["SPDX-License-Identifier: GPL-2.0-only"]);
        w.session(5_000);
        w.trigger(5_000, Trigger::AppStart);
        w.op(6_500, OpKind::Open, Outcome::Ok, b"/a b/c\\d\ne\xff");
        w.op(9_000, OpKind::Stat, Outcome::NoEnt, b"/x");
        w.trigger(900_009_000, Trigger::Input(3));
        let t = parse(&w.out).unwrap();
        assert_eq!(t.app, "ed");
        assert_eq!(t.ops(), 2);
        let r = &t.sessions[0].records;
        assert_eq!(
            r[1],
            Record::Op {
                ts_ns: 1_000,
                op: OpKind::Open,
                outcome: Outcome::Ok,
                path: "/a b/c\\d\ne\u{fffd}".into()
            }
        );
        assert!(matches!(r[2], Record::Op { ts_ns: 4_000, .. }));
        assert_eq!(
            r[3],
            Record::Trigger {
                ts_ns: 900_004_000,
                trigger: Trigger::Input(3)
            }
        );
    }

    #[test]
    fn errors_have_lines() {
        assert_eq!(parse("").unwrap_err().kind, ParseErrorKind::Version);
        let e = parse("jako-trace 1\napp x\n0 T start\n").unwrap_err();
        assert_eq!((e.line, e.kind), (3, ParseErrorKind::NoSession));
        let e = parse("jako-trace 1\napp x\nsession\n0 open ok /a\\q\n").unwrap_err();
        assert_eq!((e.line, e.kind), (4, ParseErrorKind::Escape));
        let e = parse("jako-trace 1\napp x\nsession\n0 frob ok /a\n").unwrap_err();
        assert_eq!(e.kind, ParseErrorKind::Record);
    }
}
