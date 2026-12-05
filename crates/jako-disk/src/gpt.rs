// SPDX-License-Identifier: GPL-2.0-only
//! GUID partition tables (UEFI specification, chapter 5).
//!
//! [`write`] lays out a protective MBR, the primary header and entry
//! array at LBA 1-33, and the backup copies at the end of the disk.
//! [`read`] checks the primary header's and entries' CRCs, and falls back
//! to the backup header if the primary is damaged.

use crate::{Blocks, Error, SECTOR, crc32, le32, le64, put};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// A GUID in its on-disk byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Guid(pub [u8; 16]);

impl Guid {
    /// From its usual text form's fields (`data1-data2-data3-data4`), as
    /// the specification writes GUIDs.
    pub const fn new(d1: u32, d2: u16, d3: u16, d4: [u8; 8]) -> Guid {
        let a = d1.to_le_bytes();
        let b = d2.to_le_bytes();
        let c = d3.to_le_bytes();
        Guid([
            a[0], a[1], a[2], a[3], b[0], b[1], c[0], c[1], d4[0], d4[1], d4[2], d4[3], d4[4],
            d4[5], d4[6], d4[7],
        ])
    }

    /// Whether it is all zeros (an unused entry).
    pub fn is_zero(&self) -> bool {
        self.0 == [0; 16]
    }
}

/// The EFI system partition.
pub const ESP: Guid = Guid::new(
    0xC12A_7328,
    0xF81F,
    0x11D2,
    [0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9, 0x3B],
);

/// A BIOS boot partition (where Limine's BIOS stage 2 goes on GPT).
pub const BIOS_BOOT: Guid = Guid::new(
    0x2168_6148,
    0x6449,
    0x6E6F,
    [0x74, 0x4E, 0x65, 0x65, 0x64, 0x45, 0x46, 0x49],
);

/// Jako's JakoFS partition (`/cfg` and `/data`), a type of its own.
pub const JAKOFS: Guid = Guid::new(
    0x4A41_4B4F,
    0x4653,
    0x4A44,
    [0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x4D, 0x31],
);

/// One partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    /// Its type.
    pub kind: Guid,
    /// Its own id.
    pub id: Guid,
    /// First sector.
    pub first: u64,
    /// Last sector (inclusive).
    pub last: u64,
    /// Its name.
    pub name: String,
}

impl Partition {
    /// Sectors in it.
    pub fn sectors(&self) -> u64 {
        self.last + 1 - self.first
    }
}

const ENTRIES: usize = 128;
const ENTRY_SIZE: usize = 128;
/// Sectors the entry array takes.
const ARRAY_SECTORS: u64 = (ENTRIES * ENTRY_SIZE / SECTOR) as u64;
/// The first sector a partition may use.
pub const FIRST_USABLE: u64 = 2 + ARRAY_SECTORS;

fn entries_bytes(parts: &[Partition]) -> Vec<u8> {
    let mut b = vec![0u8; ENTRIES * ENTRY_SIZE];
    for (i, p) in parts.iter().enumerate().take(ENTRIES) {
        let at = i * ENTRY_SIZE;
        put(&mut b, at, &p.kind.0);
        put(&mut b, at + 16, &p.id.0);
        put(&mut b, at + 32, &p.first.to_le_bytes());
        put(&mut b, at + 40, &p.last.to_le_bytes());
        for (j, u) in p.name.encode_utf16().take(36).enumerate() {
            put(&mut b, at + 56 + j * 2, &u.to_le_bytes());
        }
    }
    b
}

fn header(
    disk: Guid,
    me: u64,
    other: u64,
    last_usable: u64,
    array: u64,
    array_crc: u32,
) -> Vec<u8> {
    let mut h = vec![0u8; SECTOR];
    put(&mut h, 0, b"EFI PART");
    put(&mut h, 8, &0x0001_0000u32.to_le_bytes());
    put(&mut h, 12, &92u32.to_le_bytes());
    put(&mut h, 24, &me.to_le_bytes());
    put(&mut h, 32, &other.to_le_bytes());
    put(&mut h, 40, &FIRST_USABLE.to_le_bytes());
    put(&mut h, 48, &last_usable.to_le_bytes());
    put(&mut h, 56, &disk.0);
    put(&mut h, 72, &array.to_le_bytes());
    put(&mut h, 80, &(ENTRIES as u32).to_le_bytes());
    put(&mut h, 84, &(ENTRY_SIZE as u32).to_le_bytes());
    put(&mut h, 88, &array_crc.to_le_bytes());
    let crc = crc32(h.get(..92).unwrap_or(&[]));
    put(&mut h, 16, &crc.to_le_bytes());
    h
}

