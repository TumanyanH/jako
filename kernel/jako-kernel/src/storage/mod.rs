// SPDX-License-Identifier: GPL-2.0-only
//! AHCI (SATA) and NVMe disks (M13a, ADR-0038).
//!
//! Each controller's disks become [`Drive`]s, numbered after the virtio
//! disks in [`crate::blk`]'s disk order, so everything above the block
//! layer (the boot disk, the data disk, the document disk, bundles) finds
//! them by what is on them, whatever the bus.
//!
//! **Polled, for now.** A request is issued and its completion polled
//! with the drive's lock held, with a 5 s deadline; a request on these
//! disks takes tens of microseconds to a few milliseconds. Interrupt-driven
//! completion (MSI/MSI-X) is listed as not done in ADR-0051.

pub mod ahci;
pub mod nvme;

use crate::arch::mm::dma::DmaBuf;
use crate::arch::sync::IrqSpinLock;
use crate::blk::BlkError;
use alloc::boxed::Box;
use alloc::vec::Vec;

/// Bytes per sector the block layer addresses.
pub const SECTOR: u64 = 512;
/// How long a request may take.
pub const DEADLINE_NS: u64 = 5_000_000_000;

/// One disk.
pub trait Drive: Send {
    /// `"ahci"` or `"nvme"`.
    fn kind(&self) -> &'static str;
    /// Capacity in bytes.
    fn bytes(&self) -> u64;
    /// Read (or write) `pages` at byte offset `off` (sector-aligned); at
    /// most `limit` bytes in all (a single-sector write when `limit` is
    /// 512).
    fn transfer(
        &mut self,
        write: bool,
        off: u64,
        pages: &[&DmaBuf],
        limit: u64,
    ) -> Result<(), BlkError>;
    /// Make completed writes durable.
    fn flush(&mut self) -> Result<(), BlkError>;
}

static DRIVES: IrqSpinLock<Vec<Box<dyn Drive>>> = IrqSpinLock::new(Vec::new());

/// Find every AHCI and NVMe disk. Returns `(kind, bytes)` per disk, in
/// order; problems are logged, not fatal.
pub fn init() -> Vec<(&'static str, u64)> {
    let mut found: Vec<Box<dyn Drive>> = Vec::new();
    for dev in crate::arch::pci::scan() {
        match dev.class() {
            0x01_06_01 => match ahci::probe(&dev) {
                Ok(disks) => found.extend(disks),
                Err(e) => println!("jako: ahci {:?}: {e:?}", dev.addr),
            },
            0x01_08_02 => match nvme::probe(&dev) {
                Ok(d) => found.push(d),
                Err(e) => println!("jako: nvme {:?}: {e:?}", dev.addr),
            },
            _ => {}
        }
    }
    let info = found.iter().map(|d| (d.kind(), d.bytes())).collect();
    DRIVES.lock().extend(found);
    info
}

/// How many disks.
pub fn count() -> usize {
    DRIVES.lock().len()
}

/// Capacity of disk `i`.
pub fn bytes(i: usize) -> Option<u64> {
    DRIVES.lock().get(i).map(|d| d.bytes())
}

/// [`Drive::transfer`] on disk `i`.
pub fn transfer(
    i: usize,
    write: bool,
    off: u64,
    pages: &[&DmaBuf],
    limit: u64,
) -> Result<(), BlkError> {
    DRIVES
        .lock()
        .get_mut(i)
        .ok_or(BlkError::NoDevice)?
        .transfer(write, off, pages, limit)
}

/// [`Drive::flush`] on disk `i`.
pub fn flush(i: usize) -> Result<(), BlkError> {
    DRIVES.lock().get_mut(i).ok_or(BlkError::NoDevice)?.flush()
}

/// Spin until `done()` or the deadline; `Io(0xFF)` on a timeout.
pub(crate) fn wait(mut done: impl FnMut() -> Result<bool, BlkError>) -> Result<(), BlkError> {
    let until = crate::arch::timer::now_ns() + DEADLINE_NS;
    loop {
        if done()? {
            return Ok(());
        }
        if crate::arch::timer::now_ns() > until {
            return Err(BlkError::Io(0xFF));
        }
        core::hint::spin_loop();
    }
}

/// The bytes a request moves: every page, capped at `limit`.
pub(crate) fn request_bytes(pages: &[&DmaBuf], limit: u64) -> u64 {
    (pages.len() as u64 * 4096).min(limit)
}
