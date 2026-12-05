// SPDX-License-Identifier: GPL-2.0-only
//! Portable filesystems: the read-only ustar initramfs (reader/writer, inode
//! tree, capability-safe path resolution) and [`tmpfs`], a writable,
//! versioned RAM filesystem (ADR-0028).
//!
//! The initramfs is a plain POSIX ustar archive, which standard tools can
//! inspect (`tar tvf`). [`tar::write`] builds one (xtask uses it) and
//! [`Fs::from_tar`] turns one into an inode tree that borrows file contents
//! from the archive bytes (zero-copy).
//!
//! Lookups are capability-scoped. A path is always resolved relative to a
//! starting directory, and `..` can never climb above that directory.
//! Holding a handle to a directory therefore grants exactly that subtree.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod jakofs;
pub mod ns;
pub mod overlay;
pub mod tar;
pub mod tmpfs;

use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind, Stat};

/// Longest accepted path, in bytes.
pub const MAX_PATH: usize = 4096;
/// Longest accepted path component, in bytes.
pub const MAX_NAME: usize = 255;

/// Inode number. The root directory is `Ino(0)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ino(pub u64);

impl Ino {
    /// The root directory.
    pub const ROOT: Ino = Ino(0);
}

/// Errors from building a filesystem out of an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsError {
    /// Malformed archive (see the inner error).
    Tar(tar::TarError),
    /// An entry's path is empty, absolute-only, or contains `.`/`..`.
    BadPath(String),
    /// Two entries have the same path, or a file is used as a directory.
    Conflict(String),
}

#[derive(Debug)]
enum Data<'a> {
    Dir(Vec<Ino>),
    File(&'a [u8]),
    /// A file whose body is on a device: byte offset and size.
    Extent(u64, u64),
    /// A symbolic link and its target (followed by the namespace walker,
    /// `ns`, never by [`Fs::lookup`]).
    Symlink(&'a str),
}

/// What [`Fs::insert`] adds.
enum NewKind<'a> {
    Dir,
    Bytes(&'a [u8]),
    Extent(u64, u64),
    Symlink(&'a str),
}

#[derive(Debug)]
struct Node<'a> {
    name: String,
    parent: Ino,
    version: u64,
    data: Data<'a>,
}

/// A read-only inode tree.
#[derive(Debug)]
pub struct Fs<'a> {
    nodes: Vec<Node<'a>>,
}

impl<'a> Fs<'a> {
    /// An empty filesystem containing only the root directory.
    pub fn empty() -> Self {
        Self {
            nodes: alloc::vec![Node {
                name: String::new(),
                parent: Ino::ROOT,
                version: 1,
                data: Data::Dir(Vec::new())
            }],
        }
    }

    /// Build the tree from a ustar archive. File contents borrow from `archive`.
    pub fn from_tar(archive: &'a [u8]) -> Result<Self, FsError> {
        let mut fs = Self::empty();
        for entry in tar::Reader::new(archive) {
            let entry = entry.map_err(FsError::Tar)?;
            let kind = match entry.kind {
                tar::EntryKind::Dir => NewKind::Dir,
                tar::EntryKind::File(b) => NewKind::Bytes(b),
                tar::EntryKind::Symlink(t) => NewKind::Symlink(t),
            };
            fs.insert(&entry.path, kind)?;
        }
        fs.sort();
        Ok(fs)
    }

    /// Build the tree from the entries [`tar::scan`] found on a device. File
    /// bodies stay on the device: see [`Fs::extent`].
    pub fn from_extents(entries: &[tar::Extent]) -> Result<Self, FsError> {
        let mut fs = Self::empty();
        for (path, extent) in entries {
            let kind = match *extent {
                None => NewKind::Dir,
                Some((off, size)) => NewKind::Extent(off, size),
            };
            fs.insert(path, kind)?;
        }
        fs.sort();
        Ok(fs)
    }

    fn sort(&mut self) {
        // Deterministic readdir order.
        let names: Vec<String> = self.nodes.iter().map(|n| n.name.clone()).collect();
        for node in &mut self.nodes {
            if let Data::Dir(children) = &mut node.data {
                children.sort_by(|a, b| names.get(a.0 as usize).cmp(&names.get(b.0 as usize)));
            }
        }
    }

