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

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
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

/// One 4 KiB page of file data. Pages are shared between snapshots and
/// copied on the first write after a snapshot ([`Arc::make_mut`]). The
/// bytes are boxed apart from the reference counts, so a page is exactly
/// one 4 KiB allocation (one frame in the kernel heap).
type Page = Box<[u8; PAGE]>;

#[derive(Debug, Clone)]
enum Body {
    Dir {
        /// Sorted by name.
        children: Vec<Ino>,
        entries: u64,
    },
    File {
        /// `len.div_ceil(PAGE)` pages. Bytes past `len` in the last page
        /// are always zero.
        data: Vec<Arc<Page>>,
        /// Length in bytes.
        len: usize,
        size: u64,
        /// One version per page of `data`.
        pages: Vec<u64>,
    },
    /// A symbolic link (M10). Its target is fixed at creation; the walk
    /// through it is the namespace layer's (`crate::ns`), not this one's.
    Symlink { target: String },
}

#[derive(Debug, Clone)]
struct Node {
    name: String,
    parent: Ino,
    meta: u64,
    body: Body,
}

/// One node of an [`TmpFs::export`] walk.
#[derive(Debug)]
pub struct Exported<'a> {
    /// Its inode.
    pub ino: Ino,
    /// Its parent (`None` for the walk's top).
    pub parent: Option<Ino>,
    /// Its name.
    pub name: &'a str,
    /// What it is and holds.
    pub body: ExportedBody<'a>,
}

