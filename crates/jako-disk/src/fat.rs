// SPDX-License-Identifier: GPL-2.0-only
//! FAT32 (Microsoft's FAT specification): what the EFI system partition
//! uses, and what Limine and every UEFI firmware read.
//!
//! - [`format`] makes an empty file system (512-byte sectors, two FATs,
//!   FSInfo, a backup boot sector).
//! - [`Fat`] reads and writes it: paths are `/`-separated, matched without
//!   regard to case; names that aren't 8.3 get long-name entries (with a
//!   generated `~N` short name), so Limine finds `limine-bios.sys`.
//! - Every FAT change is written to both FATs at once.
//! - [`Fat::overwrite`] rewrites bytes inside a file without touching its
//!   clusters, size or directory entry: one sector written is one sector
//!   changed, the way an upgrade switches the boot default atomically.

use crate::{Blocks, Error, SECTOR, le16, le32, put};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

const RESERVED: u32 = 32;
const FATS: u32 = 2;
const ROOT: u32 = 2;
const EOC: u32 = 0x0FFF_FFFF;
const MASK: u32 = 0x0FFF_FFFF;
const ATTR_DIR: u8 = 0x10;
const ATTR_LABEL: u8 = 0x08;
const ATTR_LFN: u8 = 0x0F;
const ATTR_ARCHIVE: u8 = 0x20;
const FREE_SLOT: u8 = 0xE5;
/// 2026-01-01, the date every entry gets (FAT dates are local and
/// meaningless here; a fixed one keeps images reproducible).
const DATE: u16 = ((2026 - 1980) << 9) | (1 << 5) | 1;

/// Sectors per cluster for a volume of `sectors`.
fn cluster_sectors(sectors: u64) -> u32 {
    let mib = sectors * SECTOR as u64 / (1024 * 1024);
    match mib {
        0..=260 => 1,
        261..=8192 => 8,
        8193..=16384 => 16,
        16385..=32768 => 32,
        _ => 64,
    }
}

/// Make an empty FAT32 file system on `dev`. `hidden` is the partition's
/// first sector on its disk (recorded in the boot sector). FAT32 needs at
/// least 65,525 clusters: about 33 MiB with 512-byte clusters.
pub fn format(
    dev: &mut (impl Blocks + ?Sized),
    label: &str,
    id: u32,
    hidden: u32,
) -> Result<(), Error> {
    let total = u32::try_from(dev.sectors()).map_err(|_| Error::Invalid)?;
    let spc = cluster_sectors(u64::from(total));
    let tmp1 = total.checked_sub(RESERVED).ok_or(Error::Invalid)?;
    let tmp2 = (256 * spc + FATS) / 2;
    let fat_size = tmp1.div_ceil(tmp2);
    let clusters = (total - RESERVED - FATS * fat_size) / spc;
    if clusters < 65_525 {
        return Err(Error::Invalid);
    }
    let mut boot = vec![0u8; SECTOR];
    put(&mut boot, 0, &[0xEB, 0x58, 0x90]);
    put(&mut boot, 3, b"JAKO    ");
    put(&mut boot, 11, &(SECTOR as u16).to_le_bytes());
    boot[13] = spc as u8;
    put(&mut boot, 14, &(RESERVED as u16).to_le_bytes());
    boot[16] = FATS as u8;
    boot[21] = 0xF8;
    put(&mut boot, 24, &32u16.to_le_bytes());
    put(&mut boot, 26, &64u16.to_le_bytes());
    put(&mut boot, 28, &hidden.to_le_bytes());
    put(&mut boot, 32, &total.to_le_bytes());
    put(&mut boot, 36, &fat_size.to_le_bytes());
    put(&mut boot, 44, &ROOT.to_le_bytes());
    put(&mut boot, 48, &1u16.to_le_bytes());
    put(&mut boot, 50, &6u16.to_le_bytes());
    boot[64] = 0x80;
    boot[66] = 0x29;
    put(&mut boot, 67, &id.to_le_bytes());
    put(&mut boot, 71, &label_bytes(label));
    put(&mut boot, 82, b"FAT32   ");
    put(&mut boot, 510, &[0x55, 0xAA]);
    let mut info = vec![0u8; SECTOR];
    put(&mut info, 0, &0x4161_5252u32.to_le_bytes());
    put(&mut info, 484, &0x6141_7272u32.to_le_bytes());
    // Free count and next free: "unknown" (the spec allows it; they are
    // hints this code doesn't keep up to date).
    put(&mut info, 488, &u32::MAX.to_le_bytes());
    put(&mut info, 492, &u32::MAX.to_le_bytes());
    put(&mut info, 508, &0xAA55_0000u32.to_le_bytes());
    // Clear the reserved area, the FATs and the root cluster.
    let zero = vec![0u8; SECTOR * 64];
    let clear_to = u64::from(RESERVED + FATS * fat_size + spc);
    let mut at = 0u64;
    while at < clear_to {
        let n = (clear_to - at).min(64);
        dev.write(at, zero.get(..n as usize * SECTOR).unwrap_or(&[]))?;
        at += n;
    }
    for base in [0u64, 6] {
        dev.write(base, &boot)?;
        dev.write(base + 1, &info)?;
    }
    let mut first = vec![0u8; SECTOR];
    put(&mut first, 0, &0x0FFF_FFF8u32.to_le_bytes());
    put(&mut first, 4, &EOC.to_le_bytes());
    put(&mut first, 8, &EOC.to_le_bytes());
    for f in 0..FATS {
        dev.write(u64::from(RESERVED + f * fat_size), &first)?;
    }
    // The volume label, as the root's first entry.
    let mut root = vec![0u8; SECTOR];
    put(&mut root, 0, &label_bytes(label));
    root[11] = ATTR_LABEL;
    put(&mut root, 24, &DATE.to_le_bytes());
    dev.write(u64::from(RESERVED + FATS * fat_size), &root)?;
    Ok(())
}

