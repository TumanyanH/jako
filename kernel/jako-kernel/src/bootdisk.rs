// SPDX-License-Identifier: GPL-2.0-only
//! The boot disk (M12, ADR-0048).
//!
//! A disk with a GPT whose partitions include an EFI system partition is
//! the boot disk: its ESP (FAT32, through `jako_disk`) holds Limine and the
//! OS generations, and its JakoFS partition (if any) is `/cfg` and `/data`.
//! The kernel knows which generation it is from its command line (`gen=N`,
//! which `limine.conf` puts there).
//!
//! The ESP is written only through [`with_esp`]; every request is at most
//! one page and, for a single sector, a single-sector write.

use crate::arch::mm::dma::DmaBuf;
use crate::arch::sync::IrqSpinLock;
use alloc::string::String;
use alloc::vec::Vec;
use jako_disk::{Blocks, Error, SECTOR, boot, fat, gpt};

/// Sectors `start..start + len` of virtio disk `disk`, as a device.
#[derive(Debug)]
pub struct Sectors {
    disk: usize,
    start: u64,
    len: u64,
    page: DmaBuf,
}

impl Sectors {
    /// The window, or `None` without memory for its buffer.
    pub fn new(disk: usize, start: u64, len: u64) -> Option<Sectors> {
        Some(Sectors {
            disk,
            start,
            len,
            page: DmaBuf::new(1)?,
        })
    }

    /// The whole of disk `disk`.
    pub fn whole(disk: usize) -> Option<Sectors> {
        let bytes = crate::blk::capacity(disk)?;
        Sectors::new(disk, 0, bytes / SECTOR as u64)
    }

    fn io(&mut self, write: bool, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
        if !buf.len().is_multiple_of(SECTOR) || lba + (buf.len() / SECTOR) as u64 > self.len {
            return Err(Error::Invalid);
        }
        for (i, chunk) in buf.chunks_mut(4096).enumerate() {
            let off = (self.start + lba) * SECTOR as u64 + i as u64 * 4096;
            if write && !self.page.write(0, chunk) {
                return Err(Error::Io);
            }
            crate::blk::sectors(self.disk, write, off, &self.page, chunk.len() as u64)
                .map_err(|_| Error::Io)?;
            if !write && !self.page.read(0, chunk) {
                return Err(Error::Io);
            }
        }
        Ok(())
    }
}

impl Blocks for Sectors {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.io(false, lba, buf)
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), Error> {
        let mut copy = buf.to_vec();
        self.io(true, lba, &mut copy)
    }
    fn sectors(&self) -> u64 {
        self.len
    }
}

/// What a boot disk has.
#[derive(Debug, Clone)]
pub struct Layout {
    /// The EFI system partition.
    pub esp: gpt::Partition,
    /// The JakoFS partition, if there is one.
    pub data: Option<gpt::Partition>,
}

/// The boot disk layout of disk `disk`, if it is one (a GPT with an ESP).
pub fn probe(disk: usize) -> Option<Layout> {
    let mut dev = Sectors::whole(disk)?;
    let parts = gpt::read(&mut dev).ok()?;
    Some(Layout {
        esp: gpt::find(&parts, gpt::ESP)?.clone(),
        data: gpt::find(&parts, gpt::JAKOFS).cloned(),
    })
}

/// The boot disk, once attached.
struct Boot {
    disk: usize,
    esp: gpt::Partition,
}

static BOOT: IrqSpinLock<Option<Boot>> = IrqSpinLock::new(None);

/// Use disk `disk`'s ESP as the boot partition. Returns a line for the
/// boot log.
pub fn attach(disk: usize, layout: &Layout) -> Result<String, Error> {
    *BOOT.lock() = Some(Boot {
        disk,
        esp: layout.esp.clone(),
    });
    let (default, slots) = generations()?;
    let gens: Vec<String> = slots
        .iter()
        .flatten()
        .map(|s| alloc::format!("{}", s.generation))
        .collect();
    Ok(alloc::format!(
        "generation {} running; generations [{}], slot {default} is the default",
        current().map_or(String::from("?"), |g| alloc::format!("{g}")),
        gens.join(", ")
    ))
}

/// The boot disk, if one is attached.
pub fn disk() -> Option<usize> {
    BOOT.lock().as_ref().map(|b| b.disk)
}

/// Whether a boot disk is attached.
pub fn attached() -> bool {
    BOOT.lock().is_some()
}

/// Run `f` on the mounted ESP. The lock is not held during the I/O (the
/// partition is copied out first); callers are the boot path and the
/// upgrader, one at a time.
pub fn with_esp<R>(
    f: impl FnOnce(&mut fat::Fat<'_, Sectors>) -> Result<R, Error>,
) -> Result<R, Error> {
    let (disk, start, len) = {
        let b = BOOT.lock();
        let b = b.as_ref().ok_or(Error::NotFound)?;
        (b.disk, b.esp.first, b.esp.sectors())
    };
    let mut dev = Sectors::new(disk, start, len).ok_or(Error::Io)?;
    let mut fs = fat::Fat::mount(&mut dev)?;
    f(&mut fs)
}

/// The generation this kernel is (`gen=N` on its command line).
pub fn current() -> Option<u32> {
    boot::gen_of(crate::arch::boot::cmdline())
}

/// The boot configuration: the default slot and the slots.
pub fn generations() -> Result<(usize, [Option<boot::Slot>; boot::SLOTS]), Error> {
    with_esp(|fs| {
        let conf = fs.read_file(boot::CONF)?;
        boot::parse(&conf).ok_or(Error::Corrupt)
    })
}
