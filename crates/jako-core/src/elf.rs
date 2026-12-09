// SPDX-License-Identifier: GPL-2.0-only
//! ELF64 executable parsing for loading native user programs.
//!
//! Accepts only static x86_64 executables (`ET_EXEC`). The kernel maps the
//! resulting segments; this module only validates and describes them.
//!
//! # Brands (ADR-0034)
//! A native Jako program carries an ELF note named `Jako` (type 1) in a
//! `PT_NOTE` segment; the user-space linker script emits it. Every other
//! executable is a Linux program and runs under the Linux personality.
//! This is how FreeBSD tells its own binaries from Linux ones.
//!
//! Rejected inputs:
//! - segments that overlap the kernel half or wrap around;
//! - `filesz > memsz`;
//! - writable *and* executable segments (W^X);
//! - an entry point outside every executable segment.

use alloc::vec::Vec;

const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_NOTE: u32 = 4;
const PT_PHDR: u32 = 6;
/// Name of the note that brands a native Jako executable.
pub const JAKO_NOTE_NAME: &[u8] = b"Jako";
/// Type of that note.
pub const JAKO_NOTE_TYPE: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const EM_X86_64: u16 = 62;
const ET_EXEC: u16 = 2;
const MAX_SEGMENTS: usize = 16;

/// Why an image was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Shorter than its headers claim.
    Truncated,
    /// Not an ELF64 little-endian x86_64 executable.
    NotSupported,
    /// A segment is malformed, out of the user range, or W+X.
    BadSegment,
    /// The entry point is not inside an executable segment.
    BadEntry,
    /// No loadable segments, or more than the kernel accepts.
    SegmentCount,
    /// Dynamically linked (`PT_INTERP`): needs `ld.so` (M9b).
    Dynamic,
}

/// Which ABI an executable is built for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Brand {
    /// A native Jako program (it carries the `Jako` note).
    Jako,
    /// Anything else: a Linux x86_64 program.
    Linux,
}

/// Access rights of a segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentFlags {
    /// Readable.
    pub read: bool,
    /// Writable.
    pub write: bool,
    /// Executable.
    pub exec: bool,
}

/// One loadable segment: `data` goes at `vaddr`, then zeros up to `memsz`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment<'a> {
    /// Virtual start address (any alignment; the loader rounds to pages).
    pub vaddr: u64,
    /// Size in memory (>= `data.len()`; the rest is zero-filled, e.g. `.bss`).
    pub memsz: u64,
    /// Bytes from the file.
    pub data: &'a [u8],
    /// Access rights.
    pub flags: SegmentFlags,
}

/// A validated executable image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Elf<'a> {
    /// Entry point.
    pub entry: u64,
    /// Loadable segments, in file order.
    pub segments: Vec<Segment<'a>>,
    /// The ABI it is built for.
    pub brand: Brand,
    /// Where the program headers are in memory (`AT_PHDR`), if a loaded
    /// segment covers them.
    pub phdr: Option<u64>,
    /// Size of one program header (`AT_PHENT`).
    pub phent: u16,
    /// Number of program headers (`AT_PHNUM`).
    pub phnum: u16,
}

/// Whether the notes in `data` include the Jako brand.
fn has_jako_note(mut data: &[u8]) -> bool {
    while data.len() >= 12 {
        let (Ok(namesz), Ok(descsz), Ok(kind)) =
            (u32_at(data, 0), u32_at(data, 4), u32_at(data, 8))
        else {
            return false;
        };
        let name_end = 12 + (namesz as usize).next_multiple_of(4);
        let end = name_end.saturating_add((descsz as usize).next_multiple_of(4));
        let name = data.get(12..12 + namesz as usize).unwrap_or(&[]);
        if kind == JAKO_NOTE_TYPE && name.strip_suffix(b"\0") == Some(JAKO_NOTE_NAME) {
            return true;
        }
        match data.get(end..) {
            Some(rest) if end > 0 => data = rest,
            _ => return false,
        }
    }
    false
}

