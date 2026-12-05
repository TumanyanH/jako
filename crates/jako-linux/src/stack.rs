// SPDX-License-Identifier: GPL-2.0-only
//! The initial process stack of the x86_64 psABI (§3.4.1).
//!
//! From the stack pointer up:
//! ```text
//! rsp →  argc
//!        argv[0..argc], NULL
//!        envp[..], NULL
//!        auxv pairs (type, value), ..., AT_NULL
//!        padding
//!        16 random bytes (AT_RANDOM), "x86_64\0" (AT_PLATFORM),
//!        the argument and environment strings
//! top →
//! ```
//! `rsp` is 16-byte aligned at entry.

use alloc::vec;
use alloc::vec::Vec;

/// Auxiliary vector types.
pub mod at {
    /// End of the vector.
    pub const NULL: u64 = 0;
    /// Program headers of the executable.
    pub const PHDR: u64 = 3;
    /// Size of one program header.
    pub const PHENT: u64 = 4;
    /// Number of program headers.
    pub const PHNUM: u64 = 5;
    /// Page size.
    pub const PAGESZ: u64 = 6;
    /// Interpreter base (0: none).
    pub const BASE: u64 = 7;
    /// Flags.
    pub const FLAGS: u64 = 8;
    /// Entry point of the executable.
    pub const ENTRY: u64 = 9;
    /// Real user id.
    pub const UID: u64 = 11;
    /// Effective user id.
    pub const EUID: u64 = 12;
    /// Real group id.
    pub const GID: u64 = 13;
    /// Effective group id.
    pub const EGID: u64 = 14;
    /// Platform string.
    pub const PLATFORM: u64 = 15;
    /// CPU capability bits.
    pub const HWCAP: u64 = 16;
    /// Clock ticks per second (`times`).
    pub const CLKTCK: u64 = 17;
    /// Secure mode (setuid).
    pub const SECURE: u64 = 23;
    /// 16 random bytes.
    pub const RANDOM: u64 = 25;
    /// File name of the executable.
    pub const EXECFN: u64 = 31;
}

/// Largest initial stack image (strings and vectors), like a small `ARG_MAX`.
pub const MAX_IMAGE: usize = 128 * 1024;

/// What the auxiliary vector says about the executable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExecInfo {
    /// Address of the program headers in memory.
    pub phdr: u64,
    /// Size of one program header.
    pub phent: u64,
    /// Number of program headers.
    pub phnum: u64,
    /// Entry point.
    pub entry: u64,
    /// `AT_HWCAP` (CPUID leaf 1 EDX on x86_64).
    pub hwcap: u64,
    /// `AT_BASE`: where the program interpreter is loaded (0 if none).
    pub base: u64,
}

/// A built stack: `bytes` go at `sp`, up to the top.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// The initial stack pointer (16-byte aligned; points at `argc`).
    pub sp: u64,
    /// Everything from `sp` up to the top.
    pub bytes: Vec<u8>,
}

/// Why a stack could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackError {
    /// Arguments and environment exceed [`MAX_IMAGE`] (`E2BIG`).
    TooBig,
    /// `top` is not 16-byte aligned or too low.
    BadTop,
}

