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

/// Raw system call with five arguments.
///
/// # Safety
/// As for [`syscall4`].
unsafe fn syscall5(nr: u64, a: [u64; 5]) -> u64 {
    let ret: u64;
    // SAFETY: as in `syscall4`; the fifth argument goes in r8.
    unsafe {
        asm!(
            "syscall",
            inlateout("rax") nr => ret,
            in("rdi") a[0],
            in("rsi") a[1],
            in("rdx") a[2],
            in("r10") a[3],
            in("r8") a[4],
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

/// The next scripted key's code (blocks); `NoEnt` at the end of the script.
pub fn input_read() -> Result<u16, Errno> {
    call(sys::INPUT_READ, 0, 0, 0, 0).map(|c| c as u16)
}

/// Mark the current step as rendered, with a checksum of what was rendered.
pub fn mark(kind: u64, value: u64) -> Result<(), Errno> {
    call(sys::MARK, kind, value, 0, 0).map(|_| ())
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

/// Open (or create) the named pipe `name` (M8). The handle reads and
/// writes; `read` blocks until data is there, `write` is all-or-nothing
/// (`Again` when the message does not fit).
pub fn pipe_open(name: &str) -> Result<Handle, Errno> {
    call(
        sys::PIPE_OPEN,
        name.as_ptr() as u64,
        name.len() as u64,
        0,
        0,
    )
    .map(|h| Handle(h as u32))
}

/// The screen size `(width, height)` through display handle `h` (M8c).
pub fn display_info(h: Handle) -> Result<(u32, u32), Errno> {
    call(sys::DISPLAY, u64::from(h.0), jako_abi::display::INFO, 0, 0)
        .map(|v| ((v >> 32) as u32, v as u32))
}

/// Copy `pixels` to the screen rectangle `rect` (see
/// `jako_abi::display::rect`): `pixels` holds the rectangle's rows,
/// `stride` pixels apart (at least its width), or one row repeated if
/// `stride` is 0.
pub fn display_present(h: Handle, pixels: &[u32], stride: u32, rect: u64) -> Result<(), Errno> {
    let (_, _, w, hh) = jako_abi::display::unrect(rect);
    let (w, rows) = (usize::from(w), usize::from(hh));
    let need = match (stride, rows) {
        (_, 0) => 0,
        (0, _) => w,
        (s, r) => (r - 1) * s as usize + w,
    };
    if need > pixels.len() || (stride != 0 && (stride as usize) < w) {
        return Err(Errno::Inval);
    }
    // SAFETY: the kernel reads `rows` rows of `w` pixels, `stride` apart,
    // from `pixels`; `need <= pixels.len()` was checked above.
    Errno::result(unsafe {
        syscall5(
            sys::DISPLAY,
            [
                u64::from(h.0),
                jako_abi::display::PRESENT,
                pixels.as_ptr() as u64,
                u64::from(stride),
                rect,
            ],
        )
    })
    .map(|_| ())
}

/// Declare a screen rectangle volatile (a clock): screen comparisons skip it.
pub fn display_volatile(h: Handle, rect: u64) -> Result<(), Errno> {
    call(
        sys::DISPLAY,
        u64::from(h.0),
        jako_abi::display::VOLATILE,
        rect,
        0,
    )
    .map(|_| ())
}

/// What the configuration layer changes in `/etc`, through namespace root
/// `root`; returns the full length (M10). See `jako_abi::sys::CFG_DIFF`.
pub fn cfg_diff(root: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
    call(
        sys::CFG_DIFF,
        u64::from(root.0),
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
    )
    .map(|n| n as usize)
}

/// The hardware report (M13a); returns the full length. See
/// `jako_abi::sys::HW_REPORT`.
pub fn hw_report(buf: &mut [u8]) -> Result<usize, Errno> {
    call(
        sys::HW_REPORT,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
        0,
    )
    .map(|n| n as usize)
}

/// The installer (M13b): `op` 0 lists the disks, 1 installs on `disk`;
/// returns the full length of the text. See `jako_abi::sys::INSTALL`.
pub fn install(op: u64, disk: u64, buf: &mut [u8]) -> Result<usize, Errno> {
    call(
        sys::INSTALL,
        op,
        disk,
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
    )
    .map(|n| n as usize)
}

/// Start desktop app `app` in a new window; returns the window number
/// (U4, compositor only). See `jako_abi::sys::LAUNCH`.
pub fn launch(display: Handle, app: &str) -> Result<u8, Errno> {
    call(
        sys::LAUNCH,
        u64::from(display.0),
        app.as_ptr() as u64,
        app.len() as u64,
        0,
    )
    .map(|n| n as u8)
}

/// Start `cmd` (`path args...`) on a new pseudo-terminal of `cols` x
/// `rows` in the caller's session; returns the pty's master (U5). Reading
/// it never blocks: `Again` when nothing is waiting, 0 once the program's
/// side is closed. Pipe `notify` gets `keys::PTY_READY` when there is
/// something to read.
pub fn pty_spawn(cmd: &str, cols: u16, rows: u16, notify: Handle) -> Result<Handle, Errno> {
    call(
        sys::PTY_SPAWN,
        cmd.as_ptr() as u64,
        cmd.len() as u64,
        u64::from(cols) | u64::from(rows) << 16,
        u64::from(notify.0),
    )
    .map(|h| Handle(h as u32))
}

/// The pty behind `master` is now `cols` x `rows` (U5).
pub fn pty_size(master: Handle, cols: u16, rows: u16) -> Result<(), Errno> {
    call(
        sys::PTY_SIZE,
        u64::from(master.0),
        u64::from(cols) | u64::from(rows) << 16,
        0,
        0,
    )
    .map(|_| ())
}

/// The undo status line into `buf`; returns its full length (M8).
pub fn undo_status(h: Handle, buf: &mut [u8]) -> Result<usize, Errno> {
    call(
        sys::UNDO_STATUS,
        u64::from(h.0),
        buf.as_mut_ptr() as u64,
        buf.len() as u64,
        0,
    )
    .map(|n| n as usize)
}
