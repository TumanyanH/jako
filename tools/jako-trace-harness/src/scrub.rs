// SPDX-License-Identifier: GPL-2.0-only
//! Removing personal data from recorded paths (ADR-0005).
//!
//! Applied to every path before it is written:
//! 1. explicit `--scrub FROM=TO` prefixes (longest first), then `$HOME` →
//!    `/home/user`;
//! 2. any path component equal to the login name becomes `user`, and one
//!    equal to the host name becomes `host`.
//!
//! `check` re-scans a finished fixture for the home directory, login name
//! and host name, so a fixture is verified before it is committed.

use std::path::Path;

/// Path scrubber.
#[derive(Debug, Default)]
pub struct Scrubber {
    prefixes: Vec<(Vec<u8>, Vec<u8>)>,
    words: Vec<(Vec<u8>, &'static [u8])>,
    home: Option<Vec<u8>>,
}

fn hostname() -> Option<String> {
    let h = std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?;
    let h = h.trim();
    (!h.is_empty()).then(|| h.to_string())
}

impl Scrubber {
    /// A scrubber for the current user, with extra `(from, to)` prefixes.
    pub fn for_current_user(extra: &[(String, String)]) -> Self {
        let mut s = Self::default();
        for (from, to) in extra {
            s.prefixes
                .push((from.clone().into_bytes(), to.clone().into_bytes()));
        }
        if let Some(home) = std::env::var_os("HOME") {
            let home = Path::new(&home)
                .to_string_lossy()
                .trim_end_matches('/')
                .to_string();
            if home.len() > 1 {
                s.prefixes
                    .push((home.clone().into_bytes(), b"/home/user".to_vec()));
                s.home = Some(home.into_bytes());
            }
        }
        s.prefixes.sort_by_key(|(f, _)| std::cmp::Reverse(f.len()));
        if let Some(u) = std::env::var("USER")
            .ok()
            .filter(|u| !u.is_empty() && u != "user")
        {
            s.words.push((u.into_bytes(), b"user"));
        }
        if let Some(h) = hostname().filter(|h| h != "host" && h != "localhost") {
            s.words.push((h.into_bytes(), b"host"));
        }
        s
    }

    /// Scrubs one path.
    pub fn apply(&self, path: &[u8]) -> Vec<u8> {
        let mut p = path.to_vec();
        for (from, to) in &self.prefixes {
            if let Some(rest) = p.strip_prefix(from.as_slice())
                && (rest.is_empty() || rest.first() == Some(&b'/'))
            {
                let mut out = to.clone();
                out.extend_from_slice(rest);
                p = out;
                break;
            }
        }
        if self.words.is_empty() {
            return p;
        }
        let parts: Vec<&[u8]> = p.split(|b| *b == b'/').collect();
        let mut out = Vec::with_capacity(p.len());
        for (i, c) in parts.iter().enumerate() {
            if i > 0 {
                out.push(b'/');
            }
            match self.words.iter().find(|(w, _)| w.as_slice() == *c) {
                Some((_, to)) => out.extend_from_slice(to),
                None => out.extend_from_slice(c),
            }
        }
        out
    }

    /// Lines of `text` that still contain personal data.
    pub fn leaks(&self, text: &str) -> Vec<(usize, String)> {
        let mut found = Vec::new();
        for (n, line) in text.lines().enumerate() {
            if line.starts_with('#') {
                continue;
            }
            let bytes = line.as_bytes();
            let home = self
                .home
                .as_deref()
                .is_some_and(|h| bytes.windows(h.len()).any(|w| w == h));
            let word = self
                .words
                .iter()
                .find(|(w, _)| line.split(['/', ' ']).any(|c| c.as_bytes() == w.as_slice()));
            if home || word.is_some() {
                found.push((n + 1, line.to_string()));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s() -> Scrubber {
        Scrubber {
            prefixes: vec![
                (b"/tmp/x/work".to_vec(), b"/work".to_vec()),
                (b"/home/alice".to_vec(), b"/home/user".to_vec()),
            ],
            words: vec![(b"alice".to_vec(), b"user"), (b"box".to_vec(), b"host")],
            home: Some(b"/home/alice".to_vec()),
        }
    }

    #[test]
    fn scrubs() {
        let s = s();
        assert_eq!(s.apply(b"/home/alice/.config/a"), b"/home/user/.config/a");
        assert_eq!(s.apply(b"/home/alicex/a"), b"/home/alicex/a");
        assert_eq!(s.apply(b"/tmp/x/work/n.md"), b"/work/n.md");
        assert_eq!(s.apply(b"/var/mail/alice"), b"/var/mail/user");
        assert_eq!(s.apply(b"/etc/box/alice-x"), b"/etc/host/alice-x");
    }

    #[test]
    fn finds_leaks() {
        let s = s();
        let text =
            "# alice\napp x\n0 open ok /home/alice/a\n0 open ok /a/alice\n0 open ok /a/alice-b\n";
        let l: Vec<usize> = s.leaks(text).into_iter().map(|(n, _)| n).collect();
        assert_eq!(l, [3, 4]);
    }
}
