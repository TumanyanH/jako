// SPDX-License-Identifier: GPL-2.0-only
//! Linux executables (M9b): static and dynamic, fixed-address and
//! position-independent.
//!
//! [`parse`] validates an ELF64 x86_64 executable or shared object and
//! returns what the loader needs: its loadable segments with their file
//! offsets, the program interpreter (`PT_INTERP`, e.g.
//! `/lib64/ld-linux-x86-64.so.2`), and where its program headers are.
//! [`Image::bias`] picks the load bias: 0 for `ET_EXEC`, a chosen base for
//! `ET_DYN` (position-independent executables and the interpreter itself).
//!
//! The loader maps every segment's pages eagerly and copies its bytes
//! (`MAP_PRIVATE` semantics); nothing here touches memory.

use alloc::vec::Vec;

const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 62;
const PT_LOAD: u32 = 1;
const PT_INTERP: u32 = 3;
const PT_PHDR: u32 = 6;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
/// Most loadable segments accepted.
pub const MAX_LOADS: usize = 16;
/// Longest interpreter path.
pub const MAX_INTERP: usize = 256;

/// Why an image was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    /// Not an ELF64 little-endian x86_64 executable or shared object.
    NotElf,
    /// A header or segment points past the end of the file.
    Truncated,
    /// A segment is malformed (size, alignment, overlap, address range).
    BadSegment,
    /// No loadable segments, or too many.
    SegmentCount,
    /// The interpreter path is not a NUL-terminated string.
    BadInterp,
}

/// `ET_EXEC` or `ET_DYN`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Linked at fixed addresses.
    Exec,
    /// Position-independent: loaded at a bias.
    Dyn,
}

/// One `PT_LOAD` segment, unbiased.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Load<'a> {
    /// Virtual address.
    pub vaddr: u64,
    /// Size in memory (`>= data.len()`; the rest is zero).
    pub memsz: u64,
    /// The bytes from the file.
    pub data: &'a [u8],
    /// Readable.
    pub read: bool,
    /// Writable.
    pub write: bool,
    /// Executable.
    pub exec: bool,
}

/// A parsed image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image<'a> {
    /// Its type.
    pub kind: Kind,
    /// Entry point, unbiased.
    pub entry: u64,
    /// Loadable segments, sorted by address.
    pub loads: Vec<Load<'a>>,
    /// The program interpreter, if dynamically linked.
    pub interp: Option<&'a str>,
    /// Where the program headers are in memory, unbiased (`AT_PHDR`).
    pub phdr: Option<u64>,
    /// Size of one program header.
    pub phent: u16,
    /// Number of program headers.
    pub phnum: u16,
    /// Page-aligned span of the loads, unbiased: `[lo, hi)`.
    pub span: (u64, u64),
}

const PAGE: u64 = crate::PAGE;

