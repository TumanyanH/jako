// SPDX-License-Identifier: GPL-2.0-only
//! The document disk: a read-only ustar image on virtio-blk, mounted at
//! `/docs`, read through a page cache (ADR-0031).
//!
//! # Mount
//! [`mount`] walks the archive's headers over the device (`jako_fs::tar::scan`)
//! and builds an extent-backed `jako_fs::Fs`: names, sizes, and where each
//! body lies. Metadata stays in memory; file bodies are read on demand.
//!
//! # Page cache
//! File pages (4 KiB of a file's body) live in one shared cache. A real
//! read that misses:
//! 1. takes the page from the reader's own domain's speculative tier, if a
//!    level-A branch prefetched it (`spec::take_page`). The frame is
//!    promoted out of the speculative pool into the cache, not copied;
//! 2. otherwise reads a cluster from the device: the missing page and the
//!    following uncached pages of the file, up to [`blk::MAX_PAGES`], in one
//!    request.
//!
//! [`drop_cache`] empties the cache, for a cold start per session.
//!
//! # Versions
//! The disk is read-only, so every page has version 1 for read-set
//! validation (`spec::DiskVersions`).

use crate::arch::mm::dma::DmaBuf;
use crate::arch::sync::IrqSpinLock;
use crate::blk;
use crate::proc;
use crate::spec;
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use jako_abi::Errno;
use jako_fs::{Fs, Ino};

/// Page size of the cache.
pub const PAGE: u64 = 4096;
/// Most entries accepted from the archive.
const MAX_ENTRIES: usize = 100_000;
/// Pages read per window while scanning headers.
const SCAN_WINDOW: usize = 16;
/// Cache capacity in pages (1 GiB).
const CACHE_PAGES: usize = 262_144;

static FS: IrqSpinLock<Option<&'static Fs<'static>>> = IrqSpinLock::new(None);
static CACHE: IrqSpinLock<Cache> = IrqSpinLock::new(Cache::new());

/// Cache counters. Page counts are of pages that real reads asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Pages real reads asked for.
    pub requested: u64,
    /// Of those, found in the shared cache.
    pub hits: u64,
    /// Of those, taken from the reader's speculative tier (level A).
    pub from_spec: u64,
    /// Of those, read from the device by the real read.
    pub from_disk: u64,
    /// Device requests made by real reads.
    pub disk_requests: u64,
    /// Nanoseconds real reads spent waiting for the device.
    pub disk_wait_ns: u64,
    /// Pages in the cache now.
    pub cached: u64,
}

struct Cache {
    pages: BTreeMap<(u64, u64), DmaBuf>,
    order: VecDeque<(u64, u64)>,
    stats: CacheStats,
}

impl Cache {
    const fn new() -> Self {
        Self {
            pages: BTreeMap::new(),
            order: VecDeque::new(),
            stats: CacheStats {
                requested: 0,
                hits: 0,
                from_spec: 0,
                from_disk: 0,
                disk_requests: 0,
                disk_wait_ns: 0,
                cached: 0,
            },
        }
    }

    fn insert(&mut self, key: (u64, u64), page: DmaBuf) {
        if self.pages.contains_key(&key) {
            return; // another reader got there first; `page` is freed
        }
        while self.pages.len() >= CACHE_PAGES {
            match self.order.pop_front() {
                Some(old) => {
                    self.pages.remove(&old);
                }
                None => break,
            }
        }
        if self.order.try_reserve(1).is_ok() {
            self.order.push_back(key);
            self.pages.insert(key, page);
        }
        self.stats.cached = self.pages.len() as u64;
    }
}

/// Why the disk could not be mounted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MountError {
    /// No block device.
    NoDevice,
    /// Reading the device failed.
    Read(blk::BlkError),
    /// The image is not a valid archive.
    Bad(alloc::string::String),
}

/// The disk the document image is on.
static DISK: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

/// Mount the image on disk `disk`. Uses polled reads, so it works before
/// the scheduler runs. Returns the number of inodes.
pub fn mount(disk: usize) -> Result<usize, MountError> {
    if !blk::present(disk) {
        return Err(MountError::NoDevice);
    }
    DISK.store(disk, core::sync::atomic::Ordering::Relaxed);
    let mut window: Vec<DmaBuf> = Vec::new();
    for _ in 0..SCAN_WINDOW {
        window.push(DmaBuf::new(1).ok_or(MountError::Read(blk::BlkError::NoMemory))?);
    }
    let mut window_at: Option<u64> = None;
    let span = SCAN_WINDOW as u64 * PAGE;
    let read = |off: u64, buf: &mut [u8]| -> Result<(), blk::BlkError> {
        let base = off - off % span;
        if window_at != Some(base) {
            let refs: Vec<&DmaBuf> = window.iter().collect();
            blk::read_polled(disk, base, &refs)?;
            window_at = Some(base);
        }
        let in_win = (off - base) as usize;
        let page = window
            .get(in_win / PAGE as usize)
            .ok_or(blk::BlkError::Range)?;
        if page.read(in_win % PAGE as usize, buf) {
            Ok(())
        } else {
            Err(blk::BlkError::Range)
        }
    };
    let entries = jako_fs::tar::scan(read, MAX_ENTRIES).map_err(|e| match e {
        jako_fs::tar::ScanError::Read(e) => MountError::Read(e),
        other => MountError::Bad(alloc::format!("{other:?}")),
    })?;
    let fs = Fs::from_extents(&entries).map_err(|e| MountError::Bad(alloc::format!("{e:?}")))?;
    let n = fs.len();
    *FS.lock() = Some(Box::leak(Box::new(fs)));
    Ok(n)
}