fn label_bytes(label: &str) -> [u8; 11] {
    let mut l = [b' '; 11];
    for (d, c) in l.iter_mut().zip(label.bytes()) {
        *d = c.to_ascii_uppercase();
    }
    l
}

/// Fills a buffer with a file's bytes from an offset (streaming writes).
pub type Fill<'a> = dyn FnMut(u64, &mut [u8]) -> Result<(), Error> + 'a;

/// A directory entry, as [`Fat::list`] reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Its name (the long name if it has one).
    pub name: String,
    /// A directory.
    pub dir: bool,
    /// Size in bytes (0 for directories).
    pub size: u32,
    /// First cluster (0 for an empty file).
    pub cluster: u32,
    /// Where its short entry is: (directory cluster, entry index there).
    slot: (u32, usize),
    /// How many long-name entries come before it.
    lfn: usize,
}

/// A mounted FAT32 file system.
pub struct Fat<'a, B: Blocks + ?Sized> {
    dev: &'a mut B,
    spc: u32,
    fat_start: u32,
    fat_size: u32,
    data_start: u32,
    clusters: u32,
    root: u32,
    next_free: u32,
    /// One FAT sector, cached: (sector in the FAT, bytes, changed).
    /// Changes reach both FATs when another sector is needed and at the
    /// end of every public operation.
    cache: Option<(u64, Vec<u8>, bool)>,
}

/// The checksum a long name stores of its short name.
fn short_sum(short: &[u8]) -> u8 {
    short
        .iter()
        .take(11)
        .fold(0u8, |s, &c| s.rotate_right(1).wrapping_add(c))
}

/// Whether `c` may appear in a short name.
fn short_char_ok(c: u8) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit() || b"$%'-_@~`!(){}^#&".contains(&c)
}

/// `name` as an 8.3 name, if it is one exactly (upper case).
fn exact_short(name: &str) -> Option<[u8; 11]> {
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => (b, e),
        None => (name, ""),
    };
    if base.is_empty() || base.len() > 8 || ext.len() > 3 {
        return None;
    }
    if !base.bytes().chain(ext.bytes()).all(short_char_ok) {
        return None;
    }
    let mut s = [b' '; 11];
    put(&mut s, 0, base.as_bytes());
    put(&mut s, 8, ext.as_bytes());
    Some(s)
}