fn u16_at(b: &[u8], at: usize) -> Result<u16, ElfError> {
    let s = b.get(at..at + 2).ok_or(ElfError::Truncated)?;
    Ok(u16::from_le_bytes([
        s.first().copied().unwrap_or(0),
        s.get(1).copied().unwrap_or(0),
    ]))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, ElfError> {
    let s = b.get(at..at + 4).ok_or(ElfError::Truncated)?;
    let mut a = [0u8; 4];
    a.copy_from_slice(s);
    Ok(u32::from_le_bytes(a))
}

fn u64_at(b: &[u8], at: usize) -> Result<u64, ElfError> {
    let s = b.get(at..at + 8).ok_or(ElfError::Truncated)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

/// Parse and validate `image`. Segments must end at or below `user_end`.
pub fn parse(image: &[u8], user_end: u64) -> Result<Elf<'_>, ElfError> {
    if image.get(..4) != Some(b"\x7fELF".as_slice())
        || image.get(4) != Some(&2)
        || image.get(5) != Some(&1)
    {
        return Err(ElfError::NotSupported);
    }
    if u16_at(image, 16)? != ET_EXEC || u16_at(image, 18)? != EM_X86_64 {
        return Err(ElfError::NotSupported);
    }
    let entry = u64_at(image, 24)?;
    let phoff = usize::try_from(u64_at(image, 32)?).map_err(|_| ElfError::Truncated)?;
    let phentsize = usize::from(u16_at(image, 54)?);
    let phnum = usize::from(u16_at(image, 56)?);
    if phentsize < 56 {
        return Err(ElfError::NotSupported);
    }

    let mut segments = Vec::new();
    let mut brand = Brand::Linux;
    let mut phdr = None;
    // (file offset, vaddr, filesz) of each PT_LOAD, to place the headers.
    let mut loads: Vec<(usize, u64, usize)> = Vec::new();
    for i in 0..phnum {
        let ph = phoff
            .checked_add(i.checked_mul(phentsize).ok_or(ElfError::Truncated)?)
            .ok_or(ElfError::Truncated)?;
        match u32_at(image, ph)? {
            PT_LOAD => {}
            PT_INTERP => return Err(ElfError::Dynamic),
            PT_PHDR => {
                phdr = Some(u64_at(image, ph + 16)?);
                continue;
            }
            PT_NOTE => {
                let off =
                    usize::try_from(u64_at(image, ph + 8)?).map_err(|_| ElfError::Truncated)?;
                let len =
                    usize::try_from(u64_at(image, ph + 32)?).map_err(|_| ElfError::Truncated)?;
                let notes = image
                    .get(off..off.checked_add(len).ok_or(ElfError::Truncated)?)
                    .ok_or(ElfError::Truncated)?;
                if has_jako_note(notes) {
                    brand = Brand::Jako;
                }
                continue;
            }
            _ => continue,
        }
        let flags = u32_at(image, ph + 4)?;
        let offset = usize::try_from(u64_at(image, ph + 8)?).map_err(|_| ElfError::Truncated)?;
        let vaddr = u64_at(image, ph + 16)?;
        let filesz = usize::try_from(u64_at(image, ph + 32)?).map_err(|_| ElfError::Truncated)?;
        let memsz = u64_at(image, ph + 40)?;
        let data = image
            .get(offset..offset.checked_add(filesz).ok_or(ElfError::Truncated)?)
            .ok_or(ElfError::Truncated)?;
        let end = vaddr.checked_add(memsz).ok_or(ElfError::BadSegment)?;
        let flags = SegmentFlags {
            read: flags & PF_R != 0,
            write: flags & PF_W != 0,
            exec: flags & PF_X != 0,
        };
        if filesz as u64 > memsz || end > user_end || vaddr == 0 || (flags.write && flags.exec) {
            return Err(ElfError::BadSegment);
        }
        if memsz == 0 {
            continue;
        }
        loads.push((offset, vaddr, filesz));
        segments.push(Segment {
            vaddr,
            memsz,
            data,
            flags,
        });
    }
    if segments.is_empty() || segments.len() > MAX_SEGMENTS {
        return Err(ElfError::SegmentCount);
    }
    // Segments must not overlap each other (the loader maps them independently).
    for (i, a) in segments.iter().enumerate() {
        for b in segments.iter().skip(i + 1) {
            let page = |x: u64| x & !0xFFF;
            let (a0, a1) = (page(a.vaddr), (a.vaddr + a.memsz).next_multiple_of(0x1000));
            let (b0, b1) = (page(b.vaddr), (b.vaddr + b.memsz).next_multiple_of(0x1000));
            if a0 < b1 && b0 < a1 {
                return Err(ElfError::BadSegment);
            }
        }
    }
    if !segments
        .iter()
        .any(|s| s.flags.exec && (s.vaddr..s.vaddr + s.memsz).contains(&entry))
    {
        return Err(ElfError::BadEntry);
    }
    let headers_end = phoff.saturating_add(phnum.saturating_mul(phentsize));
    let phdr = phdr.or_else(|| {
        loads
            .iter()
            .find(|&&(off, _, filesz)| off <= phoff && headers_end <= off + filesz)
            .map(|&(off, vaddr, _)| vaddr + (phoff - off) as u64)
    });
    Ok(Elf {
        entry,
        segments,
        brand,
        phdr,
        phent: phentsize as u16,
        phnum: phnum as u16,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    const USER_END: u64 = 0x0000_8000_0000_0000;

    /// Build a minimal ELF with the given (flags, vaddr, data, memsz) segments.
    fn image(entry: u64, segs: &[(u32, u64, &[u8], u64)]) -> Vec<u8> {
        let phoff = 64usize;
        let data_start = phoff + 56 * segs.len();
        let mut out = vec![0u8; data_start];
        out[..4].copy_from_slice(b"\x7fELF");
        out[4] = 2;
        out[5] = 1;
        out[6] = 1;
        out[16..18].copy_from_slice(&ET_EXEC.to_le_bytes());
        out[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        out[24..32].copy_from_slice(&entry.to_le_bytes());
        out[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        out[54..56].copy_from_slice(&56u16.to_le_bytes());
        out[56..58].copy_from_slice(&(segs.len() as u16).to_le_bytes());
        for (i, (flags, vaddr, data, memsz)) in segs.iter().enumerate() {
            let ph = phoff + 56 * i;
            let off = out.len();
            out.extend_from_slice(data);
            out[ph..ph + 4].copy_from_slice(&PT_LOAD.to_le_bytes());
            out[ph + 4..ph + 8].copy_from_slice(&flags.to_le_bytes());
            out[ph + 8..ph + 16].copy_from_slice(&(off as u64).to_le_bytes());
            out[ph + 16..ph + 24].copy_from_slice(&vaddr.to_le_bytes());
            out[ph + 32..ph + 40].copy_from_slice(&(data.len() as u64).to_le_bytes());
            out[ph + 40..ph + 48].copy_from_slice(&memsz.to_le_bytes());
        }
        out
    }

    #[test]
    fn parses_text_and_bss() {
        let img = image(
            0x40_0000,
            &[
                (PF_R | PF_X, 0x40_0000, &[0x90, 0xC3], 2),
                (PF_R | PF_W, 0x40_1000, &[1], 0x2000),
            ],
        );
        let elf = parse(&img, USER_END).unwrap();
        assert_eq!(elf.entry, 0x40_0000);
        assert_eq!(elf.segments.len(), 2);
        assert_eq!(elf.segments[1].memsz, 0x2000);
        assert!(elf.segments[0].flags.exec && !elf.segments[0].flags.write);
    }

    #[test]
    fn rejects_wx_kernel_range_and_bad_entry() {
        let wx = image(0x40_0000, &[(PF_R | PF_W | PF_X, 0x40_0000, &[0x90], 1)]);
        assert_eq!(parse(&wx, USER_END), Err(ElfError::BadSegment));
        let kernel = image(0x40_0000, &[(PF_R | PF_X, USER_END - 1, &[0x90], 2)]);
        assert_eq!(parse(&kernel, USER_END), Err(ElfError::BadSegment));
        let entry_in_data = image(
            0x40_1000,
            &[
                (PF_R | PF_X, 0x40_0000, &[0x90], 1),
                (PF_R | PF_W, 0x40_1000, &[0], 1),
            ],
        );
        assert_eq!(parse(&entry_in_data, USER_END), Err(ElfError::BadEntry));
        let overlap = image(
            0x40_0000,
            &[
                (PF_R | PF_X, 0x40_0000, &[0x90], 1),
                (PF_R, 0x40_0800, &[0], 1),
            ],
        );
        assert_eq!(parse(&overlap, USER_END), Err(ElfError::BadSegment));
    }

    #[test]
    fn rejects_garbage_and_truncation() {
        assert_eq!(parse(b"not an elf", USER_END), Err(ElfError::NotSupported));
        let mut img = image(0x40_0000, &[(PF_R | PF_X, 0x40_0000, &[0x90; 64], 64)]);
        img.truncate(img.len() - 1);
        assert_eq!(parse(&img, USER_END), Err(ElfError::Truncated));
        let mut big = image(0x40_0000, &[(PF_R | PF_X, 0x40_0000, &[0x90], 1)]);
        big[64 + 32..64 + 40].copy_from_slice(&u64::MAX.to_le_bytes()); // filesz overflow
        assert!(parse(&big, USER_END).is_err());
    }

    #[test]
    fn brands_program_headers_and_interp() {
        let mut note = vec![];
        for w in [5u32, 4, JAKO_NOTE_TYPE] {
            note.extend_from_slice(&w.to_le_bytes());
        }
        note.extend_from_slice(b"Jako\0\0\0\0");
        note.extend_from_slice(&1u32.to_le_bytes());
        let segs: &[(u32, u64, &[u8], u64)] = &[
            (PF_R | PF_X, 0x40_0000, &[0x90; 16], 16),
            (PF_R, 0x40_1000, &note, note.len() as u64),
        ];
        // The second header becomes the note.
        let mut branded = image(0x40_0000, segs);
        branded[64 + 56..64 + 60].copy_from_slice(&PT_NOTE.to_le_bytes());
        let elf = parse(&branded, USER_END).unwrap();
        assert_eq!(elf.brand, Brand::Jako);
        assert_eq!(elf.segments.len(), 1);
        assert_eq!((elf.phent, elf.phnum), (56, 2));

        // Unbranded: Linux. Headers outside every segment: no AT_PHDR.
        let mut plain = image(0x40_0000, &segs[..1]);
        assert_eq!(parse(&plain, USER_END).unwrap().brand, Brand::Linux);
        assert_eq!(parse(&plain, USER_END).unwrap().phdr, None);
        // A first segment that maps the file from offset 0 covers them.
        let len = plain.len() as u64;
        plain[64 + 8..64 + 16].copy_from_slice(&0u64.to_le_bytes());
        plain[64 + 32..64 + 40].copy_from_slice(&len.to_le_bytes());
        plain[64 + 40..64 + 48].copy_from_slice(&len.to_le_bytes());
        assert_eq!(parse(&plain, USER_END).unwrap().phdr, Some(0x40_0040));

        let mut dynamic = image(0x40_0000, segs);
        dynamic[64 + 56..64 + 60].copy_from_slice(&PT_INTERP.to_le_bytes());
        assert_eq!(parse(&dynamic, USER_END), Err(ElfError::Dynamic));
    }
}
