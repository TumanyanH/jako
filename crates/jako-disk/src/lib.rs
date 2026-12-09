// SPDX-License-Identifier: GPL-2.0-only
//! Disk layouts Jako reads and writes (M12, ADR-0048).
//!
//! Jako boots from a GPT disk whose EFI system partition (FAT32) holds
//! Limine and the OS generations, next to a JakoFS partition for `/cfg`
//! and `/data`. The same code builds that disk on the host (`cargo xtask
//! disk`) and updates it from the kernel during an upgrade, so the two can
//! never disagree about the format.
//!
//! - [`Blocks`]: a device of 512-byte sectors; [`Part`] is a window of one.
//! - [`gpt`]: building and reading GUID partition tables.
//! - [`boot`]: the boot partition's layout: generations and a
//!   `limine.conf` whose every change is a single-sector write.
//! - [`bundle`]: update bundles (a ustar archive on a disk).
//! - [`fat`]: FAT32: formatting, long file names, reading, writing,
//!   directories, and rewriting a file's bytes in place
//!   ([`fat::Fat::overwrite`]), which an upgrade uses to switch the boot
//!   default with a single-sector write.
//!
//! It is a clean-room implementation of the UEFI specification (GPT) and
//! Microsoft's FAT32 specification.
#![no_std]

extern crate alloc;

pub mod boot;
pub mod bundle;
pub mod fat;
pub mod gpt;
pub mod install;

/// Bytes in a sector.
pub const SECTOR: usize = 512;

/// Why a disk operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The device failed.
    Io,
    /// The structure on disk is not valid (bad signature or checksum).
    Corrupt,
    /// No such file or directory.
    NotFound,
    /// The name exists already.
    Exists,
    /// Not a directory (a path component), or a directory where a file
    /// was expected.
    NotDir,
    /// A directory where a file was expected.
    IsDir,
    /// The directory is not empty.
    NotEmpty,
    /// No free space.
    Full,
    /// A name FAT can't hold, or an argument out of range.
    Invalid,
}

/// A device of 512-byte sectors.
pub trait Blocks {
    /// Read `buf.len() / 512` sectors from `lba`.
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error>;
    /// Write `buf.len() / 512` sectors at `lba`.
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), Error>;
    /// How many sectors there are.
    fn sectors(&self) -> u64;
}

/// Sectors `start .. start + len` of a device, as a device.
pub struct Part<'a, B: Blocks + ?Sized> {
    dev: &'a mut B,
    start: u64,
    len: u64,
}

impl<B: Blocks + ?Sized> core::fmt::Debug for Part<'_, B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Part({}+{})", self.start, self.len)
    }
}

impl<'a, B: Blocks + ?Sized> Part<'a, B> {
    /// The window; `Invalid` if it doesn't fit the device.
    pub fn new(dev: &'a mut B, start: u64, len: u64) -> Result<Self, Error> {
        if start.checked_add(len).is_none_or(|end| end > dev.sectors()) {
            return Err(Error::Invalid);
        }
        Ok(Part { dev, start, len })
    }

    fn check(&self, lba: u64, bytes: usize) -> Result<(), Error> {
        let n = (bytes / SECTOR) as u64;
        if !bytes.is_multiple_of(SECTOR) || lba.checked_add(n).is_none_or(|e| e > self.len) {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

impl<B: Blocks + ?Sized> Blocks for Part<'_, B> {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
        self.check(lba, buf.len())?;
        self.dev.read(self.start + lba, buf)
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), Error> {
        self.check(lba, buf.len())?;
        self.dev.write(self.start + lba, buf)
    }
    fn sectors(&self) -> u64 {
        self.len
    }
}

/// A device in memory (tests, and xtask building an image).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Memory(pub alloc::vec::Vec<u8>);

impl Memory {
    /// `sectors` zeroed sectors.
    pub fn new(sectors: u64) -> Memory {
        Memory(alloc::vec![0; sectors as usize * SECTOR])
    }
}

impl Blocks for Memory {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), Error> {
        let at = lba as usize * SECTOR;
        let src = self.0.get(at..at + buf.len()).ok_or(Error::Io)?;
        buf.copy_from_slice(src);
        Ok(())
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> Result<(), Error> {
        let at = lba as usize * SECTOR;
        let dst = self.0.get_mut(at..at + buf.len()).ok_or(Error::Io)?;
        dst.copy_from_slice(buf);
        Ok(())
    }
    fn sectors(&self) -> u64 {
        (self.0.len() / SECTOR) as u64
    }
}

/// CRC-32 (IEEE 802.3), as GPT uses it.
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
        }
    }
    !c
}

fn le16(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2)
        .and_then(|x| x.try_into().ok())
        .map_or(0, u16::from_le_bytes)
}

fn le32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4)
        .and_then(|x| x.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

fn le64(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8)
        .and_then(|x| x.try_into().ok())
        .map_or(0, u64::from_le_bytes)
}

fn put(b: &mut [u8], at: usize, v: &[u8]) {
    if let Some(d) = b.get_mut(at..at + v.len()) {
        d.copy_from_slice(v);
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests;