/// The mounted index, if any.
pub fn get() -> Option<&'static Fs<'static>> {
    *FS.lock()
}

/// Empty the page cache (a cold start for the next session).
pub fn drop_cache() {
    // Free outside the lock: dropping frames takes the frame lock.
    let old = {
        let mut c = CACHE.lock();
        c.order.clear();
        c.stats.cached = 0;
        core::mem::take(&mut c.pages)
    };
    drop(old);
}

/// Counters.
pub fn stats() -> CacheStats {
    CACHE.lock().stats
}

/// Reset the counters (between sessions).
pub fn reset_stats() {
    let mut c = CACHE.lock();
    let cached = c.stats.cached;
    c.stats = CacheStats {
        cached,
        ..CacheStats::default()
    };
}

/// Whether page `page` of file `ino` is in the shared cache.
pub fn cached(ino: Ino, page: u64) -> bool {
    CACHE.lock().pages.contains_key(&(ino.0, page))
}

/// The pages of `ino`, and the device offset of its body.
pub fn layout(ino: Ino) -> Result<(u64, u64, u64), Errno> {
    let fs = get().ok_or(Errno::NoEnt)?;
    let (off, size) = fs.extent(ino)?;
    Ok((off, size, size.div_ceil(PAGE)))
}

/// Read pages `first..first + bufs.len()` of `ino` from the device into
/// `bufs` (blocking). For the speculative worker and for misses.
pub fn read_from_disk(ino: Ino, first: u64, bufs: &[&DmaBuf]) -> Result<(), Errno> {
    let (off, _, pages) = layout(ino)?;
    if first + bufs.len() as u64 > pages {
        return Err(Errno::Inval);
    }
    blk::read(
        DISK.load(core::sync::atomic::Ordering::Relaxed),
        off + first * PAGE,
        bufs,
    )
    .map_err(|_| Errno::Fault)
}

/// Copy file bytes from `offset` into `buf` (a real read by the current
/// process). Returns the count, 0 at the end.
pub fn read(ino: Ino, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
    let (_, size, pages) = layout(ino)?;
    if offset >= size || buf.is_empty() {
        return Ok(0);
    }
    let n = (size - offset).min(buf.len() as u64) as usize;
    let domain = proc::with_current(|p| p.domain);
    let mut done = 0usize;
    while done < n {
        let pos = offset + done as u64;
        let page = pos / PAGE;
        let in_page = (pos % PAGE) as usize;
        let take = (PAGE as usize - in_page).min(n - done);
        let out = buf.get_mut(done..done + take).ok_or(Errno::Inval)?;
        let hit = {
            let mut c = CACHE.lock();
            c.stats.requested += 1;
            let hit = c
                .pages
                .get(&(ino.0, page))
                .is_some_and(|p| p.read(in_page, out));
            if hit {
                c.stats.hits += 1;
            }
            hit
        };
        if !hit {
            fill(ino, page, pages, domain)?;
            let c = CACHE.lock();
            if !c
                .pages
                .get(&(ino.0, page))
                .is_some_and(|p| p.read(in_page, out))
            {
                return Err(Errno::Fault);
            }
        }
        done += take;
    }
    Ok(n)
}

/// Bring page `page` of `ino` into the cache: from the speculative tier,
/// or with a cluster read from the device.
fn fill(ino: Ino, page: u64, pages: u64, domain: Option<u32>) -> Result<(), Errno> {
    if let Some(d) = domain
        && let Some(buf) = spec::take_page(d, ino, page)
    {
        let mut c = CACHE.lock();
        c.stats.from_spec += 1;
        c.insert((ino.0, page), buf);
        return Ok(());
    }
    // The missing page and the uncached pages after it, in one request.
    let mut count = 1u64;
    while count < blk::MAX_PAGES as u64
        && page + count < pages
        && !cached(ino, page + count)
        && !domain.is_some_and(|d| spec::has_page(d, ino, page + count))
    {
        count += 1;
    }
    let mut bufs: Vec<DmaBuf> = Vec::new();
    bufs.try_reserve_exact(count as usize)
        .map_err(|_| Errno::NoMem)?;
    for _ in 0..count {
        bufs.push(DmaBuf::new(1).ok_or(Errno::NoMem)?);
    }
    let refs: Vec<&DmaBuf> = bufs.iter().collect();
    let t0 = crate::arch::timer::now_ns();
    read_from_disk(ino, page, &refs)?;
    let waited = crate::arch::timer::now_ns() - t0;
    let mut c = CACHE.lock();
    c.stats.from_disk += 1;
    c.stats.disk_requests += 1;
    c.stats.disk_wait_ns += waited;
    for (i, b) in bufs.into_iter().enumerate() {
        c.insert((ino.0, page + i as u64), b);
    }
    Ok(())
}
