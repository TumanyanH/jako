// SPDX-License-Identifier: GPL-2.0-only
//! The data disk (M11a, ADR-0042): `/cfg` and `/data` persisted with
//! JakoFS (`jako_fs::jakofs`) on a virtio-blk disk.
//!
//! At boot, a disk whose first block is a JakoFS superblock is mounted: its
//! `cfg/` and `data/` replace the fresh ones in the tmpfs. A blank disk is
//! formatted first, but only when the command line says `data_disk=format`
//! (never on a disk that holds anything).
//!
//! The tmpfs stays the working copy. A **commit** takes a copy-on-write
//! snapshot of it (instant, under the tmpfs lock) and writes that to the
//! disk without holding any lock, so processes keep running meanwhile.
//! Commits happen on `sync`, `fsync`, `fdatasync` and `syncfs`, and from a
//! flusher thread every [`FLUSH_MS`] while anything changed.

use crate::arch;
use crate::arch::mm::dma::DmaBuf;
use crate::arch::sync::IrqSpinLock;
use crate::proc;
use crate::vfs;
use alloc::format;
use alloc::string::String;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use jako_abi::Errno;
use jako_fs::jakofs::{self, BLOCK, Device, FsErr, JakoFs};

/// The persisted top-level directories of the tmpfs.
pub const PERSISTED: &[&str] = &["cfg", "data"];
/// The flusher commits this often while something changed.
pub const FLUSH_MS: u64 = 2000;

/// A virtio-blk disk as a JakoFS device. Polled before the scheduler runs,
/// blocking after.
/// Where a JakoFS lives: a whole disk (M11), or a partition of the boot
/// disk (M12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// The virtio disk.
    pub disk: usize,
    /// Its first byte on the disk.
    pub base: u64,
    /// Its size in bytes.
    pub bytes: u64,
}

impl Region {
    /// All of disk `disk`.
    pub fn whole(disk: usize) -> Option<Region> {
        Some(Region {
            disk,
            base: 0,
            bytes: crate::blk::capacity(disk)?,
        })
    }
}

#[derive(Debug)]
pub struct Disk {
    region: Region,
    blocks: u64,
    buf: DmaBuf,
}

impl Disk {
    fn new(region: Region) -> Result<Disk, Errno> {
        Ok(Disk {
            region,
            blocks: region.bytes / BLOCK as u64,
            buf: DmaBuf::new(1).ok_or(Errno::NoMem)?,
        })
    }

    /// Before interrupts run (mounting at boot), I/O spins on the device;
    /// after, it blocks until the device's interrupt.
    fn polled() -> bool {
        !arch::cpu::interrupts_enabled()
    }
}

impl Device for Disk {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn read(&mut self, b: u64, out: &mut [u8; BLOCK]) -> Result<(), Errno> {
        let off = self.region.base + b * BLOCK as u64;
        let r = if Self::polled() {
            crate::blk::read_polled(self.region.disk, off, &[&self.buf])
        } else {
            crate::blk::read(self.region.disk, off, &[&self.buf])
        };
        r.map_err(|_| Errno::Fault)?;
        if self.buf.read(0, out) {
            Ok(())
        } else {
            Err(Errno::Fault)
        }
    }

    fn write(&mut self, b: u64, data: &[u8; BLOCK]) -> Result<(), Errno> {
        if !self.buf.write(0, data) {
            return Err(Errno::Fault);
        }
        let off = self.region.base + b * BLOCK as u64;
        let r = if Self::polled() {
            crate::blk::write_polled(self.region.disk, off, &[&self.buf])
        } else {
            crate::blk::write(self.region.disk, off, &[&self.buf])
        };
        r.map_err(|_| Errno::Fault)
    }

    fn flush(&mut self) -> Result<(), Errno> {
        let r = if Self::polled() {
            crate::blk::flush_polled(self.region.disk)
        } else {
            crate::blk::flush(self.region.disk)
        };
        r.map_err(|_| Errno::Fault)
    }
}

