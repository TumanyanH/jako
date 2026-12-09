// SPDX-License-Identifier: GPL-2.0-only
//! Update bundles (M12, ADR-0048).
//!
//! An update arrives as a bundle: a plain ustar archive, written raw to a
//! disk (a USB stick, or a virtio disk under QEMU), so that any tool can
//! make or inspect one. Its entries, in this order:
//!
//! | Entry | What |
//! |---|---|
//! | [`MARK`] | One sector of text: what this is, and (tests only) the step at which to cut the power |
//! | `manifest` | [`crate::boot::Manifest`] in text form |
//! | `kernel` | The new generation's kernel |
//! | `initramfs.tar` | Its initramfs |
//!
//! The marker is first, so a disk is recognised from its first sector,
//! and its one-sector body sits at a fixed place (sector 1), so a test can
//! rewrite the cut point in place between boots.

use crate::{Blocks, Error, SECTOR};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The first entry's name.
pub const MARK: &str = "jako-bundle";
/// The manifest entry.
pub const MANIFEST: &str = "manifest";
/// The kernel entry.
pub const KERNEL: &str = "kernel";
/// The initramfs entry.
pub const INITRAMFS: &str = "initramfs.tar";
/// Where the marker's body is (bytes from the start of the bundle).
pub const MARK_BODY: u64 = SECTOR as u64;

/// An entry: where its bytes are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its name.
    pub name: String,
    /// Its first byte, from the start of the bundle (sector-aligned).
    pub offset: u64,
    /// Its size in bytes.
    pub size: u64,
}

/// The ustar header of a regular file `name` of `size` bytes.
pub fn header(name: &str, size: u64) -> Result<[u8; SECTOR], Error> {
    if name.is_empty() || name.len() > 99 || size >= 1 << 33 {
        return Err(Error::Invalid);
    }
    let mut h = [0u8; SECTOR];
    h[..name.len()].copy_from_slice(name.as_bytes());
    let field = |h: &mut [u8; SECTOR], at: usize, text: &str| {
        h[at..at + text.len()].copy_from_slice(text.as_bytes());
    };
    field(&mut h, 100, "0000644");
    field(&mut h, 108, "0000000");
    field(&mut h, 116, "0000000");
    field(&mut h, 124, &format!("{size:011o}"));
    field(&mut h, 136, "00000000000");
    h[156] = b'0';
    field(&mut h, 257, "ustar");
    field(&mut h, 263, "00");
    // The checksum is computed with its own field as spaces.
    h[148..156].fill(b' ');
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    field(&mut h, 148, &format!("{sum:06o}\0 "));
    Ok(h)
}

/// The name and size in a ustar header (`None` if it isn't one, or it is
/// the end of the archive).
pub fn parse_header(h: &[u8]) -> Option<(String, u64)> {
    if h.len() < SECTOR || h.get(257..262)? != b"ustar" {
        return None;
    }
    let stored = octal(h.get(148..156)?)?;
    let sum: u64 = h
        .iter()
        .take(SECTOR)
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u64::from(b)
            }
        })
        .sum();
    if sum != stored {
        return None;
    }
    let name = h.get(..100)?;
    let end = name.iter().position(|&b| b == 0).unwrap_or(100);
    let name = core::str::from_utf8(name.get(..end)?).ok()?;
    Some((String::from(name), octal(h.get(124..136)?)?))
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = core::str::from_utf8(field).ok()?;
    let text = text.trim_matches(|c: char| c == '\0' || c == ' ');
    u64::from_str_radix(text, 8).ok()
}

/// Bytes `size` takes in the archive (padded to a sector).
pub fn padded(size: u64) -> u64 {
    size.div_ceil(SECTOR as u64) * SECTOR as u64
}

/// The marker's body: a sector of text.
pub fn mark(cut: u32) -> [u8; SECTOR] {
    let text = format!("Jako update bundle (M12)\ncut = {cut}\n");
    let mut s = [b'\n'; SECTOR];
    s[..text.len()].copy_from_slice(text.as_bytes());
    s
}

/// The power-cut step a marker's body asks for (0: none).
pub fn cut_of(body: &[u8]) -> u32 {
    core::str::from_utf8(body)
        .ok()
        .and_then(|t| {
            t.lines()
                .find_map(|l| l.strip_prefix("cut")?.trim().strip_prefix('='))
        })
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0)
}

/// Whether `first` (the first sector of a disk) starts a bundle.
pub fn is_bundle(first: &[u8]) -> bool {
    parse_header(first).is_some_and(|(name, size)| name == MARK && size == SECTOR as u64)
}

/// The entries of the bundle on `dev`.
pub fn index(dev: &mut (impl Blocks + ?Sized)) -> Result<Vec<Entry>, Error> {
    let mut out = Vec::new();
    let mut lba = 0u64;
    let mut h = [0u8; SECTOR];
    loop {
        if lba >= dev.sectors() {
            break;
        }
        dev.read(lba, &mut h)?;
        let Some((name, size)) = parse_header(&h) else {
            break;
        };
        if out.is_empty() && (name != MARK || size != SECTOR as u64) {
            return Err(Error::Corrupt);
        }
        let offset = (lba + 1) * SECTOR as u64;
        lba += 1 + padded(size) / SECTOR as u64;
        if lba > dev.sectors() {
            return Err(Error::Corrupt);
        }
        out.push(Entry { name, offset, size });
    }
    if out.is_empty() {
        return Err(Error::NotFound);
    }
    Ok(out)
}

/// The entry named `name`.
pub fn find<'a>(entries: &'a [Entry], name: &str) -> Option<&'a Entry> {
    entries.iter().find(|e| e.name == name)
}
