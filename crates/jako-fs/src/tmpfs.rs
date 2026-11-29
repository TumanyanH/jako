// SPDX-License-Identifier: GPL-2.0-only
//! A writable, versioned, in-memory filesystem (ADR-0028).
//!
//! # Versioned objects (ARCHITECTURE §6)
//! Every speculable part of the filesystem is an [`Object`] with a version:
//! - `Meta(ino)`: what `stat` returns;
//! - `Entries(dir)`: a directory's entries;
//! - `Size(file)`: a file's length;
//! - `Page(file, n)`: the n-th 4 KiB page of a file.
//!
//! Every operation that reads takes a [`Recorder`] and reports each object
//! its result depends on, with its version. That is the branch's read-set.
//! Every mutation bumps exactly the objects whose observable value it
//! changes. So a write to page 5 does not invalidate a read of page 0.
//!
//! Versions come from one monotonic clock, so they are unique across the
//! whole filesystem. An object whose inode slot was reused can therefore
//! never match an old read-set entry. A removed object has no version at
//! all ([`TmpFs::version`] returns `None`).
//!
//! The host tests check soundness: whenever every recorded version is
//! unchanged, re-running the read gives byte-identical results.
//!
//! # Limits
//! The total file bytes and the inode count are capped (`NoSpace`). Growth
//! is reserved with `try_reserve` (`NoMem`), so a full filesystem is an
//! error, never a panic.

use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind, Stat};

use crate::{Ino, MAX_NAME, MAX_PATH};

/// Page size for page versions.
pub const PAGE: usize = 4096;
/// Largest file (page indices must fit in 30 bits).
pub const MAX_FILE: u64 = (PAGE as u64) << 30;

/// A versioned part of the filesystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Object {
    /// Metadata of an inode (`stat`).
    Meta(Ino),
    /// The entries of a directory.
    Entries(Ino),
    /// The length of a file.
    Size(Ino),
    /// One page of a file.
    Page(Ino, u64),
}

impl Object {
    /// A 64-bit id, unique per object: 2 bits of kind, 32 bits of inode
    /// slot, 30 bits of page.
    pub fn id(self) -> u64 {
        let (kind, ino, page) = match self {
            Object::Meta(i) => (0u64, i, 0),
            Object::Entries(i) => (1, i, 0),
            Object::Size(i) => (2, i, 0),
            Object::Page(i, p) => (3, i, p),
        };
        (kind << 62) | ((ino.0 & 0xFFFF_FFFF) << 30) | (page & 0x3FFF_FFFF)
    }
}

/// Receives the objects a read depends on.
pub trait Recorder {
    /// `object` was read at `version`.
    fn read(&mut self, object: Object, version: u64);
}

/// Records nothing (non-speculative callers).
impl Recorder for () {
    fn read(&mut self, _: Object, _: u64) {}
}

impl<F: FnMut(Object, u64)> Recorder for F {
    fn read(&mut self, object: Object, version: u64) {
        self(object, version);
    }
}

/// Size limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Total bytes in all files.
    pub max_bytes: usize,
    /// Inodes, including the root.
    pub max_inodes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_bytes: 16 * 1024 * 1024,
            max_inodes: 4096,
        }
    }
}

#[derive(Debug)]
enum Body {
    Dir {
        /// Sorted by name.
        children: Vec<Ino>,
        entries: u64,
    },
    File {
        data: Vec<u8>,
        size: u64,
        /// One version per page of `data`.
        pages: Vec<u64>,
    },
}

#[derive(Debug)]
struct Node {
    name: String,
    parent: Ino,
    meta: u64,
    body: Body,
}

/// The filesystem.
#[derive(Debug)]
pub struct TmpFs {
    /// Slot `i` holds the inode `Ino(gen << 32 | i)` with `gens[i] == gen`.
    slots: Vec<Option<Node>>,
    gens: Vec<u32>,
    clock: u64,
    bytes: usize,
    limits: Limits,
}

fn slot(ino: Ino) -> usize {
    (ino.0 & 0xFFFF_FFFF) as usize
}

fn pages_for(len: usize) -> usize {
    len.div_ceil(PAGE)
}

fn check_name(name: &str) -> Result<(), Errno> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(Errno::Inval);
    }
    if name.len() > MAX_NAME {
        return Err(Errno::NameTooLong);
    }
    Ok(())
}