/// The short name an entry shows as (`NAME.EXT`).
fn short_text(s: &[u8]) -> String {
    let base: String = s.iter().take(8).map(|&c| char::from(c)).collect();
    let ext: String = s.iter().skip(8).take(3).map(|&c| char::from(c)).collect();
    let (base, ext) = (base.trim_end(), ext.trim_end());
    if ext.is_empty() {
        String::from(base)
    } else {
        alloc::format!("{base}.{ext}")
    }
}

fn name_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name != "."
        && name != ".."
        && !name
            .chars()
            .any(|c| (c as u32) < 0x20 || "\"*/:<>?\\|".contains(c))
}

impl<B: Blocks + ?Sized> core::fmt::Debug for Fat<'_, B> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Fat({} clusters of {} sectors)", self.clusters, self.spc)
    }
}

impl<'a, B: Blocks + ?Sized> Fat<'a, B> {
    /// Mount the file system on `dev`.
    pub fn mount(dev: &'a mut B) -> Result<Self, Error> {
        let mut b = vec![0u8; SECTOR];
        dev.read(0, &mut b)?;
        if b.get(510..512) != Some([0x55, 0xAA].as_slice()) || le16(&b, 11) as usize != SECTOR {
            return Err(Error::Corrupt);
        }
        let spc = u32::from(*b.get(13).ok_or(Error::Corrupt)?);
        let reserved = u32::from(le16(&b, 14));
        let fats = u32::from(*b.get(16).ok_or(Error::Corrupt)?);
        let fat_size = le32(&b, 36);
        let total = le32(&b, 32);
        if spc == 0 || !spc.is_power_of_two() || fats == 0 || fat_size == 0 || le16(&b, 22) != 0 {
            return Err(Error::Corrupt);
        }
        let data_start = reserved + fats * fat_size;
        let clusters = total.saturating_sub(data_start) / spc;
        if clusters < 65_525 || u64::from(total) > dev.sectors() {
            return Err(Error::Corrupt);
        }
        Ok(Fat {
            dev,
            spc,
            fat_start: reserved,
            fat_size,
            data_start,
            clusters,
            root: le32(&b, 44),
            next_free: 3,
            cache: None,
        })
    }

    fn cluster_bytes(&self) -> usize {
        self.spc as usize * SECTOR
    }

    fn lba(&self, cluster: u32) -> u64 {
        u64::from(self.data_start) + u64::from(cluster - 2) * u64::from(self.spc)
    }

    fn valid(&self, c: u32) -> bool {
        (2..self.clusters + 2).contains(&c)
    }

    /// Write the cached FAT sector to both FATs if it changed.
    fn flush_fat(&mut self) -> Result<(), Error> {
        if let Some((sector, bytes, true)) = &self.cache {
            for f in 0..FATS {
                self.dev.write(
                    u64::from(self.fat_start + f * self.fat_size) + sector,
                    bytes,
                )?;
            }
        }
        if let Some(c) = &mut self.cache {
            c.2 = false;
        }
        Ok(())
    }

    /// The cached FAT sector `sector`, loaded if needed.
    fn fat_sector(&mut self, sector: u64) -> Result<&mut (u64, Vec<u8>, bool), Error> {
        if self.cache.as_ref().is_none_or(|c| c.0 != sector) {
            self.flush_fat()?;
            let mut b = vec![0u8; SECTOR];
            self.dev.read(u64::from(self.fat_start) + sector, &mut b)?;
            self.cache = Some((sector, b, false));
        }
        self.cache.as_mut().ok_or(Error::Io)
    }

    fn fat_get(&mut self, c: u32) -> Result<u32, Error> {
        let off = c as usize * 4;
        let s = self.fat_sector((off / SECTOR) as u64)?;
        Ok(le32(&s.1, off % SECTOR) & MASK)
    }

    fn fat_set(&mut self, c: u32, v: u32) -> Result<(), Error> {
        let off = c as usize * 4;
        let s = self.fat_sector((off / SECTOR) as u64)?;
        let keep = le32(&s.1, off % SECTOR) & !MASK;
        put(&mut s.1, off % SECTOR, &(keep | (v & MASK)).to_le_bytes());
        s.2 = true;
        Ok(())
    }

