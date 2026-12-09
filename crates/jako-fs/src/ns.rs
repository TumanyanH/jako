// SPDX-License-Identifier: GPL-2.0-only
//! Path resolution across filesystems, with symbolic links (M10,
//! ADR-0035).
//!
//! A namespace is a tree of directories from several filesystems: the OS
//! image, the tmpfs, synthetic directories. [`resolve`] walks a path one
//! component at a time through a [`Backend`], which knows how to look a
//! name up in any directory node. The walker owns the rules that make the
//! walk a capability:
//! - `..` steps back along the directories this walk entered, never
//!   through a filesystem's own parent pointer. Above the start it is
//!   `NotCapable`, unless the start is the namespace root, where `/..` is
//!   `/` as on Linux.
//! - A symbolic link is expanded where it is found. A relative target
//!   continues from the link's directory; an absolute one restarts at the
//!   start, and only a root walk may do that (`NotCapable` otherwise).
//! - At most [`MAX_LINKS`] links are followed (`Loop`).
//!
//! So whatever the links say, a walk never reaches a node that is not
//! below its start; the host tests check that property on random trees.

use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind};

use crate::MAX_PATH;

/// Links followed in one walk before `Loop` (Linux's limit).
pub const MAX_LINKS: usize = 40;

/// What the walker needs from the filesystems behind a namespace.
pub trait Backend {
    /// A node in any of them (`Copy`: handles hold these).
    type Node: Copy + Eq + core::fmt::Debug;
    /// The node `name` in directory `dir`. Links are returned, not
    /// followed. `NotDir` if `dir` is not a directory.
    fn lookup(&mut self, dir: Self::Node, name: &str) -> Result<Self::Node, Errno>;
    /// What `node` is.
    fn kind(&mut self, node: Self::Node) -> Result<FileKind, Errno>;
    /// Append the target of link `node` to `out`.
    fn readlink(&mut self, node: Self::Node, out: &mut String) -> Result<(), Errno>;
}

/// How to walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Walk {
    /// The start is the namespace root: `/..` stays at `/` and absolute
    /// link targets restart there. Otherwise both are `NotCapable`.
    pub root: bool,
    /// Follow a link in the last component (`stat` does, `lstat`,
    /// `readlink` and `unlink` don't). A trailing `/` always follows.
    pub follow_last: bool,
}

impl Walk {
    /// A walk from a handle that is not the root, following links.
    pub const HANDLE: Walk = Walk {
        root: false,
        follow_last: true,
    };
    /// A walk from the namespace root, following links.
    pub const ROOT: Walk = Walk {
        root: true,
        follow_last: true,
    };

    /// The same walk, not following a link in the last component.
    pub const fn nofollow(self) -> Walk {
        Walk {
            follow_last: false,
            ..self
        }
    }
}

/// Push the components of `path` onto `pending` so they pop in order.
fn push_components(pending: &mut Vec<String>, path: &str) -> Result<(), Errno> {
    let comps: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
    pending.try_reserve(comps.len()).map_err(|_| Errno::NoMem)?;
    for c in comps.into_iter().rev() {
        pending.push(String::from(c));
    }
    Ok(())
}

