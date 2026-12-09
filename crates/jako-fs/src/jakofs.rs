// SPDX-License-Identifier: GPL-2.0-only
//! JakoFS (M11a, ADR-0042): the tmpfs, persisted with copy-on-write
//! commits.
//!
//! The working filesystem is the in-memory [`TmpFs`] (already copy-on-write
//! and versioned, ADR-0033). A **commit** writes the subtrees to persist
//! (`/cfg` and `/data`) to the device:
//! 1. every data page not already on disk gets a new block (pages the last
//!    commit wrote are recognized by identity, so a commit writes only what
//!    changed);
//! 2. the metadata (names, kinds, lengths, links, and for each page its
//!    block and CRC32C) is written as a stream of new blocks, listed by a
//!    chain of index blocks;
//! 3. the device is flushed;
//! 4. a superblock pointing at the index, with the next generation number,
//!    is written to the next slot of a ring of [`SLOTS`];
//! 5. the device is flushed again.
//!
//! Nothing a committed generation uses is ever overwritten: a block is
//! reused only once neither of the last two generations refers to it. So
//! a crash at any point leaves the newest complete generation mountable,
//! and the one before it as a fallback. [`mount`] tries generations from the
//! newest down and takes the first whose every block checks out.
//!
//! **Integrity:** every pointer carries the CRC32C of the block it points
//! at, and the superblock its own, so a flipped bit, a torn write or a
//! misdirected write is detected, never returned as data.
//!
//! **Honest limits (M11a):** the whole persisted tree is loaded into memory
//! at mount, and the metadata is rewritten whole on every commit. That is
//! right for configuration and documents (tens of megabytes, thousands of
//! files); paging file data on demand, and a B-tree for metadata, are
//! M11b. Owners, modes and timestamps are not stored yet (M11b).

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, FileKind};

use crate::Ino;
use crate::tmpfs::{ExportedBody, PAGE, TmpFs};

/// Block size: a tmpfs page.
pub const BLOCK: usize = PAGE;
/// Superblock slots at the start of the device.
pub const SLOTS: u64 = 4;
/// Format magic.
pub const MAGIC: &[u8; 8] = b"JAKOFS\x00\x01";
const META_MAGIC: &[u8; 4] = b"JMET";
/// Index entries per index block: `(next u64, next crc u32, count u32)`
/// then `(block u64, crc u32)` pairs.
const PER_INDEX: usize = (BLOCK - 16) / 12;
/// The smallest device: the slots and a few blocks.
pub const MIN_BLOCKS: u64 = SLOTS + 8;

/// A block device.
pub trait Device {
    /// Size in blocks.
    fn blocks(&self) -> u64;
    /// Read block `b`.
    fn read(&mut self, b: u64, buf: &mut [u8; BLOCK]) -> Result<(), Errno>;
    /// Write block `b` (it may stay in a volatile cache until [`Device::flush`]).
    fn write(&mut self, b: u64, buf: &[u8; BLOCK]) -> Result<(), Errno>;
    /// Make every write so far durable.
    fn flush(&mut self) -> Result<(), Errno>;
}

/// CRC32C (Castagnoli), bitwise reflected, table-driven.
pub fn crc32c(data: &[u8]) -> u32 {
    // A `const` initializer can't use `get_mut`; `i < 256` keeps it in bounds.
    #[allow(clippy::indexing_slicing)]
    static TABLE: [u32; 256] = {
        let mut t = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x82F6_3B78
                } else {
                    c >> 1
                };
                k += 1;
            }
            t[i] = c;
            i += 1;
        }
        t
    };
    let mut c = !0u32;
    for &b in data {
        // Masked to 0..=255: in bounds.
        c = TABLE
            .get(((c ^ u32::from(b)) & 0xFF) as usize)
            .copied()
            .unwrap_or(0)
            ^ (c >> 8);
    }
    !c
}

/// Why a mount or commit failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsErr {
    /// No generation could be read: every one has a bad checksum, or the
    /// device was never formatted. Carries the first bad block found.
    Corrupt(u64),
    /// The device is too small, or full.
    NoSpace,
    /// The device failed.
    Io(Errno),
    /// The tree could not be loaded into the tmpfs.
    Load(Errno),
}

/// A pointer: a block and the CRC32C of its contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Ptr {
    block: u64,
    crc: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Super {
    generation: u64,
    blocks: u64,
    clock: u64,
    index: Ptr,
    meta_len: u64,
}

