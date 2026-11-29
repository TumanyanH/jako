// SPDX-License-Identifier: GPL-2.0-only
//! Path templating (ARCHITECTURE §11).
//!
//! Rules, applied per path component after lexical normalization
//! (`//`, `.` and `..` are resolved without touching the filesystem):
//!
//! | Rule | Example |
//! |---|---|
//! | the component after `/home/` is the user | `/home/alice` → `/home/<user>` |
//! | a UUID stem | `0c9f…-…-…-…-…` → `<uuid>` |
//! | a hex stem of 16+ characters with a digit | `a3f9…e1` → `<hash>` |
//! | an all-digit stem | `/proc/4242/stat` → `/proc/<n>/stat` |
//! | a date inside a stem (`YYYY-MM-DD`, `YYYY_MM_DD`, `YYYYMMDD`) | `2026-11-29.md` → `<date>.md` |
//! | any other run of 3+ digits | `log-00412.txt` → `log-<n>.txt` |
//! | **extension class**: once more than `collapse_after` distinct names with the same extension were seen in one directory, the last component becomes `<*>.ext` | `notes/a.md`, `notes/b.md`, … → `notes/<*>.md` |
//!
//! Short digit runs are kept, so version-like names (`libc.so.6`,
//! `python3.12`, `x86_64`) stay concrete. The extension class is the only
//! stateful rule: [`DirStats`] remembers a bounded set of stem hashes per
//! `(directory template, extension)`.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{Oom, grow_for};

/// Placeholders the templater emits.
pub const PLACEHOLDERS: [&str; 6] = ["<user>", "<uuid>", "<hash>", "<n>", "<date>", "<*>"];

/// Whether a template still contains a placeholder (so it cannot be used
/// as a concrete path for prefetching).
pub fn is_concrete(template: &str) -> bool {
    !PLACEHOLDERS.iter().any(|p| template.contains(p))
}

/// Maximum names remembered per directory and extension.
pub const MAX_COLLAPSE: usize = 64;

#[derive(Debug, Clone, Copy)]
struct DirRow {
    key: u64,
    collapsed: bool,
    len: u8,
    names: [u32; MAX_COLLAPSE],
}

/// Per-directory name cardinality, for the extension-class rule.
#[derive(Debug, Default)]
pub struct DirStats {
    rows: Vec<DirRow>,
}

impl DirStats {
    /// Heap bytes held.
    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * core::mem::size_of::<DirRow>()
    }

    /// Number of tracked directories.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether nothing is tracked.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// Forgets directories that have not collapsed. Returns whether
    /// anything was dropped.
    pub fn prune(&mut self) -> bool {
        let before = self.rows.len();
        self.rows.retain(|r| r.collapsed);
        if self.rows.len() == before && !self.rows.is_empty() {
            self.rows.clear();
        }
        self.rows.shrink_to_fit();
        self.rows.len() != before
    }

    /// Releases spare capacity.
    pub fn prune_capacity(&mut self) {
        self.rows.shrink_to_fit();
    }

    /// Records `stem` under `key`; returns whether the key is collapsed.
    fn note(&mut self, key: u64, stem: &[u8], threshold: usize) -> Result<bool, Oom> {
        if threshold == 0 {
            return Ok(false);
        }
        let h = jako_intent_graph::fnv1a64(stem) as u32;
        let idx = match self.rows.binary_search_by_key(&key, |r| r.key) {
            Ok(i) => i,
            Err(i) => {
                grow_for(&mut self.rows, 1)?;
                self.rows.insert(
                    i,
                    DirRow {
                        key,
                        collapsed: false,
                        len: 0,
                        names: [0; MAX_COLLAPSE],
                    },
                );
                i
            }
        };
        let Some(row) = self.rows.get_mut(idx) else {
            return Ok(false);
        };
        if row.collapsed {
            return Ok(true);
        }
        let len = usize::from(row.len);
        if row.names.get(..len).is_some_and(|n| n.contains(&h)) {
            return Ok(false);
        }
        if len >= threshold.min(MAX_COLLAPSE) {
            row.collapsed = true;
            return Ok(true);
        }
        if let Some(slot) = row.names.get_mut(len) {
            *slot = h;
            row.len += 1;
        }
        Ok(false)
    }
}