/// Resolve `path` from `start`. A leading `/` means `start` itself (for a
/// root walk that is `/`).
pub fn resolve<B: Backend>(
    b: &mut B,
    start: B::Node,
    path: &str,
    how: Walk,
) -> Result<B::Node, Errno> {
    if path.len() > MAX_PATH {
        return Err(Errno::NameTooLong);
    }
    if b.kind(start)? != FileKind::Directory {
        return Err(Errno::NotDir);
    }
    let follow_last = how.follow_last || path.ends_with('/');
    let mut pending: Vec<String> = Vec::new();
    push_components(&mut pending, path)?;
    // The directories entered, for `..`.
    let mut stack: Vec<B::Node> = Vec::new();
    let mut cur = start;
    let mut links = 0usize;
    while let Some(comp) = pending.pop() {
        match comp.as_str() {
            "." => {}
            ".." => match stack.pop() {
                Some(parent) => cur = parent,
                None if how.root => {}
                None => return Err(Errno::NotCapable),
            },
            name => {
                if b.kind(cur)? != FileKind::Directory {
                    return Err(Errno::NotDir);
                }
                let next = b.lookup(cur, name)?;
                let last = pending.is_empty();
                if b.kind(next)? == FileKind::Symlink && (!last || follow_last) {
                    links += 1;
                    if links > MAX_LINKS {
                        return Err(Errno::Loop);
                    }
                    let mut target = String::new();
                    b.readlink(next, &mut target)?;
                    if target.starts_with('/') {
                        if !how.root {
                            return Err(Errno::NotCapable);
                        }
                        stack.clear();
                        cur = start;
                    }
                    if pending.len() > MAX_LINKS * MAX_PATH {
                        return Err(Errno::NameTooLong);
                    }
                    push_components(&mut pending, &target)?;
                    continue;
                }
                stack.try_reserve(1).map_err(|_| Errno::NoMem)?;
                stack.push(cur);
                cur = next;
            }
        }
    }
    if path.ends_with('/') && b.kind(cur)? != FileKind::Directory {
        return Err(Errno::NotDir);
    }
    Ok(cur)
}

/// Split `path` into its directory part and last name (for create,
/// unlink, link). `Inval` for a path whose last component is `.`, `..` or
/// nothing.
pub fn split_last(path: &str) -> Result<(&str, &str), Errno> {
    let trimmed = path.trim_end_matches('/');
    let (dir, name) = trimmed.rsplit_once('/').unwrap_or(("", trimmed));
    if name.is_empty() || name == "." || name == ".." {
        return Err(Errno::Inval);
    }
    // Keep a leading `/` meaning "the start".
    let dir = if dir.is_empty() && trimmed.starts_with('/') {
        "/"
    } else {
        dir
    };
    Ok((dir, name))
}