fn put(b: &mut [u8], at: usize, bytes: &[u8]) {
    if let Some(dst) = b.get_mut(at..at + bytes.len()) {
        dst.copy_from_slice(bytes);
    }
}
fn put_u32(b: &mut [u8], at: usize, v: u32) {
    put(b, at, &v.to_le_bytes());
}
fn put_u64(b: &mut [u8], at: usize, v: u64) {
    put(b, at, &v.to_le_bytes());
}
fn get_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn get_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

impl Super {
    fn encode(&self) -> Box<[u8; BLOCK]> {
        let mut b = Box::new([0u8; BLOCK]);
        put(&mut *b, 0, MAGIC);
        put_u64(&mut *b, 8, self.generation);
        put_u64(&mut *b, 16, self.blocks);
        put_u64(&mut *b, 24, self.clock);
        put_u64(&mut *b, 32, self.index.block);
        put_u32(&mut *b, 40, self.index.crc);
        put_u64(&mut *b, 44, self.meta_len);
        let crc = crc32c(b.get(..52).unwrap_or(&[]));
        put_u32(&mut *b, 52, crc);
        b
    }

    fn decode(b: &[u8; BLOCK]) -> Option<Super> {
        if b.get(..8)? != MAGIC || get_u32(b, 52)? != crc32c(b.get(..52)?) {
            return None;
        }
        Some(Super {
            generation: get_u64(b, 8)?,
            blocks: get_u64(b, 16)?,
            clock: get_u64(b, 24)?,
            index: Ptr {
                block: get_u64(b, 32)?,
                crc: get_u32(b, 40)?,
            },
            meta_len: get_u64(b, 44)?,
        })
    }
}

