// SPDX-License-Identifier: MIT OR Apache-2.0
//! Typed wrappers for Jako system calls (`docs/SYSCALLS.md`).

use core::arch::asm;
use jako_abi::{DirEntryHeader, Errno, Handle, Stat, sys};

/// Raw system call with up to four arguments.
///
/// # Safety
/// Pointer arguments must describe memory that the kernel may read or write
/// for the duration of the call, as the syscall's contract specifies.
unsafe fn syscall4(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    // SAFETY: `syscall` enters the kernel, which returns with every register
    // preserved except rax (result), rcx and r11 (clobbered by the
    // instruction). Memory effects are covered by the caller's contract.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr => ret,
            in("rdi") a0,
            in("rsi") a1,
            in("rdx") a2,
            in("r10") a3,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
    }
    ret
}

fn call(nr: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> Result<u64, Errno> {
    // SAFETY: every wrapper below passes only pointers derived from live
    // Rust references with matching lengths, or no pointers at all.
    Errno::result(unsafe { syscall4(nr, a0, a1, a2, a3) })
}

/// Terminate the process.
pub fn exit(code: u64) -> ! {
    let _ = call(sys::EXIT, code, 0, 0, 0);
    loop {
        core::hint::spin_loop(); // unreachable: the kernel never returns from exit
    }
}

/// Write bytes to a handle.
pub fn write(h: Handle, data: &[u8]) -> Result<usize, Errno> {
    call(
        sys::WRITE,
        u64::from(h.0),
        data.as_ptr() as u64,
        data.len() as u64,
        0,
    )
    .map(|n| n as usize)
}

/// Read bytes from a handle (0 at end of file).
pub fn read(h: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
    call(
        sys::READ,
        u64::from(h.0),
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
    )
    .map(|n| n as usize)
}

/// Open `path` relative to directory handle `dir`.
pub fn open(dir: Handle, path: &str, flags: u64) -> Result<Handle, Errno> {
    call(
        sys::OPEN,
        u64::from(dir.0),
        path.as_ptr() as u64,
        path.len() as u64,
        flags,
    )
    .map(|h| Handle(h as u32))
}

/// Close a handle.
pub fn close(h: Handle) -> Result<(), Errno> {
    call(sys::CLOSE, u64::from(h.0), 0, 0, 0).map(|_| ())
}

/// Remove the file or empty directory `path` relative to `dir`.
pub fn unlink(dir: Handle, path: &str) -> Result<(), Errno> {
    call(
        sys::UNLINK,
        u64::from(dir.0),
        path.as_ptr() as u64,
        path.len() as u64,
        0,
    )
    .map(|_| ())
}

/// The caller's speculation abort counters (ADR-0026): stale, mismatch,
/// budget, policy.
pub fn spec_counters() -> Result<[u64; 4], Errno> {
    let mut out = [0u8; 32];
    call(sys::SPEC_COUNTERS, out.as_mut_ptr() as u64, 0, 0, 0)?;
    let mut c = [0u64; 4];
    for (v, b) in c.iter_mut().zip(out.as_chunks::<8>().0) {
        *v = u64::from_le_bytes(*b);
    }
    Ok(c)
}

/// Block for at least `ns` nanoseconds.
pub fn sleep(ns: u64) -> Result<(), Errno> {
    call(sys::SLEEP, ns, 0, 0, 0).map(|_| ())
}

/// Metadata of `path` relative to `dir`.
pub fn stat(dir: Handle, path: &str) -> Result<Stat, Errno> {
    let mut out = [0u8; Stat::SIZE];
    call(
        sys::STAT,
        u64::from(dir.0),
        path.as_ptr() as u64,
        path.len() as u64,
        out.as_mut_ptr() as u64,
    )?;
    Stat::decode(&out).ok_or(Errno::Inval)
}

/// Metadata of an open handle.
pub fn fstat(h: Handle) -> Result<Stat, Errno> {
    let mut out = [0u8; Stat::SIZE];
    call(sys::FSTAT, u64::from(h.0), out.as_mut_ptr() as u64, 0, 0)?;
    Stat::decode(&out).ok_or(Errno::Inval)
}

/// Entry `index` of directory `dir`: header and name, or `None` past the end.
pub fn readdir(
    dir: Handle,
    index: u64,
    buf: &mut [u8],
) -> Result<Option<(DirEntryHeader, &str)>, Errno> {
    let n = call(
        sys::READDIR,
        u64::from(dir.0),
        index,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )? as usize;
    if n == 0 {
        return Ok(None);
    }
    let header = DirEntryHeader::decode(buf).ok_or(Errno::Inval)?;
    let name = buf
        .get(DirEntryHeader::SIZE..n)
        .and_then(|b| core::str::from_utf8(b).ok())
        .ok_or(Errno::Inval)?;
    Ok(Some((header, name)))
}

/// Move the read offset of a file handle.
pub fn seek(h: Handle, offset: i64, whence: u8) -> Result<u64, Errno> {
    call(
        sys::SEEK,
        u64::from(h.0),
        offset as u64,
        u64::from(whence),
        0,
    )
}

/// Nanoseconds on clock `id` (`jako_abi::ClockId`).
pub fn clock(id: u64) -> Result<u64, Errno> {
    call(sys::CLOCK, id, 0, 0, 0)
}

/// Fill `buf` with random bytes (at most 4096 per call).
pub fn random(buf: &mut [u8]) -> Result<(), Errno> {
    for chunk in buf.chunks_mut(4096) {
        call(
            sys::RANDOM,
            chunk.as_mut_ptr() as u64,
            chunk.len() as u64,
            0,
            0,
        )?;
    }
    Ok(())
}

/// Map `len` bytes of zeroed memory; returns its address. Successive calls
/// return adjacent ranges.
pub fn map_anon(len: u64) -> Result<u64, Errno> {
    call(sys::MAP_ANON, len, 0, 0, 0)
}

/// Copy the argument string into `buf`; returns its full length.
pub fn args(buf: &mut [u8]) -> Result<usize, Errno> {
    call(sys::ARGS, buf.as_mut_ptr() as u64, buf.len() as u64, 0, 0).map(|n| n as usize)
}