/// Writes the template of `path` into `out` (cleared first).
///
/// `collapse_after` = 0 disables the extension-class rule.
pub fn template(
    path: &str,
    stats: &mut DirStats,
    collapse_after: usize,
    out: &mut String,
) -> Result<(), Oom> {
    out.clear();
    out.try_reserve(path.len() + 16).map_err(|_| Oom)?;

    // Lexical normalization into component byte ranges.
    let bytes = path.as_bytes();
    let absolute = bytes.first() == Some(&b'/');
    let mut comps: Vec<(usize, usize)> = Vec::new();
    comps
        .try_reserve(path.bytes().filter(|b| *b == b'/').count() + 1)
        .map_err(|_| Oom)?;
    let mut start = 0;
    for (i, b) in bytes
        .iter()
        .enumerate()
        .chain(core::iter::once((bytes.len(), &b'/')))
    {
        if *b != b'/' {
            continue;
        }
        let c = bytes.get(start..i).unwrap_or(&[]);
        match c {
            b"" | b"." => {}
            b".." => {
                if comps.pop().is_none() && !absolute {
                    comps.push((start, i));
                }
            }
            _ => comps.push((start, i)),
        }
        start = i + 1;
    }

    let last = comps.len().saturating_sub(1);
    let mut after_home = false;
    for (n, (s, e)) in comps.iter().enumerate() {
        let c = path.get(*s..*e).unwrap_or("");
        if absolute || n > 0 {
            out.push('/');
        }
        if after_home && n == 1 {
            out.push_str("<user>");
            after_home = false;
            continue;
        }
        after_home = absolute && n == 0 && c == "home";

        let (stem, ext) = split_ext(c);
        let dir_len = out.len().saturating_sub(1);
        if n == last && !comps.is_empty() {
            let key = dir_key(out.get(..dir_len).unwrap_or(""), ext);
            if stats.note(key, stem.as_bytes(), collapse_after)? {
                out.push_str("<*>");
                push_ext(out, ext);
                continue;
            }
        }
        template_stem(stem, out);
        push_ext(out, ext);
    }
    if comps.is_empty() && absolute {
        out.push('/');
    }
    Ok(())
}

fn push_ext(out: &mut String, ext: &str) {
    if !ext.is_empty() {
        out.push('.');
        out.push_str(ext);
    }
}

fn dir_key(dir: &str, ext: &str) -> u64 {
    let mut h = jako_intent_graph::fnv1a64(dir.as_bytes());
    h ^= jako_intent_graph::fnv1a64(ext.as_bytes()).rotate_left(1);
    h
}

/// Splits `name.ext` where `ext` is 1–8 ASCII alphanumerics and the name
/// is not empty (so `.bashrc` has no extension).
fn split_ext(c: &str) -> (&str, &str) {
    match c.rfind('.') {
        Some(i) if i > 0 => {
            let ext = c.get(i + 1..).unwrap_or("");
            if (1..=8).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                (c.get(..i).unwrap_or(c), ext)
            } else {
                (c, "")
            }
        }
        _ => (c, ""),
    }
}