impl TmpFs {
    /// An empty filesystem: just the root directory, `Ino::ROOT`.
    pub fn new(limits: Limits) -> Self {
        let mut fs = Self {
            slots: Vec::new(),
            gens: Vec::new(),
            clock: 0,
            bytes: 0,
            limits,
        };
        let v = fs.tick();
        fs.slots.push(Some(Node {
            name: String::new(),
            parent: Ino::ROOT,
            meta: v,
            body: Body::Dir {
                children: Vec::new(),
                entries: v,
            },
        }));
        fs.gens.push(0);
        fs
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn node(&self, ino: Ino) -> Result<&Node, Errno> {
        let s = slot(ino);
        if self.gens.get(s).map(|&g| u64::from(g)) != Some(ino.0 >> 32) {
            return Err(Errno::BadHandle);
        }
        self.slots
            .get(s)
            .and_then(Option::as_ref)
            .ok_or(Errno::BadHandle)
    }

    fn node_mut(&mut self, ino: Ino) -> Result<&mut Node, Errno> {
        self.node(ino)?;
        self.slots
            .get_mut(slot(ino))
            .and_then(Option::as_mut)
            .ok_or(Errno::BadHandle)
    }

    /// Bytes stored in files.
    pub fn used_bytes(&self) -> usize {
        self.bytes
    }

    /// Live inodes, including the root.
    pub fn inodes(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// The current version of `object`, or `None` if it does not exist.
    pub fn version(&self, object: Object) -> Option<u64> {
        let (Object::Meta(ino) | Object::Entries(ino) | Object::Size(ino) | Object::Page(ino, _)) =
            object;
        let node = self.node(ino).ok()?;
        match (object, &node.body) {
            (Object::Meta(_), _) => Some(node.meta),
            (Object::Entries(_), Body::Dir { entries, .. }) => Some(*entries),
            (Object::Size(_), Body::File { size, .. }) => Some(*size),
            (Object::Page(_, p), Body::File { pages, .. }) => {
                pages.get(usize::try_from(p).ok()?).copied()
            }
            _ => None,
        }
    }

    /// The current version of the object with id `id` ([`Object::id`]), or
    /// `None` if it does not exist. The id keeps only an inode's slot, so
    /// this looks at whichever inode lives in that slot now. That is sound
    /// for validation: versions are unique across the filesystem, so a new
    /// inode in a reused slot never has an old object's version.
    pub fn version_by_id(&self, id: u64) -> Option<u64> {
        let s = usize::try_from((id >> 30) & 0xFFFF_FFFF).ok()?;
        let ino = Ino((u64::from(*self.gens.get(s)?) << 32) | s as u64);
        let object = match id >> 62 {
            0 => Object::Meta(ino),
            1 => Object::Entries(ino),
            2 => Object::Size(ino),
            _ => Object::Page(ino, id & 0x3FFF_FFFF),
        };
        self.version(object)
    }

    fn child(&self, dir: Ino, name: &str) -> Result<Option<Ino>, Errno> {
        match &self.node(dir)?.body {
            Body::Dir { children, .. } => Ok(children
                .iter()
                .copied()
                .find(|&c| self.node(c).is_ok_and(|n| n.name == name))),
            Body::File { .. } => Err(Errno::NotDir),
        }
    }

    fn record_entries(&self, dir: Ino, rec: &mut impl Recorder) -> Result<(), Errno> {
        match &self.node(dir)?.body {
            Body::Dir { entries, .. } => {
                rec.read(Object::Entries(dir), *entries);
                Ok(())
            }
            Body::File { .. } => Err(Errno::NotDir),
        }
    }

    /// Resolve `path` from directory `start`, with the same capability rules
    /// as [`crate::Fs::lookup`]. Every directory searched is recorded
    /// (including on failure: a missing name is a result too).
    pub fn lookup(&self, start: Ino, path: &str, rec: &mut impl Recorder) -> Result<Ino, Errno> {
        if path.len() > MAX_PATH {
            return Err(Errno::NameTooLong);
        }
        let mut depth = 0usize;
        let mut cur = start;
        self.record_entries(cur, rec)?;
        for comp in path.split('/') {
            match comp {
                "" | "." => {}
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
                    self.record_entries(cur, rec)?;
                    cur = self.child(cur, name)?.ok_or(Errno::NoEnt)?;
                    depth += 1;
                }
            }
        }
        Ok(cur)
    }

    /// Create `name` in `dir`.
    pub fn create(&mut self, dir: Ino, name: &str, kind: FileKind) -> Result<Ino, Errno> {
        check_name(name)?;
        if self.child(dir, name)?.is_some() {
            return Err(Errno::Exist);
        }
        let body = match kind {
            FileKind::Directory => Body::Dir {
                children: Vec::new(),
                entries: 0,
            },
            FileKind::Regular => Body::File {
                data: Vec::new(),
                size: 0,
                pages: Vec::new(),
            },
            _ => return Err(Errno::Inval),
        };
        let free = self.slots.iter().position(Option::is_none);
        if free.is_none() && self.slots.len() >= self.limits.max_inodes {
            return Err(Errno::NoSpace);
        }
        let mut owned = String::new();
        owned.try_reserve(name.len()).map_err(|_| Errno::NoMem)?;
        owned.push_str(name);
        if let Some(Body::Dir { children, .. }) = self.node_mut(dir).ok().map(|n| &mut n.body) {
            children.try_reserve(1).map_err(|_| Errno::NoMem)?;
        }
        let s = match free {
            Some(s) => s,
            None => {
                self.slots.try_reserve(1).map_err(|_| Errno::NoMem)?;
                self.gens.try_reserve(1).map_err(|_| Errno::NoMem)?;
                self.slots.push(None);
                self.gens.push(0);
                self.slots.len() - 1
            }
        };
        let generation = self.gens.get(s).copied().unwrap_or(0);
        let ino = Ino((u64::from(generation) << 32) | s as u64);
        let v = self.tick();
        let mut node = Node {
            name: owned,
            parent: dir,
            meta: v,
            body,
        };
        match &mut node.body {
            Body::Dir { entries, .. } => *entries = v,
            Body::File { size, .. } => *size = v,
        }
        if let Some(slot) = self.slots.get_mut(s) {
            *slot = Some(node);
        }
        // Insert in name order, then bump the parent.
        let pos = match &self.node(dir)?.body {
            Body::Dir { children, .. } => children
                .iter()
                .position(|&c| self.node(c).is_ok_and(|n| n.name.as_str() > name))
                .unwrap_or(children.len()),
            Body::File { .. } => 0,
        };
        let v = self.tick();
        let parent = self.node_mut(dir)?;
        parent.meta = v;
        if let Body::Dir { children, entries } = &mut parent.body {
            children.insert(pos, ino);
            *entries = v;
        }
        Ok(ino)
    }

    /// Remove `name` from `dir` (a file, or an empty directory).
    pub fn unlink(&mut self, dir: Ino, name: &str) -> Result<(), Errno> {
        check_name(name)?;
        let ino = self.child(dir, name)?.ok_or(Errno::NoEnt)?;
        let freed = match &self.node(ino)?.body {
            Body::Dir { children, .. } if !children.is_empty() => return Err(Errno::NotEmpty),
            Body::Dir { .. } => 0,
            Body::File { data, .. } => data.len(),
        };
        let s = slot(ino);
        if let Some(slot) = self.slots.get_mut(s) {
            *slot = None;
        }
        if let Some(g) = self.gens.get_mut(s) {
            *g = g.wrapping_add(1);
        }
        self.bytes -= freed;
        let v = self.tick();
        let parent = self.node_mut(dir)?;
        parent.meta = v;
        if let Body::Dir { children, entries } = &mut parent.body {
            children.retain(|&c| c != ino);
            *entries = v;
        }
        Ok(())
    }

    /// Write `data` at `offset`, extending the file (with zeros) if needed.
    /// Returns the bytes written (all of them, or an error and no change).
    pub fn write(&mut self, ino: Ino, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        let end = offset
            .checked_add(data.len() as u64)
            .filter(|&e| e <= MAX_FILE)
            .ok_or(Errno::NoSpace)?;
        let end = usize::try_from(end).map_err(|_| Errno::NoSpace)?;
        let start = usize::try_from(offset).map_err(|_| Errno::NoSpace)?;
        let (bytes, max_bytes) = (self.bytes, self.limits.max_bytes);
        let v = self.tick();
        let node = self.node_mut(ino)?;
        let Body::File {
            data: buf,
            size,
            pages,
        } = &mut node.body
        else {
            return Err(Errno::IsDir);
        };
        if data.is_empty() {
            return Ok(0);
        }
        let old_len = buf.len();
        let new_len = old_len.max(end);
        let grow = new_len - old_len;
        if bytes + grow > max_bytes {
            return Err(Errno::NoSpace);
        }
        buf.try_reserve(grow).map_err(|_| Errno::NoMem)?;
        let new_pages = pages_for(new_len);
        pages
            .try_reserve(new_pages.saturating_sub(pages.len()))
            .map_err(|_| Errno::NoMem)?;
        buf.resize(new_len, 0);
        if let Some(dst) = buf.get_mut(start..end) {
            dst.copy_from_slice(data);
        }
        // Touched pages: the written range, and any zero-filled gap before it.
        let first = old_len.min(start) / PAGE;
        let last = pages_for(end).min(new_pages);
        pages.resize(new_pages, v);
        for p in pages.iter_mut().take(last).skip(first) {
            *p = v;
        }
        if new_len != old_len {
            *size = v;
        }
        node.meta = v;
        self.bytes += grow;
        Ok(data.len())
    }

    /// Set the file's length to `len`, cutting or zero-extending it.
    pub fn truncate(&mut self, ino: Ino, len: u64) -> Result<(), Errno> {
        if len > MAX_FILE {
            return Err(Errno::NoSpace);
        }
        let len = usize::try_from(len).map_err(|_| Errno::NoSpace)?;
        let (bytes, max_bytes) = (self.bytes, self.limits.max_bytes);
        let v = self.tick();
        let node = self.node_mut(ino)?;
        let Body::File { data, size, pages } = &mut node.body else {
            return Err(Errno::IsDir);
        };
        let old_len = data.len();
        if len == old_len {
            return Ok(());
        }
        if len > old_len {
            if bytes + (len - old_len) > max_bytes {
                return Err(Errno::NoSpace);
            }
            data.try_reserve(len - old_len).map_err(|_| Errno::NoMem)?;
            pages
                .try_reserve(pages_for(len).saturating_sub(pages.len()))
                .map_err(|_| Errno::NoMem)?;
        }
        data.resize(len, 0);
        if len < old_len {
            data.shrink_to_fit();
        }
        // The page holding the old or new end changes, and so does every
        // page past the shorter length.
        let first = old_len.min(len) / PAGE;
        pages.resize(pages_for(len), v);
        for p in pages.iter_mut().skip(first) {
            *p = v;
        }
        *size = v;
        node.meta = v;
        if len > old_len {
            self.bytes += len - old_len;
        } else {
            self.bytes -= old_len - len;
        }
        Ok(())
    }

    /// Copy file bytes from `offset` into `buf`; returns the count (0 at the
    /// end). Records the size and every page the bytes come from.
    pub fn read(
        &self,
        ino: Ino,
        offset: u64,
        buf: &mut [u8],
        rec: &mut impl Recorder,
    ) -> Result<usize, Errno> {
        let node = self.node(ino)?;
        let Body::File { data, size, pages } = &node.body else {
            return Err(Errno::IsDir);
        };
        rec.read(Object::Size(ino), *size);
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let n = (data.len() - start).min(buf.len());
        if n > 0 {
            for p in start / PAGE..pages_for(start + n) {
                if let Some(&v) = pages.get(p) {
                    rec.read(Object::Page(ino, p as u64), v);
                }
            }
        }
        if let (Some(dst), Some(src)) = (buf.get_mut(..n), data.get(start..start + n)) {
            dst.copy_from_slice(src);
        }
        Ok(n)
    }

    /// Metadata. The version is the `Meta` version.
    pub fn stat(&self, ino: Ino, rec: &mut impl Recorder) -> Result<Stat, Errno> {
        let node = self.node(ino)?;
        rec.read(Object::Meta(ino), node.meta);
        let (kind, size) = match &node.body {
            Body::Dir { .. } => (FileKind::Directory, 0),
            Body::File { data, .. } => (FileKind::Regular, data.len() as u64),
        };
        Ok(Stat {
            kind,
            ino: ino.0,
            size,
            version: node.meta,
        })
    }

    /// The `index`-th entry of `dir` in name order, or `None` past the end.
    pub fn readdir(
        &self,
        dir: Ino,
        index: u64,
        rec: &mut impl Recorder,
    ) -> Result<Option<(Ino, &str, FileKind)>, Errno> {
        self.record_entries(dir, rec)?;
        let Body::Dir { children, .. } = &self.node(dir)?.body else {
            return Err(Errno::NotDir);
        };
        let Some(&ino) = usize::try_from(index).ok().and_then(|i| children.get(i)) else {
            return Ok(None);
        };
        let n = self.node(ino)?;
        let kind = match n.body {
            Body::Dir { .. } => FileKind::Directory,
            Body::File { .. } => FileKind::Regular,
        };
        Ok(Some((ino, n.name.as_str(), kind)))
    }
}

#[cfg(test)]
mod tests;