fn u16_at(b: &[u8], at: usize) -> Result<u16, ElfError> {
    let s = b.get(at..at + 2).ok_or(ElfError::Truncated)?;
    Ok(u16::from_le_bytes(
        s.try_into().map_err(|_| ElfError::Truncated)?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Result<u32, ElfError> {
    let s = b.get(at..at + 4).ok_or(ElfError::Truncated)?;
    Ok(u32::from_le_bytes(
        s.try_into().map_err(|_| ElfError::Truncated)?,
    ))
}

fn u64_at(b: &[u8], at: usize) -> Result<u64, ElfError> {
    let s = b.get(at..at + 8).ok_or(ElfError::Truncated)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

fn usize_at(b: &[u8], at: usize) -> Result<usize, ElfError> {
    usize::try_from(u64_at(b, at)?).map_err(|_| ElfError::Truncated)
}

/// Parse and validate `image`. Biased addresses must stay below
/// `user_end`; that is checked when the bias is known ([`Image::bias`]).
pub fn parse(image: &[u8]) -> Result<Image<'_>, ElfError> {
    if image.get(..4) != Some(b"\x7fELF".as_slice())
        || image.get(4) != Some(&2)
        || image.get(5) != Some(&1)
        || u16_at(image, 18)? != EM_X86_64
    {
        return Err(ElfError::NotElf);
    }
    let kind = match u16_at(image, 16)? {
        ET_EXEC => Kind::Exec,
        ET_DYN => Kind::Dyn,
        _ => return Err(ElfError::NotElf),
    };
    let entry = u64_at(image, 24)?;
    let phoff = usize_at(image, 32)?;
    let phent = u16_at(image, 54)?;
    let phnum = u16_at(image, 56)?;
    if usize::from(phent) < 56 {
        return Err(ElfError::NotElf);
    }
    let mut loads = Vec::new();
    let mut interp = None;
    let mut phdr = None;
    let mut offsets: Vec<(usize, u64, usize)> = Vec::new();
    for i in 0..usize::from(phnum) {
        let ph = phoff
            .checked_add(i * usize::from(phent))
            .ok_or(ElfError::Truncated)?;
        match u32_at(image, ph)? {
            PT_LOAD => {
                let flags = u32_at(image, ph + 4)?;
                let offset = usize_at(image, ph + 8)?;
                let vaddr = u64_at(image, ph + 16)?;
                let filesz = usize_at(image, ph + 32)?;
                let memsz = u64_at(image, ph + 40)?;
                let data = image
                    .get(offset..offset.checked_add(filesz).ok_or(ElfError::Truncated)?)
                    .ok_or(ElfError::Truncated)?;
                if filesz as u64 > memsz
                    || vaddr.checked_add(memsz).is_none()
                    || (vaddr % PAGE) != (offset as u64 % PAGE)
                {
                    return Err(ElfError::BadSegment);
                }
                if memsz == 0 {
                    continue;
                }
                offsets.push((offset, vaddr, filesz));
                loads.push(Load {
                    vaddr,
                    memsz,
                    data,
                    read: flags & PF_R != 0,
                    write: flags & PF_W != 0,
                    exec: flags & PF_X != 0,
                });
            }
            PT_INTERP => {
                let off = usize_at(image, ph + 8)?;
                let len = usize_at(image, ph + 32)?;
                if len == 0 || len > MAX_INTERP {
                    return Err(ElfError::BadInterp);
                }
                let raw = image
                    .get(off..off.checked_add(len).ok_or(ElfError::Truncated)?)
                    .ok_or(ElfError::Truncated)?;
                let (last, path) = raw.split_last().ok_or(ElfError::BadInterp)?;
                if *last != 0 || path.contains(&0) || path.first() != Some(&b'/') {
                    return Err(ElfError::BadInterp);
                }
                interp = Some(core::str::from_utf8(path).map_err(|_| ElfError::BadInterp)?);
            }
            PT_PHDR => phdr = Some(u64_at(image, ph + 16)?),
            _ => {}
        }
    }
    if loads.is_empty() || loads.len() > MAX_LOADS {
        return Err(ElfError::SegmentCount);
    }
    loads.sort_by_key(|l| l.vaddr);
    for (a, b) in loads.iter().zip(loads.iter().skip(1)) {
        // Segments may share a page (the kernel maps the union), but their
        // bytes must not overlap.
        if a.vaddr + a.memsz > b.vaddr {
            return Err(ElfError::BadSegment);
        }
    }
    let (Some(first), Some(&last)) = (loads.first(), loads.last()) else {
        return Err(ElfError::SegmentCount);
    };
    let lo = first.vaddr & !(PAGE - 1);
    let hi = (last.vaddr + last.memsz)
        .checked_next_multiple_of(PAGE)
        .ok_or(ElfError::BadSegment)?;
    if kind == Kind::Exec && lo == 0 {
        return Err(ElfError::BadSegment);
    }
    // Without PT_PHDR, the headers are where a load maps file offset phoff.
    if phdr.is_none() {
        phdr = offsets.iter().find_map(|&(off, vaddr, filesz)| {
            (phoff >= off && phoff < off + filesz).then(|| vaddr + (phoff - off) as u64)
        });
    }
    Ok(Image {
        kind,
        entry,
        loads,
        interp,
        phdr,
        phent,
        phnum,
        span: (lo, hi),
    })
}

impl Image<'_> {
    /// The load bias: 0 for `ET_EXEC`; for `ET_DYN`, the bias that puts
    /// the lowest page at `base` (page-aligned). `None` if the biased image
    /// would not fit below `user_end`.
    pub fn bias(&self, base: u64, user_end: u64) -> Option<u64> {
        let bias = match self.kind {
            Kind::Exec => 0,
            Kind::Dyn => (base & !(PAGE - 1)).checked_sub(self.span.0)?,
        };
        let hi = self.span.1.checked_add(bias)?;
        (hi <= user_end).then_some(bias)
    }

    /// Size of the span in bytes.
    pub fn size(&self) -> u64 {
        self.span.1 - self.span.0
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    /// A minimal ELF: header, `n` program headers, then payload.
    fn elf(kind: u16, phdrs: &[(u32, u32, u64, u64, u64, u64)], tail: &[u8]) -> Vec<u8> {
        let mut b = vec![0u8; 64];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[16..18].copy_from_slice(&kind.to_le_bytes());
        b[18..20].copy_from_slice(&EM_X86_64.to_le_bytes());
        b[24..32].copy_from_slice(&0x1040u64.to_le_bytes());
        b[32..40].copy_from_slice(&64u64.to_le_bytes());
        b[54..56].copy_from_slice(&56u16.to_le_bytes());
        b[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());
        for &(ty, flags, off, vaddr, filesz, memsz) in phdrs {
            let mut p = vec![0u8; 56];
            p[0..4].copy_from_slice(&ty.to_le_bytes());
            p[4..8].copy_from_slice(&flags.to_le_bytes());
            p[8..16].copy_from_slice(&off.to_le_bytes());
            p[16..24].copy_from_slice(&vaddr.to_le_bytes());
            p[32..40].copy_from_slice(&filesz.to_le_bytes());
            p[40..48].copy_from_slice(&memsz.to_le_bytes());
            b.extend_from_slice(&p);
        }
        b.resize(0x1000, 0);
        b.extend_from_slice(tail);
        b
    }

    const INTERP: &[u8] = b"/lib64/ld-linux-x86-64.so.2\0";

    #[test]
    fn a_pie_with_an_interpreter() {
        let tail_len = 0x100u64;
        let mut tail = vec![0u8; tail_len as usize];
        tail[..INTERP.len()].copy_from_slice(INTERP);
        let b = elf(
            ET_DYN,
            &[
                (
                    PT_INTERP,
                    PF_R,
                    0x1000,
                    0x1000,
                    INTERP.len() as u64,
                    INTERP.len() as u64,
                ),
                (PT_LOAD, PF_R, 0, 0, 0x1000, 0x1000),
                (PT_LOAD, PF_R | PF_X, 0x1000, 0x1000, tail_len, tail_len),
                (PT_LOAD, PF_R | PF_W, 0x1000, 0x3000, tail_len, 0x2000),
            ],
            &tail,
        );
        let img = parse(&b).unwrap();
        assert_eq!(img.kind, Kind::Dyn);
        assert_eq!(img.interp, Some("/lib64/ld-linux-x86-64.so.2"));
        assert_eq!(img.loads.len(), 3);
        assert_eq!(img.span, (0, 0x5000));
        assert_eq!(img.phdr, Some(64), "headers found through the first load");
        let bias = img.bias(0x5555_5555_4000, 0x8000_0000_0000).unwrap();
        assert_eq!(bias, 0x5555_5555_4000);
        assert_eq!(
            img.bias(0x7fff_ffff_e000, 0x8000_0000_0000),
            None,
            "too high"
        );
        assert!(img.loads[2].write && !img.loads[2].exec);
    }

    #[test]
    fn a_static_executable_keeps_its_addresses() {
        let b = elf(
            ET_EXEC,
            &[(PT_LOAD, PF_R | PF_X, 0x1000, 0x40_1000, 0x10, 0x10)],
            &[0; 16],
        );
        let img = parse(&b).unwrap();
        assert_eq!((img.kind, img.interp), (Kind::Exec, None));
        assert_eq!(img.bias(0x5555_0000_0000, 0x8000_0000_0000), Some(0));
    }

    #[test]
    fn malformed_images_are_refused() {
        assert_eq!(parse(b"\x7fELF"), Err(ElfError::NotElf));
        let shared = |ty| {
            elf(
                ty,
                &[(PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x10, 0x10)],
                &[0; 16],
            )
        };
        assert_eq!(parse(&shared(1)), Err(ElfError::NotElf), "ET_REL");
        let past = elf(
            ET_EXEC,
            &[(PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x100, 0x100)],
            &[0; 16],
        );
        assert_eq!(parse(&past), Err(ElfError::Truncated));
        let misaligned = elf(
            ET_EXEC,
            &[(PT_LOAD, PF_R, 0x1000, 0x40_1008, 0x10, 0x10)],
            &[0; 16],
        );
        assert_eq!(parse(&misaligned), Err(ElfError::BadSegment));
        let overlap = elf(
            ET_EXEC,
            &[
                (PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x10, 0x100),
                (PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x10, 0x10),
            ],
            &[0; 16],
        );
        assert_eq!(parse(&overlap), Err(ElfError::BadSegment));
        let no_nul = elf(
            ET_EXEC,
            &[
                (PT_INTERP, PF_R, 0x1000, 0, 4, 4),
                (PT_LOAD, PF_R, 0x1000, 0x40_1000, 0x10, 0x10),
            ],
            b"/abc\0\0\0\0\0\0\0\0\0\0\0\0",
        );
        assert_eq!(parse(&no_nul), Err(ElfError::BadInterp));
        assert_eq!(parse(&elf(ET_EXEC, &[], &[])), Err(ElfError::SegmentCount));
    }
}