/// One node of a loaded tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Rec {
    Dir,
    File { len: u64, pages: Vec<Option<Ptr>> },
    Symlink(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Node {
    /// Index of the parent in the stream; `u32::MAX` for a top directory
    /// (child of the tmpfs root).
    parent: u32,
    name: String,
    rec: Rec,
}

fn encode_meta(nodes: &[Node]) -> Vec<u8> {
    let mut m = Vec::new();
    m.extend_from_slice(META_MAGIC);
    m.extend_from_slice(&(nodes.len() as u32).to_le_bytes());
    for n in nodes {
        m.extend_from_slice(&n.parent.to_le_bytes());
        m.extend_from_slice(&(n.name.len() as u16).to_le_bytes());
        m.extend_from_slice(n.name.as_bytes());
        match &n.rec {
            Rec::Dir => m.push(FileKind::Directory as u8),
            Rec::Symlink(t) => {
                m.push(FileKind::Symlink as u8);
                m.extend_from_slice(&(t.len() as u16).to_le_bytes());
                m.extend_from_slice(t.as_bytes());
            }
            Rec::File { len, pages } => {
                m.push(FileKind::Regular as u8);
                m.extend_from_slice(&len.to_le_bytes());
                for p in pages {
                    let p = p.unwrap_or(Ptr { block: 0, crc: 0 });
                    m.extend_from_slice(&p.block.to_le_bytes());
                    m.extend_from_slice(&p.crc.to_le_bytes());
                }
            }
        }
    }
    m
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Option<&[u8]> {
        let s = self.b.get(self.at..self.at.checked_add(n)?)?;
        self.at += n;
        Some(s)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(u16::from_le_bytes(self.take(2)?.try_into().ok()?))
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn str(&mut self, n: usize) -> Option<String> {
        Some(String::from(core::str::from_utf8(self.take(n)?).ok()?))
    }
}

fn decode_meta(m: &[u8], blocks: u64) -> Option<Vec<Node>> {
    let mut r = Reader { b: m, at: 0 };
    if r.take(4)? != META_MAGIC {
        return None;
    }
    let count = r.u32()? as usize;
    let mut nodes = Vec::new();
    for i in 0..count {
        let parent = r.u32()?;
        if parent != u32::MAX && parent as usize >= i {
            return None; // parents come first
        }
        let nlen = usize::from(r.u16()?);
        let name = r.str(nlen)?;
        let rec = match FileKind::from_u8(*r.take(1)?.first()?)? {
            FileKind::Directory => Rec::Dir,
            FileKind::Symlink => {
                let n = usize::from(r.u16()?);
                Rec::Symlink(r.str(n)?)
            }
            FileKind::Regular => {
                let len = r.u64()?;
                let n = usize::try_from(len.div_ceil(BLOCK as u64)).ok()?;
                let mut pages = Vec::new();
                pages.try_reserve(n).ok()?;
                for _ in 0..n {
                    let block = r.u64()?;
                    let crc = r.u32()?;
                    if block != 0 && (block < SLOTS || block >= blocks) {
                        return None;
                    }
                    pages.push((block != 0).then_some(Ptr { block, crc }));
                }
                Rec::File { len, pages }
            }
            FileKind::CharDevice => return None,
        };
        nodes.push(Node { parent, name, rec });
    }
    Some(nodes)
}

/// A mounted JakoFS.
#[derive(Debug)]
pub struct JakoFs<D: Device> {
    dev: D,
    sup: Super,
    /// The slot the current superblock is in.
    slot: u64,
    /// Data pages on disk by identity: what the last commit wrote.
    pages: BTreeMap<usize, Ptr>,
    /// A copy-on-write snapshot of what was last committed (or loaded). It
    /// keeps those pages alive, so no new page can get the address, and so
    /// the identity, of one that is on disk.
    last: Option<TmpFs>,
    /// Blocks the current generation uses (data, metadata, index).
    current: BTreeSet<u64>,
    /// Blocks the generation before it uses (kept for a fallback).
    previous: BTreeSet<u64>,
    /// Next block to try when allocating.
    hand: u64,
}

fn read_block<D: Device>(dev: &mut D, p: Ptr) -> Result<Box<[u8; BLOCK]>, FsErr> {
    let mut b = Box::new([0u8; BLOCK]);
    dev.read(p.block, &mut b).map_err(FsErr::Io)?;
    if crc32c(&*b) != p.crc {
        return Err(FsErr::Corrupt(p.block));
    }
    Ok(b)
}

/// Format `dev`: an empty generation 1 in slot 0, the other slots empty.
pub fn format<D: Device>(dev: &mut D) -> Result<(), FsErr> {
    let blocks = dev.blocks();
    if blocks < MIN_BLOCKS {
        return Err(FsErr::NoSpace);
    }
    let meta = encode_meta(&[]);
    let mut data = Box::new([0u8; BLOCK]);
    put(&mut *data, 0, &meta);
    let meta_ptr = Ptr {
        block: SLOTS,
        crc: crc32c(&*data),
    };
    dev.write(SLOTS, &data).map_err(FsErr::Io)?;
    let mut index = Box::new([0u8; BLOCK]);
    put_u32(&mut *index, 12, 1);
    put_u64(&mut *index, 16, meta_ptr.block);
    put_u32(&mut *index, 24, meta_ptr.crc);
    let index_ptr = Ptr {
        block: SLOTS + 1,
        crc: crc32c(&*index),
    };
    dev.write(SLOTS + 1, &index).map_err(FsErr::Io)?;
    dev.flush().map_err(FsErr::Io)?;
    let zero = Box::new([0u8; BLOCK]);
    for s in 1..SLOTS {
        dev.write(s, &zero).map_err(FsErr::Io)?;
    }
    let sup = Super {
        generation: 1,
        blocks,
        clock: 0,
        index: index_ptr,
        meta_len: meta.len() as u64,
    };
    dev.write(0, &sup.encode()).map_err(FsErr::Io)?;
    dev.flush().map_err(FsErr::Io)
}

/// What [`mount`] read: one generation's tree, to load into a tmpfs.
#[derive(Debug)]
pub struct Loaded {
    nodes: Vec<Node>,
    data: BTreeMap<u64, Box<[u8; BLOCK]>>,
    /// The generation.
    pub generation: u64,
    /// The version clock it was committed at.
    pub clock: u64,
}

fn read_generation<D: Device>(dev: &mut D, sup: &Super) -> Result<(Loaded, BTreeSet<u64>), FsErr> {
    let mut used = BTreeSet::new();
    let mut meta = Vec::new();
    let mut next = Some(sup.index);
    let mut hops = 0u64;
    while let Some(p) = next {
        hops += 1;
        if hops > sup.blocks || p.block < SLOTS || p.block >= sup.blocks {
            return Err(FsErr::Corrupt(p.block));
        }
        let idx = read_block(dev, p)?;
        used.insert(p.block);
        let count = get_u32(&*idx, 12).unwrap_or(0) as usize;
        if count > PER_INDEX {
            return Err(FsErr::Corrupt(p.block));
        }
        for i in 0..count {
            let at = 16 + i * 12;
            let q = Ptr {
                block: get_u64(&*idx, at).unwrap_or(0),
                crc: get_u32(&*idx, at + 8).unwrap_or(0),
            };
            if q.block < SLOTS || q.block >= sup.blocks {
                return Err(FsErr::Corrupt(p.block));
            }
            meta.extend_from_slice(&*read_block(dev, q)?);
            used.insert(q.block);
        }
        let nb = get_u64(&*idx, 0).unwrap_or(0);
        next = (nb != 0).then(|| Ptr {
            block: nb,
            crc: get_u32(&*idx, 8).unwrap_or(0),
        });
    }
    let len = usize::try_from(sup.meta_len).map_err(|_| FsErr::Corrupt(sup.index.block))?;
    let nodes = meta
        .get(..len)
        .and_then(|m| decode_meta(m, sup.blocks))
        .ok_or(FsErr::Corrupt(sup.index.block))?;
    let mut data = BTreeMap::new();
    for n in &nodes {
        if let Rec::File { pages, .. } = &n.rec {
            for p in pages.iter().flatten() {
                if let alloc::collections::btree_map::Entry::Vacant(e) = data.entry(p.block) {
                    e.insert(read_block(dev, *p)?);
                    used.insert(p.block);
                }
            }
        }
    }
    Ok((
        Loaded {
            nodes,
            data,
            generation: sup.generation,
            clock: sup.clock,
        },
        used,
    ))
}

/// Mount `dev`: the generation of the newest intact superblock, whose
/// every block must check out (`Corrupt` otherwise). Load the result with
/// [`JakoFs::load_into`].
pub fn mount<D: Device>(mut dev: D) -> Result<(JakoFs<D>, Loaded), FsErr> {
    let mut supers = Vec::new();
    for s in 0..SLOTS {
        let mut b = Box::new([0u8; BLOCK]);
        dev.read(s, &mut b).map_err(FsErr::Io)?;
        if let Some(sup) = Super::decode(&b)
            && sup.blocks == dev.blocks()
        {
            supers.push((sup, s));
        }
    }
    supers.sort_by_key(|(s, _)| core::cmp::Reverse(s.generation));
    // The newest intact superblock wins. Commits flush everything before
    // writing their superblock, so a valid superblock always points at a
    // fully durable tree: a torn commit shows up as a bad superblock (and
    // the one before it is used), while a bad block under a valid
    // superblock is real corruption. That is reported, never papered over
    // by silently going back to older data.
    let Some(&(sup, slot)) = supers.first() else {
        return Err(FsErr::Corrupt(0));
    };
    let (loaded, current) = read_generation(&mut dev, &sup)?;
    // The generation before it, kept as the fallback for the next commit.
    let previous = supers
        .get(1)
        .and_then(|&(older, _)| read_generation(&mut dev, &older).ok())
        .map(|(_, used)| used)
        .unwrap_or_default();
    let fs = JakoFs {
        dev,
        sup,
        slot,
        pages: BTreeMap::new(),
        last: None,
        current,
        previous,
        hand: SLOTS,
    };
    Ok((fs, loaded))
}

impl<D: Device> JakoFs<D> {
    /// The mounted generation.
    pub fn generation(&self) -> u64 {
        self.sup.generation
    }

    /// The device (tests: inject faults).
    pub fn device_mut(&mut self) -> &mut D {
        &mut self.dev
    }

    /// Give the device back.
    pub fn into_device(self) -> D {
        self.dev
    }

    /// Blocks in use by the current generation.
    pub fn used_blocks(&self) -> usize {
        self.current.len()
    }

    /// Put `loaded` into `tmp`: each top directory replaces the tmpfs
    /// root's entry of the same name. Records which pages are on disk, so
    /// the next commit writes only what changes.
    pub fn load_into(&mut self, loaded: Loaded, tmp: &mut TmpFs) -> Result<(), FsErr> {
        let err = FsErr::Load;
        tmp.set_clock_at_least(loaded.clock);
        let mut inos: Vec<Ino> = Vec::with_capacity(loaded.nodes.len());
        for n in &loaded.nodes {
            let parent = if n.parent == u32::MAX {
                if let Ok(old) = tmp.lookup_child(Ino::ROOT, &n.name, &mut ()) {
                    remove_tree(tmp, Ino::ROOT, &n.name, old).map_err(err)?;
                }
                Ino::ROOT
            } else {
                *inos
                    .get(n.parent as usize)
                    .ok_or(FsErr::Load(Errno::Inval))?
            };
            let ino = match &n.rec {
                Rec::Dir => tmp
                    .create(parent, &n.name, FileKind::Directory)
                    .map_err(err)?,
                Rec::Symlink(t) => tmp.symlink(parent, &n.name, t).map_err(err)?,
                Rec::File { len, pages } => {
                    let ino = tmp
                        .create(parent, &n.name, FileKind::Regular)
                        .map_err(err)?;
                    let data = pages
                        .iter()
                        .map(|p| p.and_then(|p| loaded.data.get(&p.block).cloned()))
                        .collect();
                    let ids = tmp.load_file(ino, *len, data).map_err(err)?;
                    for (id, p) in ids.iter().zip(pages) {
                        if let (Some(id), Some(p)) = (id, p) {
                            self.pages.insert(*id, *p);
                        }
                    }
                    ino
                }
            };
            inos.push(ino);
        }
        self.last = Some(tmp.clone());
        Ok(())
    }

    fn allocate(&mut self, taken: &BTreeSet<u64>) -> Result<u64, FsErr> {
        let blocks = self.sup.blocks;
        let span = blocks - SLOTS;
        for _ in 0..span {
            let b = self.hand;
            self.hand = if self.hand + 1 >= blocks {
                SLOTS
            } else {
                self.hand + 1
            };
            if !self.current.contains(&b) && !self.previous.contains(&b) && !taken.contains(&b) {
                return Ok(b);
            }
        }
        Err(FsErr::NoSpace)
    }

    fn put(&mut self, data: &[u8; BLOCK], taken: &mut BTreeSet<u64>) -> Result<Ptr, FsErr> {
        let block = self.allocate(taken)?;
        self.dev.write(block, data).map_err(FsErr::Io)?;
        taken.insert(block);
        Ok(Ptr {
            block,
            crc: crc32c(data),
        })
    }

    /// Commit the tmpfs root's entries named `tops` (the persisted
    /// domains) as the next generation. Returns its number once it is
    /// durable.
    pub fn commit(&mut self, tmp: &TmpFs, tops: &[&str]) -> Result<u64, FsErr> {
        let mut taken: BTreeSet<u64> = BTreeSet::new();
        let mut nodes: Vec<Node> = Vec::new();
        let mut pages: BTreeMap<usize, Ptr> = BTreeMap::new();
        let mut index_of: BTreeMap<Ino, u32> = BTreeMap::new();
        let mut failure: Option<FsErr> = None;
        for top in tops {
            let Ok(top_ino) = tmp.lookup_child(Ino::ROOT, top, &mut ()) else {
                continue;
            };
            let walked = tmp.export(top_ino, |e| {
                if failure.is_some() {
                    return;
                }
                let parent = match e.parent {
                    None => u32::MAX,
                    Some(p) => index_of.get(&p).copied().unwrap_or(u32::MAX),
                };
                let rec = match e.body {
                    ExportedBody::Dir => Rec::Dir,
                    ExportedBody::Symlink(t) => Rec::Symlink(String::from(t)),
                    ExportedBody::File { len, pages: ps } => {
                        let mut out = Vec::with_capacity(ps.len());
                        for (id, bytes) in ps {
                            if bytes.iter().all(|&b| b == 0) {
                                out.push(None);
                                continue;
                            }
                            let p = match self.pages.get(&id).or_else(|| pages.get(&id)) {
                                Some(p) => *p,
                                None => match self.put(bytes, &mut taken) {
                                    Ok(p) => p,
                                    Err(e) => {
                                        failure = Some(e);
                                        return;
                                    }
                                },
                            };
                            pages.insert(id, p);
                            out.push(Some(p));
                        }
                        Rec::File { len, pages: out }
                    }
                };
                index_of.insert(e.ino, nodes.len() as u32);
                nodes.push(Node {
                    parent,
                    name: String::from(e.name),
                    rec,
                });
            });
            walked.map_err(FsErr::Load)?;
        }
        if let Some(e) = failure {
            return Err(e);
        }
        // Metadata stream and its index chain, written back to front so
        // each index block can point at the next.
        let meta = encode_meta(&nodes);
        let mut meta_ptrs = Vec::new();
        for chunk in meta.chunks(BLOCK) {
            let mut b = Box::new([0u8; BLOCK]);
            put(&mut *b, 0, chunk);
            meta_ptrs.push(self.put(&b, &mut taken)?);
        }
        let mut next: Option<Ptr> = None;
        for group in meta_ptrs.chunks(PER_INDEX).rev() {
            let mut b = Box::new([0u8; BLOCK]);
            if let Some(n) = next {
                put_u64(&mut *b, 0, n.block);
                put_u32(&mut *b, 8, n.crc);
            }
            put_u32(&mut *b, 12, group.len() as u32);
            for (i, p) in group.iter().enumerate() {
                put_u64(&mut *b, 16 + i * 12, p.block);
                put_u32(&mut *b, 24 + i * 12, p.crc);
            }
            next = Some(self.put(&b, &mut taken)?);
        }
        let index = next.ok_or(FsErr::NoSpace)?;
        self.dev.flush().map_err(FsErr::Io)?;
        let sup = Super {
            generation: self.sup.generation + 1,
            blocks: self.sup.blocks,
            clock: tmp.clock(),
            index,
            meta_len: meta.len() as u64,
        };
        let slot = (self.slot + 1) % SLOTS;
        self.dev.write(slot, &sup.encode()).map_err(FsErr::Io)?;
        self.dev.flush().map_err(FsErr::Io)?;
        // Durable: the old current generation becomes the fallback.
        let mut used: BTreeSet<u64> = taken;
        for p in pages.values() {
            used.insert(p.block);
        }
        self.previous = core::mem::replace(&mut self.current, used);
        self.pages = pages;
        self.last = Some(tmp.clone());
        self.sup = sup;
        self.slot = slot;
        Ok(sup.generation)
    }
}

fn remove_tree(t: &mut TmpFs, dir: Ino, name: &str, ino: Ino) -> Result<(), Errno> {
    if t.stat(ino, &mut ())?.kind == FileKind::Directory {
        while let Some((child, cname, _)) = t.readdir(ino, 0, &mut ())? {
            let cname = String::from(cname);
            remove_tree(t, ino, &cname, child)?;
        }
    }
    t.unlink(dir, name)
}

/// A device in memory with a volatile write cache (tests and xtask).
#[derive(Debug, Clone)]
pub struct MemDevice {
    /// What survives a crash.
    pub durable: Vec<Box<[u8; BLOCK]>>,
    /// Writes not yet flushed, in order.
    pub cache: Vec<(u64, Box<[u8; BLOCK]>)>,
    /// Writes accepted so far (tests: crash after the n-th).
    pub writes: u64,
    /// Fail every write after this many (a power cut).
    pub cut_after: Option<u64>,
}

impl MemDevice {
    /// A zeroed device of `blocks` blocks.
    pub fn new(blocks: u64) -> Self {
        Self {
            durable: (0..blocks).map(|_| Box::new([0u8; BLOCK])).collect(),
            cache: Vec::new(),
            writes: 0,
            cut_after: None,
        }
    }

    /// The device after a power cut: the durable blocks, plus the unflushed
    /// writes `keep` says reached the disk anyway (in any order).
    pub fn after_crash(&self, keep: &mut dyn FnMut(usize) -> bool) -> MemDevice {
        let mut d = MemDevice {
            durable: self.durable.clone(),
            cache: Vec::new(),
            writes: 0,
            cut_after: None,
        };
        for (i, (b, data)) in self.cache.iter().enumerate() {
            if keep(i)
                && let Some(slot) = d.durable.get_mut(*b as usize)
            {
                *slot = data.clone();
            }
        }
        d
    }
}

impl Device for MemDevice {
    fn blocks(&self) -> u64 {
        self.durable.len() as u64
    }
    fn read(&mut self, b: u64, buf: &mut [u8; BLOCK]) -> Result<(), Errno> {
        let src = self
            .cache
            .iter()
            .rev()
            .find(|(x, _)| *x == b)
            .map(|(_, d)| d)
            .or_else(|| self.durable.get(b as usize))
            .ok_or(Errno::Inval)?;
        buf.copy_from_slice(&**src);
        Ok(())
    }
    fn write(&mut self, b: u64, buf: &[u8; BLOCK]) -> Result<(), Errno> {
        if b >= self.blocks() {
            return Err(Errno::Inval);
        }
        if self.cut_after.is_some_and(|n| self.writes >= n) {
            return Err(Errno::NoSpace);
        }
        self.writes += 1;
        self.cache.push((b, Box::new(*buf)));
        Ok(())
    }
    fn flush(&mut self) -> Result<(), Errno> {
        if self.cut_after.is_some_and(|n| self.writes >= n) {
            return Err(Errno::NoSpace);
        }
        for (b, d) in self.cache.drain(..) {
            if let Some(slot) = self.durable.get_mut(b as usize) {
                *slot = d;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