/// What an exported node holds.
#[derive(Debug)]
pub enum ExportedBody<'a> {
    /// A directory (its children follow it in the walk).
    Dir,
    /// A file: its length, and each page as `(identity, bytes)`.
    File {
        /// Length in bytes.
        len: u64,
        /// Pages in order.
        pages: Vec<(usize, &'a [u8; PAGE])>,
    },
    /// A symbolic link's target.
    Symlink(&'a str),
}

/// The filesystem.
///
/// # Snapshots (M8b, ADR-0033)
/// `clone()` is a copy-on-write snapshot: it copies the inode table, a
/// vector of reference-counted nodes, and shares every node and every data
/// page. The first change to a node after a snapshot copies that node (its
/// name, child list and page list, not the pages), and the first write to a
/// page copies that page. A snapshot therefore costs about the memory
/// written after it. [`TmpFs::restore`] goes back to a snapshot without
/// ever moving the version clock backwards.
#[derive(Debug, Clone)]
pub struct TmpFs {
    /// Slot `i` holds the inode `Ino(gen << 32 | i)` with `gens[i] == gen`.
    slots: Vec<Option<Arc<Node>>>,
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

fn zero_page() -> Arc<Page> {
    Arc::new(Box::new([0u8; PAGE]))
}

/// FNV-1a, for [`TmpFs::content_digest`].
fn fnv(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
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
        fs.slots.push(Some(Arc::new(Node {
            name: String::new(),
            parent: Ino::ROOT,
            meta: v,
            body: Body::Dir {
                children: Vec::new(),
                entries: v,
            },
        })));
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
            .and_then(Option::as_deref)
            .ok_or(Errno::BadHandle)
    }

    /// The node, made private to this filesystem first (copy on write).
    fn node_mut(&mut self, ino: Ino) -> Result<&mut Node, Errno> {
        self.node(ino)?;
        self.slots
            .get_mut(slot(ino))
            .and_then(Option::as_mut)
            .map(Arc::make_mut)
            .ok_or(Errno::BadHandle)
    }

    /// The version clock: every version issued so far is at most this.
    pub fn clock(&self) -> u64 {
        self.clock
    }

    /// Go back to `snapshot` (a `clone()` of this filesystem taken
    /// earlier). Every file, directory and version becomes what it was in
    /// the snapshot, except the version clock, which never goes backwards:
    /// a version issued after the snapshot is never issued again, so an old
    /// read-set entry can never match a different object state.
    pub fn restore(&mut self, snapshot: &TmpFs) {
        let clock = self.clock.max(snapshot.clock);
        *self = snapshot.clone();
        self.clock = clock;
    }

    /// Visit an id for every allocation this filesystem holds (nodes and
    /// data pages) with its size in bytes. Two filesystems share an
    /// allocation exactly when they report the same id, which is how undo
    /// accounts the memory a snapshot keeps alive.
    pub fn for_each_allocation(&self, mut f: impl FnMut(usize, usize)) {
        for node in self.slots.iter().flatten() {
            f(Arc::as_ptr(node) as usize, core::mem::size_of::<Node>());
            if let Body::File { data, .. } = &node.body {
                for page in data {
                    f(page.as_ptr() as usize, PAGE);
                }
            }
        }
    }

    /// Zero every data page no other snapshot shares, before this one is
    /// dropped (undo wipes old contents instead of just freeing them).
    /// Returns the pages wiped.
    pub fn wipe_unshared(&mut self) -> usize {
        let mut n = 0;
        for node in self.slots.iter_mut().flatten() {
            // A shared node shares its pages too, whatever their counts say.
            let Some(node) = Arc::get_mut(node) else {
                continue;
            };
            if let Body::File { data, .. } = &mut node.body {
                for page in data.iter_mut() {
                    if let Some(p) = Arc::get_mut(page) {
                        p.fill(0);
                        n += 1;
                    }
                }
            }
        }
        n
    }

    /// Walk the subtree under `top` in parent-first order (M11 persistence):
    /// for every node, its id, its parent's id (`None` for `top`), its name,
    /// and what it holds. Pages are reported with an identity that two
    /// snapshots share exactly when they share the page, so a commit can
    /// tell which pages changed since the last one.
    pub fn export(&self, top: Ino, mut f: impl FnMut(Exported<'_>)) -> Result<(), Errno> {
        let mut stack = alloc::vec![(top, None::<Ino>)];
        while let Some((ino, parent)) = stack.pop() {
            let node = self.node(ino)?;
            let body = match &node.body {
                Body::Dir { children, .. } => {
                    for &c in children.iter().rev() {
                        stack.push((c, Some(ino)));
                    }
                    ExportedBody::Dir
                }
                Body::File { data, len, .. } => ExportedBody::File {
                    len: *len as u64,
                    pages: data
                        .iter()
                        .map(|p| (Arc::as_ptr(p) as usize, &***p))
                        .collect(),
                },
                Body::Symlink { target } => ExportedBody::Symlink(target),
            };
            f(Exported {
                ino,
                parent,
                name: &node.name,
                body,
            });
        }
        Ok(())
    }

    /// Set a file's whole contents from pages (M11 mount): `len` bytes, the
    /// pages in order (`None` is a hole, read as zeros). Returns the new
    /// pages' identities ([`TmpFs::export`]), `None` for holes.
    pub fn load_file(
        &mut self,
        ino: Ino,
        len: u64,
        pages: alloc::vec::Vec<Option<Box<[u8; PAGE]>>>,
    ) -> Result<alloc::vec::Vec<Option<usize>>, Errno> {
        let len_us = usize::try_from(len).map_err(|_| Errno::NoSpace)?;
        if pages.len() != pages_for(len_us) || len > MAX_FILE {
            return Err(Errno::Inval);
        }
        let old = match &self.node(ino)?.body {
            Body::File { len, .. } => *len,
            _ => return Err(Errno::IsDir),
        };
        let bytes = self.bytes - old + len_us;
        if bytes > self.limits.max_bytes {
            return Err(Errno::NoSpace);
        }
        let mut data = Vec::new();
        data.try_reserve(pages.len()).map_err(|_| Errno::NoMem)?;
        let mut ids = Vec::new();
        for p in pages {
            let page = match p {
                Some(b) => {
                    let a = Arc::new(b);
                    ids.push(Some(Arc::as_ptr(&a) as usize));
                    a
                }
                None => {
                    ids.push(None);
                    zero_page()
                }
            };
            data.push(page);
        }
        let v = self.tick();
        let node = self.node_mut(ino)?;
        node.meta = v;
        if let Body::File {
            data: d,
            len: l,
            size,
            pages: versions,
        } = &mut node.body
        {
            *versions = alloc::vec![v; data.len()];
            *d = data;
            *l = len_us;
            *size = v;
        }
        self.bytes = bytes;
        Ok(ids)
    }

    /// The version clock (M11 keeps it across reboots, so versions only
    /// ever grow).
    pub fn set_clock_at_least(&mut self, clock: u64) {
        self.clock = self.clock.max(clock);
    }

    /// A digest of everything a reader can observe: every path, kind and
    /// file content, in name order. Versions are not included, so a
    /// restored filesystem has the digest of its snapshot.
    pub fn content_digest(&self) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325;
        let mut stack = alloc::vec![(Ino::ROOT, String::from("/"))];
        while let Some((ino, path)) = stack.pop() {
            let Ok(node) = self.node(ino) else { continue };
            h = fnv(h, path.as_bytes());
            match &node.body {
                Body::Dir { children, .. } => {
                    h = fnv(h, b"/d");
                    for &c in children.iter().rev() {
                        if let Ok(n) = self.node(c) {
                            let mut p = path.clone();
                            p.push_str(&n.name);
                            if matches!(n.body, Body::Dir { .. }) {
                                p.push('/');
                            }
                            stack.push((c, p));
                        }
                    }
                }
                Body::Symlink { target } => {
                    h = fnv(h, b"/l");
                    h = fnv(h, target.as_bytes());
                }
                Body::File { data, len, .. } => {
                    h = fnv(h, b"/f");
                    h = fnv(h, &(*len as u64).to_le_bytes());
                    let mut left = *len;
                    for page in data {
                        let n = left.min(PAGE);
                        h = fnv(h, page.get(..n).unwrap_or(&[]));
                        left -= n;
                    }
                }
            }
        }
        h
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
            Body::File { .. } | Body::Symlink { .. } => Err(Errno::NotDir),
        }
    }

    fn record_entries(&self, dir: Ino, rec: &mut impl Recorder) -> Result<(), Errno> {
        match &self.node(dir)?.body {
            Body::Dir { entries, .. } => {
                rec.read(Object::Entries(dir), *entries);
                Ok(())
            }
            Body::File { .. } | Body::Symlink { .. } => Err(Errno::NotDir),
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

    /// Look up one name in `dir`, recording the directory's entries (a
    /// missing name is a result too). Symbolic links are returned, not
    /// followed.
    pub fn lookup_child(
        &self,
        dir: Ino,
        name: &str,
        rec: &mut impl Recorder,
    ) -> Result<Ino, Errno> {
        if name.len() > MAX_NAME {
            return Err(Errno::NameTooLong);
        }
        self.record_entries(dir, rec)?;
        self.child(dir, name)?.ok_or(Errno::NoEnt)
    }

    /// The target of a symbolic link (`Inval` for anything else).
    pub fn readlink(&self, ino: Ino, rec: &mut impl Recorder) -> Result<&str, Errno> {
        let node = self.node(ino)?;
        rec.read(Object::Meta(ino), node.meta);
        match &node.body {
            Body::Symlink { target } => Ok(target),
            _ => Err(Errno::Inval),
        }
    }

    /// Create a symbolic link `name` in `dir` pointing at `target`.
    pub fn symlink(&mut self, dir: Ino, name: &str, target: &str) -> Result<Ino, Errno> {
        check_name(name)?;
        if target.is_empty() {
            return Err(Errno::NoEnt);
        }
        if target.len() > MAX_PATH {
            return Err(Errno::NameTooLong);
        }
        if self.child(dir, name)?.is_some() {
            return Err(Errno::Exist);
        }
        let mut t = String::new();
        t.try_reserve(target.len()).map_err(|_| Errno::NoMem)?;
        t.push_str(target);
        self.insert(dir, name, Body::Symlink { target: t })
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
                len: 0,
                size: 0,
                pages: Vec::new(),
            },
            _ => return Err(Errno::Inval),
        };
        self.insert(dir, name, body)
    }

    fn insert(&mut self, dir: Ino, name: &str, body: Body) -> Result<Ino, Errno> {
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
            Body::Symlink { .. } => {}
        }
        if let Some(slot) = self.slots.get_mut(s) {
            *slot = Some(Arc::new(node));
        }
        // Insert in name order, then bump the parent.
        let pos = match &self.node(dir)?.body {
            Body::Dir { children, .. } => children
                .iter()
                .position(|&c| self.node(c).is_ok_and(|n| n.name.as_str() > name))
                .unwrap_or(children.len()),
            Body::File { .. } | Body::Symlink { .. } => 0,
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
            Body::Dir { .. } | Body::Symlink { .. } => 0,
            Body::File { len, .. } => *len,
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

    /// Move `name` in `from` to `to_name` in `to`, atomically replacing
    /// what is there (M9b, `rename(2)`): a file replaces a file, a
    /// directory replaces an empty directory. A directory can't move into
    /// itself or below itself (`Inval`).
    pub fn rename(&mut self, from: Ino, name: &str, to: Ino, to_name: &str) -> Result<(), Errno> {
        check_name(name)?;
        check_name(to_name)?;
        let ino = self.child(from, name)?.ok_or(Errno::NoEnt)?;
        if !matches!(self.node(to)?.body, Body::Dir { .. }) {
            return Err(Errno::NotDir);
        }
        let is_dir = matches!(self.node(ino)?.body, Body::Dir { .. });
        if is_dir {
            // `to` must not be `ino` or below it.
            let mut cur = to;
            loop {
                if cur == ino {
                    return Err(Errno::Inval);
                }
                if cur == Ino::ROOT {
                    break;
                }
                cur = self.node(cur)?.parent;
            }
        }
        if let Some(old) = self.child(to, to_name)? {
            if old == ino {
                return Ok(());
            }
            match (&self.node(old)?.body, is_dir) {
                (Body::Dir { .. }, false) => return Err(Errno::IsDir),
                (Body::Dir { children, .. }, true) if !children.is_empty() => {
                    return Err(Errno::NotEmpty);
                }
                (Body::Dir { .. }, true) => {}
                (_, true) => return Err(Errno::NotDir),
                (_, false) => {}
            }
            self.unlink(to, to_name)?;
        }
        let mut owned = String::new();
        owned.try_reserve(to_name.len()).map_err(|_| Errno::NoMem)?;
        owned.push_str(to_name);
        if let Body::Dir { children, .. } = &mut self.node_mut(to)?.body {
            children.try_reserve(1).map_err(|_| Errno::NoMem)?;
        }
        // Out of the old directory.
        let v = self.tick();
        let parent = self.node_mut(from)?;
        parent.meta = v;
        if let Body::Dir { children, entries } = &mut parent.body {
            children.retain(|&c| c != ino);
            *entries = v;
        }
        // Renamed and re-parented.
        let v = self.tick();
        let node = self.node_mut(ino)?;
        node.name = owned;
        node.parent = to;
        node.meta = v;
        // Into the new one, in name order.
        let pos = match &self.node(to)?.body {
            Body::Dir { children, .. } => children
                .iter()
                .position(|&c| self.node(c).is_ok_and(|n| n.name.as_str() > to_name))
                .unwrap_or(children.len()),
            _ => 0,
        };
        let v = self.tick();
        let parent = self.node_mut(to)?;
        parent.meta = v;
        if let Body::Dir { children, entries } = &mut parent.body {
            children.insert(pos, ino);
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
        if !matches!(self.node(ino)?.body, Body::File { .. }) {
            return Err(Errno::IsDir);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let v = self.tick();
        let node = self.node_mut(ino)?;
        let Body::File {
            data: buf,
            len,
            size,
            pages,
        } = &mut node.body
        else {
            return Err(Errno::IsDir);
        };
        let old_len = *len;
        let new_len = old_len.max(end);
        let grow = new_len - old_len;
        if bytes + grow > max_bytes {
            return Err(Errno::NoSpace);
        }
        let new_pages = pages_for(new_len);
        let extra = new_pages.saturating_sub(buf.len());
        buf.try_reserve(extra).map_err(|_| Errno::NoMem)?;
        pages.try_reserve(extra).map_err(|_| Errno::NoMem)?;
        // Zero pages for the gap and the new end; the tail of the old last
        // page is already zero.
        buf.resize_with(new_pages, zero_page);
        let mut done = 0;
        while done < data.len() {
            let at = start + done;
            let (p, off) = (at / PAGE, at % PAGE);
            let n = (PAGE - off).min(data.len() - done);
            if let (Some(page), Some(src)) = (buf.get_mut(p), data.get(done..done + n)) {
                // Copies the page if a snapshot still shares it.
                if let Some(dst) = Arc::make_mut(page).get_mut(off..off + n) {
                    dst.copy_from_slice(src);
                }
            }
            done += n;
        }
        *len = new_len;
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
        let new = usize::try_from(len).map_err(|_| Errno::NoSpace)?;
        let (bytes, max_bytes) = (self.bytes, self.limits.max_bytes);
        let Body::File { len: old_len, .. } = self.node(ino)?.body else {
            return Err(Errno::IsDir);
        };
        if new == old_len {
            return Ok(());
        }
        if new > old_len && bytes + (new - old_len) > max_bytes {
            return Err(Errno::NoSpace);
        }
        let v = self.tick();
        let node = self.node_mut(ino)?;
        let Body::File {
            data,
            len,
            size,
            pages,
        } = &mut node.body
        else {
            return Err(Errno::IsDir);
        };
        let new_pages = pages_for(new);
        let extra = new_pages.saturating_sub(data.len());
        data.try_reserve(extra).map_err(|_| Errno::NoMem)?;
        pages.try_reserve(extra).map_err(|_| Errno::NoMem)?;
        data.resize_with(new_pages, zero_page);
        if new < old_len {
            data.shrink_to_fit();
            // Keep the invariant: bytes past the end of the last page are zero.
            if new % PAGE != 0
                && let Some(last) = data.last_mut()
                && let Some(tail) = Arc::make_mut(last).get_mut(new % PAGE..)
            {
                tail.fill(0);
            }
        }
        *len = new;
        // The page holding the old or new end changes, and so does every
        // page past the shorter length.
        let first = old_len.min(new) / PAGE;
        pages.resize(new_pages, v);
        for p in pages.iter_mut().skip(first) {
            *p = v;
        }
        *size = v;
        node.meta = v;
        if new > old_len {
            self.bytes += new - old_len;
        } else {
            self.bytes -= old_len - new;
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
        let Body::File {
            data,
            len,
            size,
            pages,
        } = &node.body
        else {
            return Err(Errno::IsDir);
        };
        rec.read(Object::Size(ino), *size);
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(*len);
        let n = (*len - start).min(buf.len());
        if n > 0 {
            for p in start / PAGE..pages_for(start + n) {
                if let Some(&v) = pages.get(p) {
                    rec.read(Object::Page(ino, p as u64), v);
                }
            }
        }
        let mut done = 0;
        while done < n {
            let at = start + done;
            let (p, off) = (at / PAGE, at % PAGE);
            let k = (PAGE - off).min(n - done);
            if let (Some(dst), Some(src)) = (
                buf.get_mut(done..done + k),
                data.get(p).and_then(|page| page.get(off..off + k)),
            ) {
                dst.copy_from_slice(src);
            }
            done += k;
        }
        Ok(n)
    }

    /// Metadata. The version is the `Meta` version.
    pub fn stat(&self, ino: Ino, rec: &mut impl Recorder) -> Result<Stat, Errno> {
        let node = self.node(ino)?;
        rec.read(Object::Meta(ino), node.meta);
        let (kind, size) = match &node.body {
            Body::Dir { .. } => (FileKind::Directory, 0),
            Body::File { len, .. } => (FileKind::Regular, *len as u64),
            Body::Symlink { target } => (FileKind::Symlink, target.len() as u64),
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
            Body::Symlink { .. } => FileKind::Symlink,
        };
        Ok(Some((ino, n.name.as_str(), kind)))
    }
}

#[cfg(test)]
mod tests;