/// The mounted filesystem; `None` while a commit has it out.
static FS: IrqSpinLock<Option<JakoFs<Disk>>> = IrqSpinLock::new(None);
/// A data disk is attached.
static ATTACHED: AtomicBool = AtomicBool::new(false);
/// The disk it is on, plus one (0: none).
static DISK: AtomicU64 = AtomicU64::new(0);

/// The disk the data file system is on.
pub fn disk() -> Option<usize> {
    (DISK.load(Ordering::Relaxed) as usize).checked_sub(1)
}
/// The tmpfs clock at the last commit.
static COMMITTED_CLOCK: AtomicU64 = AtomicU64::new(0);
/// Commits so far.
static COMMITS: AtomicU64 = AtomicU64::new(0);

fn first_block(region: Region) -> Option<[u8; BLOCK]> {
    let mut d = Disk::new(region).ok()?;
    let mut b = [0u8; BLOCK];
    d.read(0, &mut b).ok()?;
    Some(b)
}

/// Whether `region` starts with a JakoFS superblock.
pub fn is_jakofs(region: Region) -> bool {
    first_block(region).is_some_and(|b| b.starts_with(jakofs::MAGIC))
}

/// Whether `region`'s first block is all zeros.
pub fn is_blank(region: Region) -> bool {
    first_block(region).is_some_and(|b| b.iter().all(|&x| x == 0))
}

/// `data_disk=format` is on the command line (the test kernel always
/// formats a blank disk: xtask gives it a fresh one).
pub fn format_requested() -> bool {
    // The live installer leaves blank disks alone: they are its targets.
    if crate::install::live() {
        return false;
    }
    cfg!(feature = "test-boot")
        || arch::boot::cmdline()
            .split_whitespace()
            .take_while(|w| *w != "--")
            .any(|w| w == "data_disk=format")
}

/// Mount `region` (formatting it first unless it holds a JakoFS) and load
/// `/cfg` and `/data` from it.
pub fn attach(region: Region) -> Result<String, FsErr> {
    let mut dev = Disk::new(region).map_err(FsErr::Io)?;
    let mut formatted = false;
    if !is_jakofs(region) {
        jakofs::format(&mut dev)?;
        formatted = true;
    }
    let (mut fs, loaded) = jakofs::mount(dev)?;
    let generation = loaded.generation;
    vfs::with_tmp(|t| fs.load_into(loaded, t).map_err(|_| Errno::Inval)).map_err(FsErr::Load)?;
    vfs::after_data_load().map_err(FsErr::Load)?;
    COMMITTED_CLOCK.store(
        vfs::with_tmp(|t| Ok(t.clock())).unwrap_or(0),
        Ordering::Relaxed,
    );
    let used = fs.used_blocks();
    *FS.lock() = Some(fs);
    DISK.store(region.disk as u64 + 1, Ordering::Relaxed);
    ATTACHED.store(true, Ordering::Relaxed);
    Ok(format!(
        "{}generation {generation}, {used} blocks in use",
        if formatted { "formatted; " } else { "" }
    ))
}

/// Whether a data disk is attached.
pub fn attached() -> bool {
    ATTACHED.load(Ordering::Relaxed)
}

/// Commits so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn commits() -> u64 {
    COMMITS.load(Ordering::Relaxed)
}