/// Build the initial stack below `top` for `argv` and `envp`.
pub fn build(
    top: u64,
    argv: &[&[u8]],
    envp: &[&[u8]],
    exec: &ExecInfo,
    random: [u8; 16],
) -> Result<Image, StackError> {
    if !top.is_multiple_of(16) || top < MAX_IMAGE as u64 * 2 {
        return Err(StackError::BadTop);
    }
    let strings: usize = argv.iter().chain(envp).map(|s| s.len() + 1).sum();
    let execfn = argv.first().copied().unwrap_or(b"");
    let platform: &[u8] = b"x86_64\0";
    // Strings area, from the top down: random bytes, platform, execfn, argv, envp.
    let mut pos = top - 16;
    let random_at = pos;
    pos -= platform.len() as u64;
    let platform_at = pos;
    let mut string_bytes: Vec<(u64, &[u8])> = vec![(random_at, &random), (platform_at, platform)];
    pos -= execfn.len() as u64 + 1;
    let execfn_at = pos;
    string_bytes.push((execfn_at, execfn));
    let mut argv_at = Vec::with_capacity(argv.len());
    for s in argv {
        pos -= s.len() as u64 + 1;
        argv_at.push(pos);
        string_bytes.push((pos, s));
    }
    let mut envp_at = Vec::with_capacity(envp.len());
    for s in envp {
        pos -= s.len() as u64 + 1;
        envp_at.push(pos);
        string_bytes.push((pos, s));
    }
    if strings + execfn.len() + 1 + 32 > MAX_IMAGE {
        return Err(StackError::TooBig);
    }
    let aux: [(u64, u64); 17] = [
        (at::PHDR, exec.phdr),
        (at::PHENT, exec.phent),
        (at::PHNUM, exec.phnum),
        (at::PAGESZ, crate::PAGE),
        (at::BASE, exec.base),
        (at::FLAGS, 0),
        (at::ENTRY, exec.entry),
        (at::UID, 0),
        (at::EUID, 0),
        (at::GID, 0),
        (at::EGID, 0),
        (at::PLATFORM, platform_at),
        (at::HWCAP, exec.hwcap),
        (at::CLKTCK, 100),
        (at::SECURE, 0),
        (at::RANDOM, random_at),
        (at::EXECFN, execfn_at),
    ];
    let words = 1 + argv.len() + 1 + envp.len() + 1 + 2 * (aux.len() + 1);
    let sp = ((pos & !15) - words as u64 * 8) & !15;
    if (top - sp) as usize > MAX_IMAGE {
        return Err(StackError::TooBig);
    }
    let mut bytes = vec![0u8; (top - sp) as usize];
    let mut put = |addr: u64, data: &[u8]| {
        let at = (addr - sp) as usize;
        if let Some(dst) = bytes.get_mut(at..at + data.len()) {
            dst.copy_from_slice(data);
        }
    };
    for (addr, s) in &string_bytes {
        put(*addr, s); // the NUL after each string is already there
    }
    let mut w = sp;
    let mut word = |v: u64| {
        put(w, &v.to_le_bytes());
        w += 8;
    };
    word(argv.len() as u64);
    argv_at.iter().for_each(|&a| word(a));
    word(0);
    envp_at.iter().for_each(|&a| word(a));
    word(0);
    for (k, v) in aux {
        word(k);
        word(v);
    }
    word(at::NULL);
    word(0);
    Ok(Image { sp, bytes })
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, clippy::unwrap_used)]
mod tests {
    use super::*;

    fn word(img: &Image, addr: u64) -> u64 {
        let at = (addr - img.sp) as usize;
        u64::from_le_bytes(img.bytes[at..at + 8].try_into().unwrap())
    }

    fn cstr(img: &Image, addr: u64) -> &[u8] {
        let at = (addr - img.sp) as usize;
        let end = img.bytes[at..].iter().position(|&b| b == 0).unwrap();
        &img.bytes[at..at + end]
    }

    #[test]
    fn layout_follows_the_psabi() {
        let top = 0x7fff_f000_0000;
        let exec = ExecInfo {
            base: 0,
            phdr: 0x40_0040,
            phent: 56,
            phnum: 4,
            entry: 0x40_1000,
            hwcap: 0,
        };
        let img = build(
            top,
            &[b"busybox", b"echo", b"hi"],
            &[b"PATH=/bin"],
            &exec,
            [7; 16],
        )
        .unwrap();
        assert_eq!(img.sp % 16, 0);
        assert_eq!(img.sp + img.bytes.len() as u64, top);
        assert_eq!(word(&img, img.sp), 3);
        assert_eq!(cstr(&img, word(&img, img.sp + 8)), b"busybox");
        assert_eq!(cstr(&img, word(&img, img.sp + 24)), b"hi");
        assert_eq!(word(&img, img.sp + 32), 0);
        assert_eq!(cstr(&img, word(&img, img.sp + 40)), b"PATH=/bin");
        assert_eq!(word(&img, img.sp + 48), 0);
        // auxv
        let mut a = img.sp + 56;
        let mut seen = alloc::collections::BTreeMap::new();
        loop {
            let (k, v) = (word(&img, a), word(&img, a + 8));
            a += 16;
            if k == at::NULL {
                break;
            }
            seen.insert(k, v);
        }
        assert_eq!(seen[&at::PHDR], 0x40_0040);
        assert_eq!(seen[&at::ENTRY], 0x40_1000);
        assert_eq!(seen[&at::PAGESZ], 4096);
        let r = (seen[&at::RANDOM] - img.sp) as usize;
        assert_eq!(img.bytes[r..r + 16], [7; 16]);
        assert_eq!(cstr(&img, seen[&at::PLATFORM]), b"x86_64");
        assert_eq!(cstr(&img, seen[&at::EXECFN]), b"busybox");
    }

    #[test]
    fn rejects_oversized_arguments() {
        let big = alloc::vec![b'x'; MAX_IMAGE];
        let r = build(
            0x7fff_f000_0000,
            &[&big],
            &[],
            &ExecInfo::default(),
            [0; 16],
        );
        assert_eq!(r, Err(StackError::TooBig));
    }
}