fn is_uuid(s: &[u8]) -> bool {
    s.len() == 36
        && s.iter().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => *b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn is_hash(s: &[u8]) -> bool {
    s.len() >= 16 && s.iter().all(u8::is_ascii_hexdigit) && s.iter().any(u8::is_ascii_digit)
}

/// Length of a date at the start of `s`, if any.
fn date_len(s: &[u8]) -> Option<usize> {
    let d = |i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
    let year = (0..4).all(d) && matches!(s.get(..2), Some(b"19" | b"20"));
    if !year {
        return None;
    }
    let sep = s.get(4).copied();
    if matches!(sep, Some(b'-' | b'_'))
        && d(5)
        && d(6)
        && s.get(7) == sep.as_ref()
        && d(8)
        && d(9)
        && !d(10)
    {
        return Some(10);
    }
    if (4..8).all(d) && !d(8) {
        let month = s.get(4..6)?;
        if month >= b"01".as_slice() && month <= b"12".as_slice() {
            return Some(8);
        }
    }
    None
}

fn template_stem(stem: &str, out: &mut String) {
    let b = stem.as_bytes();
    if is_uuid(b) {
        out.push_str("<uuid>");
        return;
    }
    if is_hash(b) {
        out.push_str("<hash>");
        return;
    }
    if !b.is_empty() && b.iter().all(u8::is_ascii_digit) {
        out.push_str("<n>");
        return;
    }
    let mut i = 0;
    let mut lit = 0;
    while i < b.len() {
        let starts_run = b.get(i).is_some_and(u8::is_ascii_digit)
            && (i == 0 || !b.get(i - 1).is_some_and(u8::is_ascii_digit));
        if starts_run {
            let rest = b.get(i..).unwrap_or(&[]);
            let (len, ph) = match date_len(rest) {
                Some(n) => (n, "<date>"),
                None => (
                    rest.iter().take_while(|c| c.is_ascii_digit()).count(),
                    "<n>",
                ),
            };
            if ph == "<date>" || len >= 3 {
                out.push_str(stem.get(lit..i).unwrap_or(""));
                out.push_str(ph);
                i += len;
                lit = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(stem.get(lit..).unwrap_or(""));
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn t(path: &str) -> String {
        let mut s = String::new();
        template(path, &mut DirStats::default(), 0, &mut s).unwrap();
        s
    }

    #[test]
    fn rules() {
        assert_eq!(
            t("/home/alice/notes/2026-11-29.md"),
            "/home/<user>/notes/<date>.md"
        );
        assert_eq!(t("/home/bob"), "/home/<user>");
        assert_eq!(t("/proc/4242/stat"), "/proc/<n>/stat");
        assert_eq!(t("/run/user/1000/bus"), "/run/user/<n>/bus");
        assert_eq!(t("/usr/lib/libc.so.6"), "/usr/lib/libc.so.6");
        assert_eq!(t("/usr/lib/python3.12/os.py"), "/usr/lib/python3.12/os.py");
        assert_eq!(t("/tmp/log-00412.txt"), "/tmp/log-<n>.txt");
        assert_eq!(t("/var/20261129/x"), "/var/<n>/x");
        assert_eq!(t("/var/backup-20261129.tar"), "/var/backup-<date>.tar");
        assert_eq!(t("/var/backup_2026_11_29_b"), "/var/backup_<date>_b");
        assert_eq!(
            t("/c/0c9f3e2a-1b2c-4d5e-8f90-a1b2c3d4e5f6.json"),
            "/c/<uuid>.json"
        );
        assert_eq!(
            t("/git/objects/ab/cdef0123456789abcdef"),
            "/git/objects/ab/<hash>"
        );
        assert_eq!(t("/a//b/./c/../d"), "/a/b/d");
        assert_eq!(t("/.."), "/");
        assert_eq!(t("/"), "/");
        assert_eq!(t("rel/../../x"), "../x");
        assert_eq!(t("/home/.bashrc"), "/home/<user>");
        assert_eq!(t("/etc/.bashrc"), "/etc/.bashrc");
        assert_eq!(t("/x/ünï/日本-12345"), "/x/ünï/日本-<n>");
    }

    #[test]
    fn extension_class_collapses_after_threshold() {
        let mut stats = DirStats::default();
        let mut s = String::new();
        let mut run = |p: &str| {
            template(p, &mut stats, 3, &mut s).unwrap();
            s.clone()
        };
        assert_eq!(run("/n/a.md"), "/n/a.md");
        assert_eq!(run("/n/b.md"), "/n/b.md");
        assert_eq!(run("/n/a.md"), "/n/a.md");
        assert_eq!(run("/n/c.md"), "/n/c.md");
        assert_eq!(run("/n/x.txt"), "/n/x.txt");
        assert_eq!(run("/n/d.md"), "/n/<*>.md");
        assert_eq!(run("/n/a.md"), "/n/<*>.md");
        assert_eq!(run("/n/y.txt"), "/n/y.txt");
        assert_eq!(run("/m/a.md"), "/m/a.md");
        assert!(!is_concrete("/n/<*>.md"));
        assert!(is_concrete("/n/a.md"));
    }
}
