// SPDX-License-Identifier: GPL-2.0-only
//! Lexical path normalization.
//!
//! Jako has no symbolic links, so a path can be normalized without looking
//! at the filesystem: `.` is dropped, `..` removes the previous component,
//! and `..` at the root stays at the root (as in POSIX). The result is an
//! absolute path that the kernel resolves from the root.

use alloc::string::String;
use alloc::vec::Vec;

/// Longest accepted path (`PATH_MAX`).
pub const PATH_MAX: usize = 4096;

/// Why a path was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// The empty path (`ENOENT`).
    Empty,
    /// Longer than [`PATH_MAX`] (`ENAMETOOLONG`).
    TooLong,
}

/// A normalized absolute path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Normal {
    /// Starts with `/`; no `.`, `..` or empty components; no trailing `/`
    /// except for the root itself.
    pub path: String,
    /// The original ended in `/` (or `/.`, `/..`): the target must be a
    /// directory.
    pub must_dir: bool,
}

impl Normal {
    /// The path without its leading `/` (empty for the root), as the
    /// kernel's resolver takes it.
    pub fn relative(&self) -> &str {
        self.path.strip_prefix('/').unwrap_or(&self.path)
    }

    /// The parent directory and the final name. `None` for the root.
    pub fn split(&self) -> Option<(&str, &str)> {
        let (dir, name) = self.path.rsplit_once('/')?;
        if name.is_empty() {
            return None;
        }
        Some((if dir.is_empty() { "/" } else { dir }, name))
    }
}

/// Normalize `path` against the working directory `cwd` (itself normal).
pub fn normalize(cwd: &str, path: &str) -> Result<Normal, PathError> {
    if path.is_empty() {
        return Err(PathError::Empty);
    }
    if path.len() > PATH_MAX {
        return Err(PathError::TooLong);
    }
    let mut parts: Vec<&str> = Vec::new();
    if !path.starts_with('/') {
        parts.extend(cwd.split('/').filter(|c| !c.is_empty()));
    }
    let mut must_dir = path.ends_with('/');
    for comp in path.split('/') {
        match comp {
            "" => {}
            "." => must_dir = true,
            ".." => {
                parts.pop();
                must_dir = true;
            }
            name => {
                parts.push(name);
                must_dir = false;
            }
        }
    }
    must_dir |= path.ends_with('/');
    let mut out = String::new();
    for p in &parts {
        out.push('/');
        out.push_str(p);
    }
    if out.is_empty() {
        out.push('/');
    }
    if out.len() > PATH_MAX {
        return Err(PathError::TooLong);
    }
    Ok(Normal {
        path: out,
        must_dir,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn n(cwd: &str, p: &str) -> (String, bool) {
        let r = normalize(cwd, p).unwrap();
        (r.path, r.must_dir)
    }

    #[test]
    fn normalizes() {
        assert_eq!(n("/", "/bin/busybox"), ("/bin/busybox".into(), false));
        assert_eq!(n("/tmp", "a/./b"), ("/tmp/a/b".into(), false));
        assert_eq!(n("/tmp", ".."), ("/".into(), true));
        assert_eq!(n("/", "../../etc"), ("/etc".into(), false));
        assert_eq!(n("/tmp/x", "../y/"), ("/tmp/y".into(), true));
        assert_eq!(n("/a", "."), ("/a".into(), true));
        assert_eq!(n("/a", "//b//c"), ("/b/c".into(), false));
        assert_eq!(normalize("/", ""), Err(PathError::Empty));
    }

    #[test]
    fn relative_and_split() {
        let r = normalize("/", "/tmp/a").unwrap();
        assert_eq!(r.relative(), "tmp/a");
        assert_eq!(r.split(), Some(("/tmp", "a")));
        let top = normalize("/", "/etc").unwrap();
        assert_eq!(top.split(), Some(("/", "etc")));
        let root = normalize("/", "/").unwrap();
        assert_eq!(root.relative(), "");
        assert_eq!(root.split(), None);
    }

    #[test]
    fn too_long() {
        let long = "a/".repeat(PATH_MAX);
        assert_eq!(normalize("/", &long), Err(PathError::TooLong));
    }
}