    /// Finish an operation: the FAT reaches the disk.
    fn done<R>(&mut self, r: Result<R, Error>) -> Result<R, Error> {
        let f = self.flush_fat();
        let r = r?;
        f?;
        Ok(r)
    }

    /// The clusters of the chain starting at `first`.
    fn chain(&mut self, first: u32) -> Result<Vec<u32>, Error> {
        let mut out = Vec::new();
        let mut c = first;
        while self.valid(c) {
            if out.len() as u32 > self.clusters {
                return Err(Error::Corrupt);
            }
            out.push(c);
            c = self.fat_get(c)?;
        }
        Ok(out)
    }

    fn free_chain(&mut self, first: u32) -> Result<(), Error> {
        for c in self.chain(first)? {
            self.fat_set(c, 0)?;
            self.next_free = self.next_free.min(c);
        }
        Ok(())
    }

    /// A free cluster, marked as the end of a chain and zeroed.
    fn alloc(&mut self) -> Result<u32, Error> {
        let c = self.alloc_raw()?;
        let zero = vec![0u8; self.cluster_bytes()];
        let lba = self.lba(c);
        self.dev.write(lba, &zero)?;
        Ok(c)
    }

    /// A free cluster, marked as the end of a chain (its old contents
    /// left: the caller writes all of it).
    fn alloc_raw(&mut self) -> Result<u32, Error> {
        let end = self.clusters + 2;
        let start = self.next_free.clamp(2, end - 1);
        let mut c = start;
        loop {
            if self.fat_get(c)? == 0 {
                self.fat_set(c, EOC)?;
                self.next_free = c + 1;
                return Ok(c);
            }
            c = if c + 1 >= end { 2 } else { c + 1 };
            if c == start {
                return Err(Error::Full);
            }
        }
    }

    /// Allocate a chain for `size` bytes, each cluster's bytes from
    /// `fill(offset, cluster buffer)`; 0 for no data.
    fn write_chain_with(&mut self, size: u64, fill: &mut Fill<'_>) -> Result<u32, Error> {
        let cb = self.cluster_bytes();
        let mut first = 0;
        let mut prev = 0;
        let mut at = 0u64;
        while at < size {
            let c = match self.alloc_raw() {
                Ok(c) => c,
                Err(e) => {
                    if first != 0 {
                        self.free_chain(first)?;
                    }
                    return Err(e);
                }
            };
            if prev == 0 {
                first = c;
            } else {
                self.fat_set(prev, c)?;
            }
            prev = c;
            let mut buf = vec![0u8; cb];
            let n = (size - at).min(cb as u64) as usize;
            fill(at, buf.get_mut(..n).unwrap_or(&mut []))?;
            let lba = self.lba(c);
            self.dev.write(lba, &buf)?;
            at += cb as u64;
        }
        Ok(first)
    }