/// The last sector a partition may use on a disk of `sectors`.
pub fn last_usable(sectors: u64) -> u64 {
    sectors - 2 - ARRAY_SECTORS
}

/// Write a partition table for `parts` (which must lie between
/// [`FIRST_USABLE`] and [`last_usable`] and not overlap).
pub fn write(
    dev: &mut (impl Blocks + ?Sized),
    disk: Guid,
    parts: &[Partition],
) -> Result<(), Error> {
    let n = dev.sectors();
    if n < 2 * FIRST_USABLE + 1 || parts.len() > ENTRIES {
        return Err(Error::Invalid);
    }
    let last = last_usable(n);
    let mut sorted: Vec<&Partition> = parts.iter().collect();
    sorted.sort_by_key(|p| p.first);
    let mut next = FIRST_USABLE;
    for p in &sorted {
        if p.first < next || p.last < p.first || p.last > last {
            return Err(Error::Invalid);
        }
        next = p.last + 1;
    }
    // The protective MBR: one partition of type 0xEE over the disk.
    let mut mbr = vec![0u8; SECTOR];
    let span = u32::try_from(n - 1).unwrap_or(u32::MAX);
    put(
        &mut mbr,
        446,
        &[0x00, 0x00, 0x02, 0x00, 0xEE, 0xFF, 0xFF, 0xFF],
    );
    put(&mut mbr, 454, &1u32.to_le_bytes());
    put(&mut mbr, 458, &span.to_le_bytes());
    put(&mut mbr, 510, &[0x55, 0xAA]);
    dev.write(0, &mbr)?;
    let array = entries_bytes(parts);
    let crc = crc32(&array);
    let backup_array = n - 1 - ARRAY_SECTORS;
    dev.write(2, &array)?;
    dev.write(backup_array, &array)?;
    dev.write(1, &header(disk, 1, n - 1, last, 2, crc))?;
    dev.write(n - 1, &header(disk, n - 1, 1, last, backup_array, crc))?;
    Ok(())
}

fn read_at(dev: &mut (impl Blocks + ?Sized), lba: u64) -> Result<Vec<Partition>, Error> {
    let mut h = vec![0u8; SECTOR];
    dev.read(lba, &mut h)?;
    if h.get(..8) != Some(b"EFI PART".as_slice()) {
        return Err(Error::Corrupt);
    }
    let size = le32(&h, 12) as usize;
    if !(92..=SECTOR).contains(&size) {
        return Err(Error::Corrupt);
    }
    let mut copy = h.get(..size).ok_or(Error::Corrupt)?.to_vec();
    put(&mut copy, 16, &[0; 4]);
    if crc32(&copy) != le32(&h, 16) {
        return Err(Error::Corrupt);
    }
    let array = le64(&h, 72);
    let count = le32(&h, 80) as usize;
    let esize = le32(&h, 84) as usize;
    if count > 1024 || !(128..=1024).contains(&esize) {
        return Err(Error::Corrupt);
    }
    let bytes = (count * esize).div_ceil(SECTOR) * SECTOR;
    let mut a = vec![0u8; bytes];
    dev.read(array, &mut a)?;
    if crc32(a.get(..count * esize).unwrap_or(&[])) != le32(&h, 88) {
        return Err(Error::Corrupt);
    }
    let mut out = Vec::new();
    for i in 0..count {
        let e = a.get(i * esize..(i + 1) * esize).ok_or(Error::Corrupt)?;
        let mut kind = Guid::default();
        kind.0.copy_from_slice(e.get(..16).ok_or(Error::Corrupt)?);
        if kind.is_zero() {
            continue;
        }
        let mut id = Guid::default();
        id.0.copy_from_slice(e.get(16..32).ok_or(Error::Corrupt)?);
        let units: Vec<u16> = (0..36)
            .map(|j| crate::le16(e, 56 + j * 2))
            .take_while(|&u| u != 0)
            .collect();
        out.push(Partition {
            kind,
            id,
            first: le64(e, 32),
            last: le64(e, 40),
            name: String::from_utf16_lossy(&units),
        });
    }
    Ok(out)
}

/// The partitions, from the primary table or, if it is damaged, the
/// backup.
pub fn read(dev: &mut (impl Blocks + ?Sized)) -> Result<Vec<Partition>, Error> {
    let last = dev.sectors().checked_sub(1).ok_or(Error::Corrupt)?;
    read_at(dev, 1).or_else(|_| read_at(dev, last))
}

/// The first partition of type `kind`.
pub fn find(parts: &[Partition], kind: Guid) -> Option<&Partition> {
    parts.iter().find(|p| p.kind == kind)
}