/// Resolve the directory part of `path` (following every link) and return
/// it with the last name, unresolved.
pub fn resolve_parent<'p, B: Backend>(
    b: &mut B,
    start: B::Node,
    path: &'p str,
    how: Walk,
) -> Result<(B::Node, &'p str), Errno> {
    let (dir, name) = split_last(path)?;
    let dir = resolve(
        b,
        start,
        dir,
        Walk {
            follow_last: true,
            ..how
        },
    )?;
    if b.kind(dir)? != FileKind::Directory {
        return Err(Errno::NotDir);
    }
    Ok((dir, name))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A mock filesystem: node 0 is the root.
    #[derive(Debug, Default)]
    struct Mock {
        kinds: Vec<FileKind>,
        children: Vec<Vec<(String, usize)>>,
        targets: Vec<String>,
        parent: Vec<usize>,
    }

    impl Mock {
        fn new() -> Self {
            let mut m = Mock::default();
            m.add(0, "", FileKind::Directory, "");
            m.children[0].clear();
            m
        }
        fn add(&mut self, dir: usize, name: &str, kind: FileKind, target: &str) -> usize {
            let id = self.kinds.len();
            self.kinds.push(kind);
            self.children.push(Vec::new());
            self.targets.push(String::from(target));
            self.parent.push(dir);
            if id != 0 {
                self.children[dir].push((String::from(name), id));
            }
            id
        }
        fn dir(&mut self, dir: usize, name: &str) -> usize {
            self.add(dir, name, FileKind::Directory, "")
        }
        fn file(&mut self, dir: usize, name: &str) -> usize {
            self.add(dir, name, FileKind::Regular, "")
        }
        fn link(&mut self, dir: usize, name: &str, target: &str) -> usize {
            self.add(dir, name, FileKind::Symlink, target)
        }
        fn below(&self, mut n: usize, top: usize) -> bool {
            loop {
                if n == top {
                    return true;
                }
                if n == 0 {
                    return false;
                }
                n = self.parent[n];
            }
        }
    }

    impl Backend for Mock {
        type Node = usize;
        fn lookup(&mut self, dir: usize, name: &str) -> Result<usize, Errno> {
            if self.kinds[dir] != FileKind::Directory {
                return Err(Errno::NotDir);
            }
            self.children[dir]
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, i)| *i)
                .ok_or(Errno::NoEnt)
        }
        fn kind(&mut self, node: usize) -> Result<FileKind, Errno> {
            Ok(self.kinds[node])
        }
        fn readlink(&mut self, node: usize, out: &mut String) -> Result<(), Errno> {
            out.push_str(&self.targets[node]);
            Ok(())
        }
    }

    fn sample() -> (Mock, usize, usize, usize) {
        let mut m = Mock::new();
        let os = m.dir(0, "os");
        let bin = m.dir(os, "bin");
        let sh = m.file(bin, "sh");
        let data = m.dir(0, "data");
        m.link(data, "rel", "../os/bin/sh");
        m.link(data, "abs", "/os/bin");
        m.link(data, "loop", "loop");
        m.link(data, "dangling", "nowhere");
        m.link(bin, "busybox", "sh");
        (m, os, bin, sh)
    }

    #[test]
    fn plain_walks_and_dotdot() {
        let (mut m, os, bin, sh) = sample();
        assert_eq!(resolve(&mut m, 0, "/os/bin/sh", Walk::ROOT), Ok(sh));
        assert_eq!(resolve(&mut m, 0, "os/./bin/../bin/sh", Walk::ROOT), Ok(sh));
        assert_eq!(
            resolve(&mut m, 0, "/../../os", Walk::ROOT),
            Ok(os),
            "/.. is /"
        );
        assert_eq!(resolve(&mut m, os, "bin/sh", Walk::HANDLE), Ok(sh));
        assert_eq!(
            resolve(&mut m, os, "/bin", Walk::HANDLE),
            Ok(bin),
            "leading / is the start"
        );
        assert_eq!(
            resolve(&mut m, os, "..", Walk::HANDLE),
            Err(Errno::NotCapable)
        );
        assert_eq!(
            resolve(&mut m, os, "bin/../..", Walk::HANDLE),
            Err(Errno::NotCapable)
        );
        assert_eq!(
            resolve(&mut m, 0, "os/bin/sh/x", Walk::ROOT),
            Err(Errno::NotDir)
        );
        assert_eq!(
            resolve(&mut m, 0, "os/bin/sh/", Walk::ROOT),
            Err(Errno::NotDir)
        );
        assert_eq!(resolve(&mut m, 0, "os/nope", Walk::ROOT), Err(Errno::NoEnt));
        assert_eq!(resolve(&mut m, sh, "x", Walk::ROOT), Err(Errno::NotDir));
    }

    #[test]
    fn links_are_followed_by_their_rules() {
        let (mut m, os, bin, sh) = sample();
        let data = m.lookup(0, "data").unwrap();
        let abs = m.lookup(data, "abs").unwrap();
        assert_eq!(resolve(&mut m, 0, "data/rel", Walk::ROOT), Ok(sh));
        assert_eq!(resolve(&mut m, 0, "data/abs/sh", Walk::ROOT), Ok(sh));
        assert_eq!(resolve(&mut m, 0, "data/abs", Walk::ROOT), Ok(bin));
        assert_eq!(
            resolve(&mut m, 0, "data/abs", Walk::ROOT.nofollow()),
            Ok(abs)
        );
        assert_eq!(
            resolve(&mut m, 0, "data/abs/", Walk::ROOT.nofollow()),
            Ok(bin),
            "a trailing / follows"
        );
        assert_eq!(resolve(&mut m, 0, "os/bin/busybox", Walk::ROOT), Ok(sh));
        // `..` after a link goes back from the link's target.
        assert_eq!(resolve(&mut m, 0, "data/abs/..", Walk::ROOT), Ok(os));
        assert_eq!(
            resolve(&mut m, 0, "data/loop", Walk::ROOT),
            Err(Errno::Loop)
        );
        assert_eq!(
            resolve(&mut m, 0, "data/dangling", Walk::ROOT),
            Err(Errno::NoEnt)
        );
        // From a handle, links may not leave it.
        assert_eq!(
            resolve(&mut m, data, "abs", Walk::HANDLE),
            Err(Errno::NotCapable)
        );
        assert_eq!(
            resolve(&mut m, data, "rel", Walk::HANDLE),
            Err(Errno::NotCapable)
        );
        assert!(resolve(&mut m, data, "abs", Walk::HANDLE.nofollow()).is_ok());
    }

    #[test]
    fn parents_and_last_names() {
        let (mut m, os, bin, _) = sample();
        assert_eq!(split_last("a/b/c"), Ok(("a/b", "c")));
        assert_eq!(split_last("/c"), Ok(("/", "c")));
        assert_eq!(split_last("c/"), Ok(("", "c")));
        assert_eq!(split_last("a/.."), Err(Errno::Inval));
        assert_eq!(split_last("/"), Err(Errno::Inval));
        assert_eq!(
            resolve_parent(&mut m, 0, "data/abs/new", Walk::ROOT),
            Ok((bin, "new"))
        );
        assert_eq!(
            resolve_parent(&mut m, 0, "/os/x", Walk::ROOT),
            Ok((os, "x"))
        );
        assert_eq!(
            resolve_parent(&mut m, 0, "os/bin/sh/x", Walk::ROOT),
            Err(Errno::NotDir)
        );
    }

    /// xorshift64*.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: usize) -> usize {
            (self.next() % n as u64) as usize
        }
    }

    const NAMES: [&str; 5] = ["a", "b", "c", "d", "e"];

    fn random_path(r: &mut Rng) -> String {
        let mut p = String::new();
        if r.below(4) == 0 {
            p.push('/');
        }
        for i in 0..1 + r.below(5) {
            if i > 0 {
                p.push('/');
            }
            p.push_str(match r.below(8) {
                0 | 1 => "..",
                2 => ".",
                k => NAMES[k - 3],
            });
        }
        if r.below(6) == 0 {
            p.push('/');
        }
        p
    }

    /// Whatever the links say, a handle walk never leaves its start, and a
    /// root walk never fails with `NotCapable`.
    #[test]
    fn random_walks_never_escape_their_start() {
        let mut r = Rng(0x5EED_1234_ABCD_0001);
        for _ in 0..300 {
            let mut m = Mock::new();
            let mut dirs = vec![0usize];
            for _ in 0..25 {
                let d = dirs[r.below(dirs.len())];
                let name = NAMES[r.below(NAMES.len())];
                if m.lookup(d, name).is_ok() {
                    continue;
                }
                match r.below(4) {
                    0 | 1 => dirs.push(m.dir(d, name)),
                    2 => {
                        m.file(d, name);
                    }
                    _ => {
                        let t = random_path(&mut r);
                        m.link(d, name, &t);
                    }
                }
            }
            for _ in 0..40 {
                let start = dirs[r.below(dirs.len())];
                let path = random_path(&mut r);
                let how = Walk {
                    root: false,
                    follow_last: r.below(2) == 0,
                };
                if let Ok(n) = resolve(&mut m, start, &path, how) {
                    assert!(m.below(n, start), "{path:?} from {start} reached {n}");
                }
                if let Ok((n, _)) = resolve_parent(&mut m, start, &path, how) {
                    assert!(m.below(n, start), "parent of {path:?} from {start} is {n}");
                }
                let root = resolve(&mut m, 0, &path, Walk::ROOT);
                assert_ne!(root, Err(Errno::NotCapable), "{path:?} from /");
            }
        }
    }
}