    fn read_cluster(&mut self, c: u32) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0u8; self.cluster_bytes()];
        let lba = self.lba(c);
        self.dev.read(lba, &mut buf)?;
        Ok(buf)
    }

    /// Every entry of the directory at cluster `dir` (`.` and `..` and
    /// the label left out).
    fn entries(&mut self, dir: u32) -> Result<Vec<Entry>, Error> {
        let mut out = Vec::new();
        // Long-name pieces seen since the last short entry: (checksum,
        // 13 UTF-16 units).
        let mut long: Vec<(u8, [u16; 13])> = Vec::new();
        for c in self.chain(dir)? {
            let buf = self.read_cluster(c)?;
            for (i, e) in buf.chunks(32).enumerate() {
                let first = *e.first().unwrap_or(&0);
                if first == 0 {
                    return Ok(out);
                }
                let attr = *e.get(11).unwrap_or(&0);
                if first == FREE_SLOT {
                    long.clear();
                    continue;
                }
                if attr == ATTR_LFN {
                    let mut units = [0u16; 13];
                    for (k, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                        .into_iter()
                        .enumerate()
                    {
                        if let Some(u) = units.get_mut(k) {
                            *u = le16(e, at);
                        }
                    }
                    long.push((*e.get(13).unwrap_or(&0), units));
                    continue;
                }
                if attr & ATTR_LABEL != 0 || first == b'.' {
                    long.clear();
                    continue;
                }
                let short = e.get(..11).unwrap_or(&[]);
                let sum = short_sum(short);
                // A long name belongs to this entry only if every piece
                // carries its checksum (else it is a leftover: ignore it).
                let name = if !long.is_empty() && long.iter().all(|(s, _)| *s == sum) {
                    // Long-name pieces come last-first.
                    let mut units = Vec::new();
                    for (_, u) in long.iter().rev() {
                        units.extend(u.iter().copied().take_while(|&x| x != 0 && x != 0xFFFF));
                    }
                    String::from_utf16_lossy(&units)
                } else {
                    short_text(short)
                };
                let cluster = (u32::from(le16(e, 20)) << 16) | u32::from(le16(e, 26));
                out.push(Entry {
                    name,
                    dir: attr & ATTR_DIR != 0,
                    size: le32(e, 28),
                    cluster,
                    slot: (c, i),
                    lfn: long.len(),
                });
                long.clear();
            }
        }
        Ok(out)
    }

    /// The directory a path's parent is, and the last name.
    fn parent<'p>(&mut self, path: &'p str) -> Result<(u32, &'p str), Error> {
        let path = path.trim_matches('/');
        let (dir, name) = match path.rsplit_once('/') {
            Some((d, n)) => (d, n),
            None => ("", path),
        };
        let mut c = self.root;
        for part in dir.split('/').filter(|p| !p.is_empty()) {
            let e = self.find(c, part)?.ok_or(Error::NotFound)?;
            if !e.dir {
                return Err(Error::NotDir);
            }
            c = if e.cluster == 0 { self.root } else { e.cluster };
        }
        Ok((c, name))
    }

    fn find(&mut self, dir: u32, name: &str) -> Result<Option<Entry>, Error> {
        Ok(self
            .entries(dir)?
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(name)))
    }

    fn lookup(&mut self, path: &str) -> Result<Entry, Error> {
        let (dir, name) = self.parent(path)?;
        self.find(dir, name)?.ok_or(Error::NotFound)
    }

    /// The entries of directory `path` (`""` or `/` is the root).
    pub fn list(&mut self, path: &str) -> Result<Vec<Entry>, Error> {
        let dir = if path.trim_matches('/').is_empty() {
            self.root
        } else {
            let e = self.lookup(path)?;
            if !e.dir {
                return Err(Error::NotDir);
            }
            e.cluster
        };
        self.entries(dir)
    }

    /// The whole of file `path`.
    pub fn read_file(&mut self, path: &str) -> Result<Vec<u8>, Error> {
        let e = self.lookup(path)?;
        if e.dir {
            return Err(Error::IsDir);
        }
        let mut out = Vec::with_capacity(e.size as usize);
        for c in self.chain(e.cluster)? {
            out.extend(self.read_cluster(c)?);
            if out.len() >= e.size as usize {
                break;
            }
        }
        if out.len() < e.size as usize {
            return Err(Error::Corrupt);
        }
        out.truncate(e.size as usize);
        Ok(out)
    }

    /// The short name to store `name` under in directory `dir`.
    fn short_for(&mut self, dir: u32, name: &str) -> Result<([u8; 11], bool), Error> {
        if let Some(s) = exact_short(name) {
            return Ok((s, false));
        }
        let up = name.to_ascii_uppercase();
        let (base, ext) = match up.rsplit_once('.') {
            Some((b, e)) if !b.is_empty() => (b, e),
            _ => (up.as_str(), ""),
        };
        let clean = |s: &str, n: usize| -> Vec<u8> {
            s.bytes().filter(|&c| short_char_ok(c)).take(n).collect()
        };
        let b = clean(base, 6);
        let e = clean(ext, 3);
        let taken: Vec<String> = self
            .entries(dir)?
            .into_iter()
            .map(|x| x.name.to_ascii_uppercase())
            .collect();
        let mut raw: Vec<[u8; 11]> = Vec::new();
        for c in self.chain(dir)? {
            let buf = self.read_cluster(c)?;
            for e in buf.chunks(32) {
                if let Some(s) = e.get(..11) {
                    let mut a = [0u8; 11];
                    a.copy_from_slice(s);
                    raw.push(a);
                }
            }
        }
        for n in 1..1_000_000u32 {
            let tail = alloc::format!("~{n}");
            let keep = 8usize.saturating_sub(tail.len()).min(b.len());
            let mut s = [b' '; 11];
            put(&mut s, 0, b.get(..keep).unwrap_or(&[]));
            put(&mut s, keep, tail.as_bytes());
            put(&mut s, 8, &e);
            if !raw.contains(&s) && !taken.contains(&short_text(&s)) {
                return Ok((s, true));
            }
        }
        Err(Error::Full)
    }

    /// Find `n` free consecutive entries in `dir`, growing it if needed:
    /// (cluster, index) of each.
    fn free_slots(&mut self, dir: u32, n: usize) -> Result<Vec<(u32, usize)>, Error> {
        let per = self.cluster_bytes() / 32;
        let mut run: Vec<(u32, usize)> = Vec::new();
        let chain = self.chain(dir)?;
        for &c in &chain {
            let buf = self.read_cluster(c)?;
            for (i, e) in buf.chunks(32).enumerate() {
                let f = *e.first().unwrap_or(&0);
                if f == 0 || f == FREE_SLOT {
                    run.push((c, i));
                    if run.len() == n {
                        return Ok(run);
                    }
                } else {
                    run.clear();
                }
            }
        }
        // Grow the directory by enough clusters.
        let mut last = *chain.last().ok_or(Error::Corrupt)?;
        while run.len() < n {
            let c = self.alloc()?;
            self.fat_set(last, c)?;
            last = c;
            for i in 0..per {
                run.push((c, i));
                if run.len() == n {
                    break;
                }
            }
        }
        Ok(run)
    }

    fn write_entry(&mut self, (c, i): (u32, usize), e: &[u8; 32]) -> Result<(), Error> {
        let lba = self.lba(c) + (i * 32 / SECTOR) as u64;
        let mut s = vec![0u8; SECTOR];
        self.dev.read(lba, &mut s)?;
        put(&mut s, i * 32 % SECTOR, e);
        self.dev.write(lba, &s)
    }

    fn read_entry(&mut self, (c, i): (u32, usize)) -> Result<[u8; 32], Error> {
        let lba = self.lba(c) + (i * 32 / SECTOR) as u64;
        let mut s = vec![0u8; SECTOR];
        self.dev.read(lba, &mut s)?;
        let mut e = [0u8; 32];
        e.copy_from_slice(
            s.get(i * 32 % SECTOR..i * 32 % SECTOR + 32)
                .ok_or(Error::Corrupt)?,
        );
        Ok(e)
    }

    /// Create entry `name` in `dir` pointing at `cluster`.
    fn create(
        &mut self,
        dir: u32,
        name: &str,
        attr: u8,
        cluster: u32,
        size: u32,
    ) -> Result<(), Error> {
        if !name_ok(name) {
            return Err(Error::Invalid);
        }
        let (short, long) = self.short_for(dir, name)?;
        let units: Vec<u16> = name.encode_utf16().collect();
        let pieces = if long { units.len().div_ceil(13) } else { 0 };
        let slots = self.free_slots(dir, pieces + 1)?;
        let sum = short_sum(&short);
        for (k, &slot) in slots.iter().take(pieces).enumerate() {
            // Stored last piece first.
            let piece = pieces - k;
            let mut e = [0u8; 32];
            e[0] = piece as u8 | if k == 0 { 0x40 } else { 0 };
            e[11] = ATTR_LFN;
            e[13] = sum;
            for (j, at) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .into_iter()
                .enumerate()
            {
                let idx = (piece - 1) * 13 + j;
                let u = match idx.cmp(&units.len()) {
                    core::cmp::Ordering::Less => units.get(idx).copied().unwrap_or(0),
                    core::cmp::Ordering::Equal => 0,
                    core::cmp::Ordering::Greater => 0xFFFF,
                };
                put(&mut e, at, &u.to_le_bytes());
            }
            self.write_entry(slot, &e)?;
        }
        let mut e = [0u8; 32];
        put(&mut e, 0, &short);
        e[11] = attr;
        put(&mut e, 16, &DATE.to_le_bytes());
        put(&mut e, 18, &DATE.to_le_bytes());
        put(&mut e, 20, &((cluster >> 16) as u16).to_le_bytes());
        put(&mut e, 24, &DATE.to_le_bytes());
        put(&mut e, 26, &(cluster as u16).to_le_bytes());
        put(&mut e, 28, &size.to_le_bytes());
        self.write_entry(*slots.last().ok_or(Error::Corrupt)?, &e)
    }

    /// Point existing entry `e` at `cluster` with `size`.
    fn repoint(&mut self, e: &Entry, cluster: u32, size: u32) -> Result<(), Error> {
        let mut raw = self.read_entry(e.slot)?;
        put(&mut raw, 20, &((cluster >> 16) as u16).to_le_bytes());
        put(&mut raw, 26, &(cluster as u16).to_le_bytes());
        put(&mut raw, 28, &size.to_le_bytes());
        put(&mut raw, 22, &0u16.to_le_bytes());
        put(&mut raw, 24, &DATE.to_le_bytes());
        self.write_entry(e.slot, &raw)
    }

    /// Write file `path` whole (created if missing, replaced if not). The
    /// new data goes to new clusters before the entry points at them.
    pub fn write_file(&mut self, path: &str, data: &[u8]) -> Result<(), Error> {
        let r = self.write_file_inner(path, data.len() as u64, &mut |at, buf| {
            let src = data.get(at as usize..).unwrap_or(&[]);
            let n = src.len().min(buf.len());
            put(buf, 0, src.get(..n).unwrap_or(&[]));
            Ok(())
        });
        self.done(r)
    }

    /// [`Fat::write_file`] with the bytes from `fill(offset, buffer)`, a
    /// cluster at a time (for files too big to hold in memory).
    pub fn write_file_with(
        &mut self,
        path: &str,
        size: u64,
        fill: &mut Fill<'_>,
    ) -> Result<(), Error> {
        let r = self.write_file_inner(path, size, fill);
        self.done(r)
    }

    /// Call `f` with each cluster's bytes of file `path`, in order (the
    /// last one cut to the file's size).
    pub fn read_file_with(&mut self, path: &str, f: &mut dyn FnMut(&[u8])) -> Result<u64, Error> {
        let e = self.lookup(path)?;
        if e.dir {
            return Err(Error::IsDir);
        }
        let mut left = u64::from(e.size);
        for c in self.chain(e.cluster)? {
            if left == 0 {
                break;
            }
            let b = self.read_cluster(c)?;
            let n = left.min(b.len() as u64) as usize;
            f(b.get(..n).unwrap_or(&[]));
            left -= n as u64;
        }
        if left != 0 {
            return Err(Error::Corrupt);
        }
        Ok(u64::from(e.size))
    }

    fn write_file_inner(
        &mut self,
        path: &str,
        size: u64,
        fill: &mut Fill<'_>,
    ) -> Result<(), Error> {
        let size32 = u32::try_from(size).map_err(|_| Error::Full)?;
        let (dir, name) = self.parent(path)?;
        let old = self.find(dir, name)?;
        if old.as_ref().is_some_and(|e| e.dir) {
            return Err(Error::IsDir);
        }
        let first = self.write_chain_with(size, fill)?;
        // The chain reaches the FAT before an entry points at it.
        self.flush_fat()?;
        let size = size32;
        match old {
            Some(e) => {
                self.repoint(&e, first, size)?;
                if e.cluster != 0 {
                    self.free_chain(e.cluster)?;
                }
                Ok(())
            }
            None => self.create(dir, name, ATTR_ARCHIVE, first, size),
        }
    }

    /// Rewrite `data` at `offset` inside file `path`, which must already
    /// be that long: its clusters, size and entry stay as they are.
    pub fn overwrite(&mut self, path: &str, offset: u32, data: &[u8]) -> Result<(), Error> {
        let e = self.lookup(path)?;
        if e.dir {
            return Err(Error::IsDir);
        }
        let end = offset
            .checked_add(u32::try_from(data.len()).map_err(|_| Error::Invalid)?)
            .ok_or(Error::Invalid)?;
        if end > e.size {
            return Err(Error::Invalid);
        }
        let cb = self.cluster_bytes();
        let chain = self.chain(e.cluster)?;
        let mut at = offset as usize;
        let mut rest = data;
        while !rest.is_empty() {
            let c = *chain.get(at / cb).ok_or(Error::Corrupt)?;
            let in_c = at % cb;
            let sector = in_c / SECTOR;
            let in_s = in_c % SECTOR;
            let n = (SECTOR - in_s).min(rest.len());
            let lba = self.lba(c) + sector as u64;
            let mut s = vec![0u8; SECTOR];
            self.dev.read(lba, &mut s)?;
            put(&mut s, in_s, rest.get(..n).unwrap_or(&[]));
            self.dev.write(lba, &s)?;
            rest = rest.get(n..).unwrap_or(&[]);
            at += n;
        }
        Ok(())
    }

    /// Make directory `path` (its parent must exist).
    pub fn mkdir(&mut self, path: &str) -> Result<(), Error> {
        let r = self.mkdir_inner(path);
        self.done(r)
    }

    fn mkdir_inner(&mut self, path: &str) -> Result<(), Error> {
        let (dir, name) = self.parent(path)?;
        if self.find(dir, name)?.is_some() {
            return Err(Error::Exists);
        }
        let c = self.alloc()?;
        let mut dot = [0u8; 32];
        put(&mut dot, 0, b".          ");
        dot[11] = ATTR_DIR;
        put(&mut dot, 20, &((c >> 16) as u16).to_le_bytes());
        put(&mut dot, 26, &(c as u16).to_le_bytes());
        put(&mut dot, 24, &DATE.to_le_bytes());
        self.write_entry((c, 0), &dot)?;
        let up = if dir == self.root { 0 } else { dir };
        let mut dotdot = [0u8; 32];
        put(&mut dotdot, 0, b"..         ");
        dotdot[11] = ATTR_DIR;
        put(&mut dotdot, 20, &((up >> 16) as u16).to_le_bytes());
        put(&mut dotdot, 26, &(up as u16).to_le_bytes());
        put(&mut dotdot, 24, &DATE.to_le_bytes());
        self.write_entry((c, 1), &dotdot)?;
        if let Err(e) = self.create(dir, name, ATTR_DIR, c, 0) {
            self.free_chain(c)?;
            return Err(e);
        }
        Ok(())
    }

    /// Make directory `path` and its missing parents.
    pub fn mkdir_all(&mut self, path: &str) -> Result<(), Error> {
        let mut at = String::new();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            at.push('/');
            at.push_str(part);
            match self.mkdir(&at) {
                Ok(()) | Err(Error::Exists) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Remove file `path`, or directory `path` if it is empty.
    pub fn remove(&mut self, path: &str) -> Result<(), Error> {
        let r = self.remove_inner(path);
        self.done(r)
    }

    fn remove_inner(&mut self, path: &str) -> Result<(), Error> {
        let e = self.lookup(path)?;
        if e.dir && !self.entries(e.cluster)?.is_empty() {
            return Err(Error::NotEmpty);
        }
        let per = self.cluster_bytes() / 32;
        let (dc, di) = e.slot;
        // The long-name entries just before it (maybe in the previous
        // cluster of the directory).
        let (parent, _) = self.parent(path)?;
        let chain = self.chain(parent)?;
        let pos = chain.iter().position(|&c| c == dc).ok_or(Error::Corrupt)?;
        for back in 0..=e.lfn {
            let flat = pos * per + di - back;
            let slot = (*chain.get(flat / per).ok_or(Error::Corrupt)?, flat % per);
            let mut raw = self.read_entry(slot)?;
            raw[0] = FREE_SLOT;
            self.write_entry(slot, &raw)?;
        }
        if e.cluster != 0 {
            self.free_chain(e.cluster)?;
        }
        Ok(())
    }

    /// Whether `path` exists.
    pub fn exists(&mut self, path: &str) -> bool {
        self.lookup(path).is_ok()
    }
}