    fn node(&self, ino: Ino) -> Result<&Node<'a>, Errno> {
        self.nodes.get(ino.0 as usize).ok_or(Errno::BadHandle)
    }

    fn child(&self, dir: Ino, name: &str) -> Option<Ino> {
        match &self.node(dir).ok()?.data {
            Data::Dir(children) => children
                .iter()
                .copied()
                .find(|c| self.node(*c).is_ok_and(|n| n.name == name)),
            Data::File(_) | Data::Extent(..) | Data::Symlink(_) => None,
        }
    }

    fn add(&mut self, parent: Ino, name: &str, data: Data<'a>) -> Ino {
        let ino = Ino(self.nodes.len() as u64);
        self.nodes.push(Node {
            name: String::from(name),
            parent,
            version: 1,
            data,
        });
        if let Some(Node {
            data: Data::Dir(children),
            ..
        }) = self.nodes.get_mut(parent.0 as usize)
        {
            children.push(ino);
        }
        ino
    }

    fn insert(&mut self, path: &str, kind: NewKind<'a>) -> Result<(), FsError> {
        let parts: Vec<&str> = path.split('/').filter(|c| !c.is_empty()).collect();
        if parts.is_empty() {
            return match kind {
                NewKind::Dir => Ok(()), // "./" or "/" entry for the root
                _ => Err(FsError::BadPath(String::from(path))),
            };
        }
        if parts
            .iter()
            .any(|&c| c == "." || c == ".." || c.len() > MAX_NAME)
        {
            return Err(FsError::BadPath(String::from(path)));
        }
        let mut dir = Ino::ROOT;
        let last = parts.len() - 1;
        for (i, &name) in parts.iter().enumerate() {
            let existing = self.child(dir, name);
            let is_last = i == last;
            match (existing, is_last, &kind) {
                (Some(ino), false, _) | (Some(ino), true, NewKind::Dir) => {
                    if !matches!(self.node(ino).map(|n| &n.data), Ok(Data::Dir(_))) {
                        return Err(FsError::Conflict(String::from(path)));
                    }
                    dir = ino;
                }
                (Some(_), true, _) => {
                    return Err(FsError::Conflict(String::from(path)));
                }
                (None, false, _) | (None, true, NewKind::Dir) => {
                    dir = self.add(dir, name, Data::Dir(Vec::new()));
                }
                (None, true, NewKind::Bytes(bytes)) => {
                    self.add(dir, name, Data::File(bytes));
                }
                (None, true, NewKind::Extent(off, size)) => {
                    self.add(dir, name, Data::Extent(*off, *size));
                }
                (None, true, NewKind::Symlink(t)) => {
                    self.add(dir, name, Data::Symlink(t));
                }
            }
        }
        Ok(())
    }

    /// Resolve `path` starting at directory `start`. Leading `/` means
    /// "`start` itself": a handle is the root of what it grants. `..` above
    /// `start` fails with `NotCapable`.
    pub fn lookup(&self, start: Ino, path: &str) -> Result<Ino, Errno> {
        if path.len() > MAX_PATH {
            return Err(Errno::NameTooLong);
        }
        if self.kind(start)? != FileKind::Directory {
            return Err(Errno::NotDir);
        }
        // Depth below `start`, so `..` can be checked without walking up.
        let mut depth = 0usize;
        let mut cur = start;
        for comp in path.split('/') {
            match comp {
                "" | "." => continue,
                ".." => {
                    if depth == 0 {
                        return Err(Errno::NotCapable);
                    }
                    depth -= 1;
                    cur = self.node(cur)?.parent;
                }
                name => {
                    if name.len() > MAX_NAME {
                        return Err(Errno::NameTooLong);
                    }
                    if self.kind(cur)? != FileKind::Directory {
                        return Err(Errno::NotDir);
                    }
                    cur = self.child(cur, name).ok_or(Errno::NoEnt)?;
                    depth += 1;
                }
            }
        }
        Ok(cur)
    }

    /// Object kind.
    pub fn kind(&self, ino: Ino) -> Result<FileKind, Errno> {
        Ok(match self.node(ino)?.data {
            Data::Dir(_) => FileKind::Directory,
            Data::File(_) | Data::Extent(..) => FileKind::Regular,
            Data::Symlink(_) => FileKind::Symlink,
        })
    }

    /// The target of a symbolic link (`Inval` for anything else).
    pub fn readlink(&self, ino: Ino) -> Result<&'a str, Errno> {
        match self.node(ino)?.data {
            Data::Symlink(t) => Ok(t),
            _ => Err(Errno::Inval),
        }
    }

    /// Metadata.
    pub fn stat(&self, ino: Ino) -> Result<Stat, Errno> {
        let node = self.node(ino)?;
        let (kind, size) = match node.data {
            Data::Dir(_) => (FileKind::Directory, 0),
            Data::File(bytes) => (FileKind::Regular, bytes.len() as u64),
            Data::Extent(_, size) => (FileKind::Regular, size),
            Data::Symlink(t) => (FileKind::Symlink, t.len() as u64),
        };
        Ok(Stat {
            kind,
            ino: ino.0,
            size,
            version: node.version,
        })
    }

    /// Version counter of `ino` (ARCHITECTURE §6). Constant on a read-only fs.
    pub fn version(&self, ino: Ino) -> Result<u64, Errno> {
        Ok(self.node(ino)?.version)
    }

    /// Whole contents of a regular file in memory. A file on a device
    /// gives `Inval` (use [`Fs::extent`]).
    pub fn contents(&self, ino: Ino) -> Result<&'a [u8], Errno> {
        match self.node(ino)?.data {
            Data::File(bytes) => Ok(bytes),
            Data::Extent(..) | Data::Symlink(_) => Err(Errno::Inval),
            Data::Dir(_) => Err(Errno::IsDir),
        }
    }

    /// Where a file on a device lives: `(byte offset, size)`.
    pub fn extent(&self, ino: Ino) -> Result<(u64, u64), Errno> {
        match self.node(ino)?.data {
            Data::Extent(off, size) => Ok((off, size)),
            Data::File(_) | Data::Symlink(_) => Err(Errno::Inval),
            Data::Dir(_) => Err(Errno::IsDir),
        }
    }

    /// Copy file bytes starting at `offset` into `buf`; returns the count (0 at EOF).
    pub fn read(&self, ino: Ino, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let bytes = self.contents(ino)?;
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(bytes.len());
        let src = bytes.get(start..).unwrap_or(&[]);
        let n = src.len().min(buf.len());
        if let (Some(dst), Some(src)) = (buf.get_mut(..n), src.get(..n)) {
            dst.copy_from_slice(src);
        }
        Ok(n)
    }

    /// The `index`-th entry of directory `dir` (sorted by name), or `None` past the end.
    pub fn readdir(&self, dir: Ino, index: u64) -> Result<Option<(Ino, &str, FileKind)>, Errno> {
        match &self.node(dir)?.data {
            Data::Dir(children) => {
                let Some(&ino) = usize::try_from(index).ok().and_then(|i| children.get(i)) else {
                    return Ok(None);
                };
                Ok(Some((ino, self.node(ino)?.name.as_str(), self.kind(ino)?)))
            }
            Data::File(_) | Data::Extent(..) | Data::Symlink(_) => Err(Errno::NotDir),
        }
    }

    /// Number of inodes, including the root.
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Always false: the root always exists.
    pub fn is_empty(&self) -> bool {
        false
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::tar::{Entry, write};
    use super::*;

    fn sample() -> Vec<u8> {
        write(&[
            Entry::dir("etc"),
            Entry::file("etc/motd", b"hello jako\n"),
            Entry::file("bin/cat.wasm", b"\0asm"),
            Entry::file("bin/hello.wasm", b"\0asm!"),
        ])
        .unwrap()
    }

    #[test]
    fn builds_tree_with_implicit_dirs() {
        let archive = sample();
        let fs = Fs::from_tar(&archive).unwrap();
        let motd = fs.lookup(Ino::ROOT, "/etc/motd").unwrap();
        assert_eq!(fs.contents(motd).unwrap(), b"hello jako\n");
        let bin = fs.lookup(Ino::ROOT, "bin").unwrap(); // created implicitly
        assert_eq!(fs.kind(bin), Ok(FileKind::Directory));
        let stat = fs.stat(motd).unwrap();
        assert_eq!(
            (stat.kind, stat.size, stat.version),
            (FileKind::Regular, 11, 1)
        );
    }

    #[test]
    fn readdir_is_sorted_and_terminates() {
        let archive = sample();
        let fs = Fs::from_tar(&archive).unwrap();
        let bin = fs.lookup(Ino::ROOT, "bin").unwrap();
        let names: Vec<&str> = (0..)
            .map_while(|i| fs.readdir(bin, i).unwrap())
            .map(|(_, n, _)| n)
            .collect();
        assert_eq!(names, ["cat.wasm", "hello.wasm"]);
        let motd = fs.lookup(Ino::ROOT, "etc/motd").unwrap();
        assert_eq!(fs.readdir(motd, 0), Err(Errno::NotDir));
    }

    #[test]
    fn lookup_errors() {
        let archive = sample();
        let fs = Fs::from_tar(&archive).unwrap();
        assert_eq!(fs.lookup(Ino::ROOT, "no/such/file"), Err(Errno::NoEnt));
        assert_eq!(fs.lookup(Ino::ROOT, "etc/motd/x"), Err(Errno::NotDir));
        let motd = fs.lookup(Ino::ROOT, "etc/motd").unwrap();
        assert_eq!(fs.lookup(motd, "x"), Err(Errno::NotDir));
        let long = "a".repeat(MAX_NAME + 1);
        assert_eq!(fs.lookup(Ino::ROOT, &long), Err(Errno::NameTooLong));
        assert_eq!(
            fs.lookup(Ino::ROOT, &"a/".repeat(MAX_PATH)),
            Err(Errno::NameTooLong)
        );
    }

    #[test]
    fn dotdot_cannot_escape_the_starting_directory() {
        let archive = sample();
        let fs = Fs::from_tar(&archive).unwrap();
        let etc = fs.lookup(Ino::ROOT, "etc").unwrap();
        assert_eq!(fs.lookup(etc, ".."), Err(Errno::NotCapable));
        assert_eq!(fs.lookup(etc, "motd/../../bin"), Err(Errno::NotCapable));
        assert_eq!(fs.lookup(etc, "/../bin"), Err(Errno::NotCapable));
        // Leading "/" is the handle's own root, never the global root.
        assert_eq!(fs.lookup(etc, "/motd"), fs.lookup(Ino::ROOT, "etc/motd"));
        assert_eq!(fs.lookup(etc, "/bin"), Err(Errno::NoEnt));
        // `..` within the granted subtree is fine.
        let bin = fs.lookup(Ino::ROOT, "bin").unwrap();
        assert_eq!(
            fs.lookup(Ino::ROOT, "bin/../etc/./motd"),
            fs.lookup(Ino::ROOT, "etc/motd")
        );
        assert_eq!(fs.lookup(bin, "."), Ok(bin));
    }

    #[test]
    fn read_with_offsets() {
        let archive = sample();
        let fs = Fs::from_tar(&archive).unwrap();
        let motd = fs.lookup(Ino::ROOT, "etc/motd").unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(fs.read(motd, 6, &mut buf), Ok(4));
        assert_eq!(&buf, b"jako");
        assert_eq!(fs.read(motd, 11, &mut buf), Ok(0));
        assert_eq!(fs.read(motd, u64::MAX, &mut buf), Ok(0));
        assert_eq!(fs.read(Ino::ROOT, 0, &mut buf), Err(Errno::IsDir));
    }

    #[test]
    fn rejects_conflicts_and_bad_paths() {
        let dup = write(&[Entry::file("a", b"1"), Entry::file("a", b"2")]).unwrap();
        assert!(matches!(Fs::from_tar(&dup), Err(FsError::Conflict(_))));
        let file_as_dir = write(&[Entry::file("a", b"1"), Entry::file("a/b", b"2")]).unwrap();
        assert!(matches!(
            Fs::from_tar(&file_as_dir),
            Err(FsError::Conflict(_))
        ));
        let dotdot = write(&[Entry::file("x/../y", b"1")]).unwrap();
        assert!(matches!(Fs::from_tar(&dotdot), Err(FsError::BadPath(_))));
    }

    #[test]
    fn scan_finds_extents_that_match_the_bodies() {
        let big = alloc::vec![7u8; 1300];
        let archive = tar::write(&[
            tar::Entry::dir("notes"),
            tar::Entry::file("notes/a.md", b"hello"),
            tar::Entry::file("notes/b.md", &big),
            tar::Entry::file("conf", b""),
        ])
        .unwrap();
        let mut reads = 0;
        let entries = tar::scan(
            |off, buf: &mut [u8]| {
                reads += 1;
                let at = off as usize;
                match archive.get(at..at + buf.len()) {
                    Some(src) => {
                        buf.copy_from_slice(src);
                        Ok(())
                    }
                    None => Err(()),
                }
            },
            16,
        )
        .unwrap();
        assert_eq!(reads, 5, "one read per header plus the end marker");
        let fs = Fs::from_extents(&entries).unwrap();
        for (path, want) in [
            ("notes/a.md", &b"hello"[..]),
            ("notes/b.md", &big[..]),
            ("conf", &b""[..]),
        ] {
            let ino = fs.lookup(Ino::ROOT, path).unwrap();
            let (off, size) = fs.extent(ino).unwrap();
            assert_eq!(off % 512, 0);
            assert_eq!(
                &archive[off as usize..(off + size) as usize],
                want,
                "{path}"
            );
            assert_eq!(fs.stat(ino).unwrap().size, size);
            assert_eq!(fs.contents(ino), Err(Errno::Inval));
        }
        assert_eq!(
            fs.readdir(fs.lookup(Ino::ROOT, "notes").unwrap(), 1)
                .unwrap()
                .map(|e| e.1),
            Some("b.md")
        );
        // Entry limit and read errors.
        assert!(matches!(
            tar::scan(|_, _| Err::<(), _>(()), 4),
            Err(tar::ScanError::Read(()))
        ));
    }
}
