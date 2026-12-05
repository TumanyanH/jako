// SPDX-License-Identifier: MIT OR Apache-2.0
//! Jako settings (U4, ADR-0047).
//!
//! A settings file lives in `/etc` (in the Linux view; `/cfg/system/etc`
//! natively): the configuration layer over the OS image's defaults
//! (ARCHITECTURE §15, M10). Its default is the same path under
//! `/os/defaults/etc`. The format is one `key = value` per line, the value
//! optionally in double quotes; `#` starts a comment. Editing keeps
//! comments and the order of the other lines.
//!
//! - [`Setting`] and [`DESKTOP`]: what the Settings app shows, with each
//!   setting's default and choices.
//! - [`get`] and [`set`]: read and change one key in a file's text.
//! - History: every change keeps the file's previous text as version
//!   `n` in [`HISTORY_DIR`], so any earlier version can be restored;
//!   [`version_name`] and [`parse_version`] name them.
#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;

/// The desktop settings file, relative to `/etc`.
pub const DESKTOP_FILE: &str = "jako/desktop.conf";
/// Where earlier versions of settings files are kept, relative to
/// `/cfg/system` (natively): `history/<file with / as _>/<version>`.
pub const HISTORY_DIR: &str = "history";

/// What values a setting takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// One of these.
    Choice(&'static [&'static str]),
    /// One of the installed themes (the list is read at run time).
    Theme,
}

/// One setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    /// Its key in the file.
    pub key: &'static str,
    /// What the Settings app calls it.
    pub label: &'static str,
    /// Its value when the file doesn't set it.
    pub default: &'static str,
    /// Its values.
    pub kind: Kind,
}

/// The desktop settings (`/etc/jako/desktop.conf`).
pub const DESKTOP: &[Setting] = &[
    Setting {
        key: "theme",
        label: "Theme",
        default: "jako-dark",
        kind: Kind::Theme,
    },
    Setting {
        key: "clock",
        label: "Clock",
        default: "uptime",
        kind: Kind::Choice(&["uptime", "hidden"]),
    },
];

/// The setting called `key`.
pub fn setting(key: &str) -> Option<&'static Setting> {
    DESKTOP.iter().find(|s| s.key == key)
}

/// `key` and value of a line, if it sets one.
fn line_kv(line: &str) -> Option<(&str, &str)> {
    let body = line.split('#').next().unwrap_or("").trim();
    let (k, v) = body.split_once('=')?;
    let k = k.trim();
    let v = v.trim();
    let v = v
        .strip_prefix('"')
        .and_then(|x| x.strip_suffix('"'))
        .unwrap_or(v);
    (!k.is_empty()).then_some((k, v))
}

/// The value `text` gives `key` (the last line that sets it).
pub fn get<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(line_kv)
        .filter(|(k, _)| *k == key)
        .map(|(_, v)| v)
        .next_back()
}

/// The value of setting `s`: from `text`, else its default.
pub fn value<'a>(text: Option<&'a str>, s: &'a Setting) -> &'a str {
    text.and_then(|t| get(t, s.key)).unwrap_or(s.default)
}

/// Whether `v` is a value a file may hold: printable, no quotes or `#`.
pub fn value_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_graphic() && c != '"' && c != '#' || c == ' ')
}

/// `text` with `key` set to `value`: the line that set it is replaced (the
/// others that did are removed), or a line is added at the end.
pub fn set(text: &str, key: &str, value: &str) -> String {
    let mut out = String::new();
    let mut done = false;
    for line in text.lines() {
        if line_kv(line).is_some_and(|(k, _)| k == key) {
            if !done {
                push_kv(&mut out, key, value);
                done = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !done {
        push_kv(&mut out, key, value);
    }
    out
}

fn push_kv(out: &mut String, key: &str, value: &str) {
    out.push_str(key);
    out.push_str(" = \"");
    out.push_str(value);
    out.push_str("\"\n");
}

/// The history directory of settings file `file` (relative to `/etc`).
pub fn history_of(file: &str) -> String {
    let mut s = String::from(HISTORY_DIR);
    s.push('/');
    s.extend(file.chars().map(|c| if c == '/' { '_' } else { c }));
    s
}

/// The file name of version `n` (sorts in order).
pub fn version_name(n: u32) -> String {
    let mut s = String::new();
    let digits = [n / 1000 % 10, n / 100 % 10, n / 10 % 10, n % 10];
    for d in digits {
        s.push(char::from(b'0' + d as u8));
    }
    s
}

/// The version a file name is, if it is one.
pub fn parse_version(name: &str) -> Option<u32> {
    (name.len() == 4 && name.bytes().all(|b| b.is_ascii_digit()))
        .then(|| name.parse().ok())
        .flatten()
}

/// The versions among directory entries `names`, oldest first.
pub fn versions<'a>(names: impl Iterator<Item = &'a str>) -> Vec<u32> {
    let mut v: Vec<u32> = names.filter_map(parse_version).collect();
    v.sort_unstable();
    v
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