/// Commit `/cfg` and `/data` if anything changed since the last commit.
/// Returns the new generation, or `None` if there was nothing to do (or no
/// disk). Blocks while another commit runs.
pub fn commit() -> Result<Option<u64>, FsErr> {
    if !attached() {
        return Ok(None);
    }
    // Take the filesystem out; wait if a commit already has it.
    let mut fs = loop {
        if let Some(fs) = arch::cpu::without_interrupts(|| FS.lock().take()) {
            break fs;
        }
        proc::sleep_ticks(1);
    };
    let snap = vfs::snapshot_tmp();
    let result = match snap {
        Some(snap) if snap.clock() != COMMITTED_CLOCK.load(Ordering::Relaxed) => {
            let clock = snap.clock();
            let r = fs.commit(&snap, PERSISTED);
            if r.is_ok() {
                COMMITTED_CLOCK.store(clock, Ordering::Relaxed);
                COMMITS.fetch_add(1, Ordering::Relaxed);
            }
            r.map(Some)
        }
        _ => Ok(None),
    };
    arch::cpu::without_interrupts(|| *FS.lock() = Some(fs));
    result
}

/// Mount the disk afresh and compare its `/cfg` and `/data` with the live
/// tmpfs (tests: is what is on disk what we have?). Commits first.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn disk_matches_live() -> Result<bool, FsErr> {
    commit()?;
    let fs = loop {
        if let Some(fs) = arch::cpu::without_interrupts(|| FS.lock().take()) {
            break fs;
        }
        proc::sleep_ticks(1);
    };
    let dev = fs.into_device();
    let disk = dev.region;
    let r = (|| {
        let (mut fresh, loaded) = jakofs::mount(Disk::new(disk).map_err(FsErr::Io)?)?;
        let mut t = jako_fs::tmpfs::TmpFs::new(jako_fs::tmpfs::Limits {
            max_bytes: 64 << 20,
            max_inodes: 16384,
        });
        fresh.load_into(loaded, &mut t)?;
        let live = vfs::snapshot_tmp().ok_or(FsErr::Load(Errno::NoEnt))?;
        Ok(persisted_digest(&t) == persisted_digest(&live))
    })();
    // Put a mounted filesystem back (the old one gave up its device).
    let (again, loaded) = jakofs::mount(Disk::new(disk).map_err(FsErr::Io)?)?;
    let mut again = again;
    // The live tmpfs already holds this generation; only record its pages.
    let mut scratch = jako_fs::tmpfs::TmpFs::new(jako_fs::tmpfs::Limits {
        max_bytes: 64 << 20,
        max_inodes: 16384,
    });
    again.load_into(loaded, &mut scratch)?;
    arch::cpu::without_interrupts(|| *FS.lock() = Some(again));
    r
}

/// A digest of the persisted directories of `t`.
fn persisted_digest(t: &jako_fs::tmpfs::TmpFs) -> u64 {
    let mut c = t.clone();
    let mut names = alloc::vec::Vec::new();
    let mut i = 0;
    while let Ok(Some((_, name, _))) = c.readdir(jako_fs::Ino::ROOT, i, &mut ()) {
        if !PERSISTED.contains(&name) {
            names.push(String::from(name));
        }
        i += 1;
    }
    for n in names {
        let _ = remove_tree(&mut c, jako_fs::Ino::ROOT, &n);
    }
    c.content_digest()
}

fn remove_tree(t: &mut jako_fs::tmpfs::TmpFs, dir: jako_fs::Ino, name: &str) -> Result<(), Errno> {
    let ino = t.lookup_child(dir, name, &mut ())?;
    if t.stat(ino, &mut ())?.kind == jako_abi::FileKind::Directory {
        while let Some((_, c, _)) = t.readdir(ino, 0, &mut ())? {
            let c = String::from(c);
            remove_tree(t, ino, &c)?;
        }
    }
    t.unlink(dir, name)
}

fn flusher() -> ! {
    loop {
        proc::sleep_ticks(FLUSH_MS);
        if let Err(e) = commit() {
            println!("jako: data disk: commit failed: {e:?}");
        }
    }
}

/// The scheduler runs: start the flusher (if a data disk is attached).
#[cfg_attr(feature = "test-boot", allow(dead_code))]
pub fn start() {
    if attached()
        && let Ok(t) = proc::spawn_blocked_kernel_thread(flusher)
    {
        proc::wake(t);
    }
}
