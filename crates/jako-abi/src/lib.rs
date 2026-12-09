// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stable kernel/user ABI: syscall numbers, error codes, handle and rights types shared by kernel and apps.
//!
//! Calling convention (x86_64): number in `rax`, arguments in `rdi`, `rsi`,
//! `rdx`, `r10`, `r8`, `r9`. The kernel returns a value >= 0 in `rax`, or
//! `-(errno)` on failure. `rcx` and `r11` are clobbered by `syscall`.
//! The full reference is `docs/SYSCALLS.md`.
#![no_std]
#![forbid(unsafe_code)]

/// System call numbers. Unstable until 1.0; numbers are never reused.
pub mod sys {
    /// `exit(code) -> !`: terminate the calling process.
    pub const EXIT: u64 = 0;
    /// `debug_progress(value) -> 0`: report progress to the kernel (test/debug aid).
    pub const DEBUG_PROGRESS: u64 = 1;
    /// `yield() -> 0`: give up the rest of the time slice.
    pub const YIELD: u64 = 2;
    /// `write(handle, ptr, len) -> written`. Needs `WRITE` on the handle.
    pub const WRITE: u64 = 3;
    /// `read(handle, ptr, len) -> read` (0 at end of file). Needs `READ`.
    pub const READ: u64 = 4;
    /// `open(dir, path_ptr, path_len, flags) -> handle`. Needs `READ` on `dir`.
    /// Relative paths can't escape `dir` (no `..` above it).
    pub const OPEN: u64 = 5;
    /// `close(handle) -> 0`.
    pub const CLOSE: u64 = 6;
    /// `stat(dir, path_ptr, path_len, out_ptr) -> 0`. Writes a [`super::Stat`].
    pub const STAT: u64 = 7;
    /// `fstat(handle, out_ptr) -> 0`. Writes a [`super::Stat`].
    pub const FSTAT: u64 = 8;
    /// `readdir(dir, index, out_ptr, out_len) -> bytes`. Writes the entry at
    /// `index` as a [`super::DirEntryHeader`] followed by the name. Returns 0
    /// past the last entry.
    pub const READDIR: u64 = 9;
    /// `clock(id) -> nanoseconds`. See [`super::ClockId`].
    pub const CLOCK: u64 = 10;
    /// `random(ptr, len) -> 0`. Fill a buffer with random bytes.
    pub const RANDOM: u64 = 11;
    /// `map_anon(len) -> addr`. Map zeroed read/write memory. Successive
    /// calls return adjacent ranges.
    pub const MAP_ANON: u64 = 12;
    /// `seek(handle, offset, whence) -> new_offset`. `whence`: 0 set, 1 current, 2 end.
    pub const SEEK: u64 = 13;
    /// `args(ptr, len) -> total_len`. Copy the process's argument string
    /// (space-separated, UTF-8) into the buffer; returns its full length.
    pub const ARGS: u64 = 14;
    /// `unlink(dir, path_ptr, path_len) -> 0`: remove a file or an empty
    /// directory. Needs `READ | WRITE` on `dir`.
    pub const UNLINK: u64 = 15;
    /// `sleep(ns) -> 0`: block for at least `ns` nanoseconds (rounded up to
    /// the 1 ms scheduler tick).
    pub const SLEEP: u64 = 16;
    /// `spec_counters(out_ptr) -> 0`: the caller's coarse abort counters
    /// (ADR-0026), four u64: stale, mismatch, budget, policy.
    pub const SPEC_COUNTERS: u64 = 17;
    /// `input_read() -> code`: block until the scripted keyboard releases
    /// the next key; `NoEnt` when the session's script is done (M7).
    pub const INPUT_READ: u64 = 18;
    /// `mark(kind, value) -> 0`: kind 0 = the current step is rendered;
    /// `value` is a checksum of what was rendered (M7 latency endpoint).
    pub const MARK: u64 = 19;
    /// `pipe_open(name_ptr, name_len) -> handle`: open the named pipe,
    /// creating it if needed (M8). The handle has `READ | WRITE`. `read`
    /// blocks until bytes are there; `write` is all-or-nothing and fails
    /// with `Again` when the pipe lacks room for the whole message.
    pub const PIPE_OPEN: u64 = 20;
    /// `display(handle, op, a, b, c) -> value`: the screen, through a
    /// display handle with `WRITE` ([`super::handles::DISPLAY`], given only
    /// to the compositor). See [`super::display`] for the operations (M8c).
    pub const DISPLAY: u64 = 21;
    /// `undo_status(handle, out_ptr, out_len) -> len`: a one-line UTF-8
    /// report of the undo ring: how many steps back are available, and what
    /// the last restore could not undo. Needs the display handle (M8).
    pub const UNDO_STATUS: u64 = 22;
    /// `cfg_diff(root, out_ptr, out_len) -> len`: what the configuration
    /// layer changes in `/etc` (M10), one line per path: `A` added, `M`
    /// modified, `D` removed, a space, the path relative to `/etc`. Needs a
    /// namespace root handle with `READ`.
    pub const CFG_DIFF: u64 = 23;
    /// `launch(display, app_ptr, app_len) -> window`: start desktop app
    /// `app` (one of [`super::keys::APPS`]) in the desktop session, in a
    /// new window; returns the window number (U4). Only the compositor can:
    /// it needs the display handle with `WRITE`.
    pub const LAUNCH: u64 = 24;
    /// `pty_spawn(cmd_ptr, cmd_len, size, notify) -> master`: start the
    /// program `cmd` names (`path args...`) in the caller's session on a
    /// new pseudo-terminal of `size & 0xFFFF` columns and `size >> 16`
    /// rows, and return a handle to the pty's master end, `READ | WRITE`
    /// (U5). A native program gets the slave end as its console handle; a
    /// Linux program gets it as descriptors 0, 1, 2 and controlling
    /// terminal, with `TERM=xterm-256color`. Reading the master never
    /// blocks: `Again` when nothing is waiting, 0 once the program's side
    /// is closed. Pipe `notify` gets [`super::keys::PTY_READY`] whenever
    /// output arrives for an empty master and when the program's side
    /// closes, so the app can block on that pipe.
    pub const PTY_SPAWN: u64 = 25;
    /// `pty_size(master, size)`: the pty's window size changed (`size` as
    /// for [`PTY_SPAWN`]); its foreground process group gets `SIGWINCH`.
    pub const PTY_SIZE: u64 = 26;
    /// `hw_report(out_ptr, out_len) -> len` (M13a): the hardware report,
    /// UTF-8, one `key: value` per line (CPU, memory, firmware, ACPI,
    /// disks, USB devices); the full length is returned.
    pub const HW_REPORT: u64 = 27;
    /// `install(op, disk, out_ptr, out_len) -> len` (M13b): op 0 lists the
    /// disks, one line each; op 1 installs Jako on all of disk `disk`
    /// (erasing it) and gives the steps, the last line `done: ...` or
    /// `error: ...`. The full length of the text is returned.
    pub const INSTALL: u64 = 28;
}

/// Handles every new process starts with.
pub mod handles {
    use super::Handle;
    /// Console output (`WRITE`).
    pub const CONSOLE: Handle = Handle(0);
    /// Root directory of the initial filesystem (`READ`).
    pub const ROOT: Handle = Handle(1);
    /// The writable RAM filesystem mounted at `/tmp` (`READ | WRITE`).
    pub const TMP: Handle = Handle(2);
    /// The display (`WRITE`). Only the compositor gets it (M8c).
    pub const DISPLAY: Handle = Handle(3);
}

/// `sys::DISPLAY` operations (M8c). Pixels are 32-bit `0x00RRGGBB`.
pub mod display {
    /// `info() -> (width << 32) | height` of the screen in pixels.
    pub const INFO: u64 = 0;
    /// `present(ptr, stride_px, rect)`: copy pixels from the caller's
    /// memory to the screen rectangle `rect`. `ptr` points at the pixel
    /// for the rectangle's top-left corner; rows are `stride_px` pixels
    /// apart (at least the rectangle's width), or 0 to repeat one row (a
    /// solid fill). `rect` packs `x | y << 16 | w << 32 | h << 48`.
    pub const PRESENT: u64 = 1;
    /// `volatile(rect)`: declare a screen rectangle whose pixels change with
    /// time alone (a clock, the undo status). Screen comparisons skip it.
    pub const VOLATILE: u64 = 2;

    /// Pack a rectangle for [`PRESENT`] / [`VOLATILE`].
    pub const fn rect(x: u16, y: u16, w: u16, h: u16) -> u64 {
        x as u64 | (y as u64) << 16 | (w as u64) << 32 | (h as u64) << 48
    }

    /// Unpack a rectangle: `(x, y, w, h)`.
    pub const fn unrect(r: u64) -> (u16, u16, u16, u16) {
        (
            r as u16,
            (r >> 16) as u16,
            (r >> 32) as u16,
            (r >> 48) as u16,
        )
    }
}

/// Input events of the desktop session (M8c). The kernel writes them into
/// the compositor's pipe [`keys::WM_PIPE`] as 4-byte records:
/// `[keys::EVENT, 0, code lo, code hi]`.
pub mod keys {
    /// The name of the compositor's pipe.
    pub const WM_PIPE: &str = "wm";
    /// The first byte of a kernel-written event record.
    pub const EVENT: u8 = 0xFF;
    /// Size of an event record.
    pub const EVENT_LEN: usize = 4;
    /// First byte of a pointer record on the `wm` pipe (U2):
    /// `[POINTER, buttons, dx lo, dx hi, dy lo, dy hi]`, a relative move in
    /// pixels (`dy` grows downwards) with the buttons now held (bit 0
    /// left, bit 1 right, bit 2 middle).
    pub const POINTER: u8 = 0xFE;
    /// Length of a pointer record.
    pub const POINTER_LEN: usize = 6;
    /// Enter.
    pub const ENTER: u16 = 10;
    /// Backspace.
    pub const BACKSPACE: u16 = 8;
    /// Tab (the compositor moves the focus).
    pub const TAB: u16 = 9;
    /// Escape.
    pub const ESCAPE: u16 = 27;
    /// Not a key: the screen must be redrawn from the compositor's state
    /// (sent after an undo restore, ARCHITECTURE §14 rule 3).
    pub const REDRAW: u16 = 0xF000;
    /// Not a key: one second passed (the clock widget).
    pub const TICK: u16 = 0xF001;
    /// The undo hotkey (F12). The kernel consumes it; apps never see it.
    pub const UNDO: u16 = 0xF00C;
    /// The compositor asks a client to close its window (its close box,
    /// U3).
    pub const CLOSE: u16 = 0xF00D;
    /// Switch to workspace 1..=4 (F1..F4, U3): `WORKSPACE + n - 1`.
    pub const WORKSPACE: u16 = 0xF010;
    /// Start app `n` of [`APPS`] (F5, F6, F7, U4, U5): `LAUNCH + n`.
    pub const LAUNCH: u16 = 0xF020;
    /// The apps the compositor can start: `(name, image)`.
    pub const APPS: &[(&str, &str)] = &[
        ("files", "/bin/jfiles"),
        ("settings", "/bin/jsettings"),
        ("terminal", "/bin/jterm"),
    ];
    /// Cursor up (U5).
    pub const UP: u16 = 0xF030;
    /// Cursor down.
    pub const DOWN: u16 = 0xF031;
    /// Cursor left.
    pub const LEFT: u16 = 0xF032;
    /// Cursor right.
    pub const RIGHT: u16 = 0xF033;
    /// Home.
    pub const HOME: u16 = 0xF034;
    /// End.
    pub const END: u16 = 0xF035;
    /// Page up.
    pub const PAGE_UP: u16 = 0xF036;
    /// Page down.
    pub const PAGE_DOWN: u16 = 0xF037;
    /// Insert.
    pub const INSERT: u16 = 0xF038;
    /// Delete.
    pub const DELETE: u16 = 0xF039;
    /// F8 to F11 (U5): `F8 + n`. F1 to F7 and F12 belong to the desktop.
    pub const F8: u16 = 0xF040;
    /// Not a key: the window's content area is now `cols` × `rows`
    /// character cells (U5). Sent only to a window showing a cell grid,
    /// followed by two more codes: `cols`, then `rows`.
    pub const RESIZE: u16 = 0xF00E;
    /// Not a key: the kernel tells a terminal app that its pty has output
    /// waiting, or that the program's side closed (U5, `sys::PTY_SPAWN`).
    pub const PTY_READY: u16 = 0xF00F;
    /// Modifier bits a key code carries (U5): a code is a base key (a
    /// character below 0x80, or one of the codes above) or'ed with these.
    /// Shift is only added to keys it doesn't already change (Tab, Enter,
    /// the cursor and editing keys).
    pub const SHIFT: u16 = 0x0100;
    /// Control held.
    pub const CTRL: u16 = 0x0200;
    /// Alt held.
    pub const ALT: u16 = 0x0400;
    /// All modifier bits.
    pub const MODS: u16 = SHIFT | CTRL | ALT;

    /// `code` without its modifier bits, and the bits.
    pub const fn split(code: u16) -> (u16, u16) {
        (code & !MODS, code & MODS)
    }
}

/// Process exit codes with a fixed meaning.
pub mod exit {
    /// The WebAssembly runtime could not start (bad arguments, missing runtime state).
    pub const RUNTIME_ERROR: u64 = 125;
    /// The module could not be loaded, validated or linked.
    pub const BAD_MODULE: u64 = 126;
    /// The module trapped (e.g. `unreachable`, out-of-bounds access).
    pub const TRAP: u64 = 134;
    /// The module used up its fuel (instruction budget).
    pub const OUT_OF_FUEL: u64 = 137;
}

/// `open` flags.
pub mod open_flags {
    /// The target must be a directory.
    pub const DIRECTORY: u64 = 1 << 0;
    /// Open for writing. Needs `WRITE` on the directory handle (else
    /// `Perm`); rejected on read-only filesystems with `ReadOnly`. The new
    /// handle gets `READ | WRITE`.
    pub const WRITE: u64 = 1 << 1;
    /// Create if missing (a directory if `DIRECTORY` is also set). Implies
    /// `WRITE` for the access check.
    pub const CREATE: u64 = 1 << 2;
    /// Truncate to length 0. Implies `WRITE` for the access check.
    pub const TRUNCATE: u64 = 1 << 3;
    /// With `CREATE`: fail with `Exist` if the name exists.
    pub const EXCLUSIVE: u64 = 1 << 4;
}

/// Error codes returned (negated) by system calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u16)]
pub enum Errno {
    /// No such system call.
    NoSys = 1,
    /// Invalid argument.
    Inval = 2,
    /// Bad user address.
    Fault = 3,
    /// Out of memory.
    NoMem = 4,
    /// The handle lacks the required rights.
    Perm = 5,
    /// The handle does not exist (or was revoked).
    BadHandle = 6,
    /// A quota (e.g. the speculative memory pool) is exhausted.
    OutOfQuota = 7,
    /// No such file or directory.
    NoEnt = 8,
    /// A path component is not a directory.
    NotDir = 9,
    /// The target is a directory.
    IsDir = 10,
    /// The filesystem is read-only.
    ReadOnly = 11,
    /// A path or name is too long.
    NameTooLong = 12,
    /// The path would leave the directory the handle grants (`..` above it).
    NotCapable = 13,
    /// The output buffer is too small.
    Range = 14,
    /// The name already exists.
    Exist = 15,
    /// The directory is not empty.
    NotEmpty = 16,
    /// The filesystem is full (its size or inode cap).
    NoSpace = 17,
    /// Try again later (a pipe has no room for the whole message).
    Again = 18,
    /// Too many symbolic links were followed resolving a path (M10).
    Loop = 19,
}

impl Errno {
    const ALL: [Errno; 19] = [
        Errno::NoSys,
        Errno::Inval,
        Errno::Fault,
        Errno::NoMem,
        Errno::Perm,
        Errno::BadHandle,
        Errno::OutOfQuota,
        Errno::NoEnt,
        Errno::NotDir,
        Errno::IsDir,
        Errno::ReadOnly,
        Errno::NameTooLong,
        Errno::NotCapable,
        Errno::Range,
        Errno::Exist,
        Errno::NotEmpty,
        Errno::NoSpace,
        Errno::Again,
        Errno::Loop,
    ];

    /// The value placed in `rax`: `-(errno)` as a two's-complement u64.
    pub const fn to_return(self) -> u64 {
        (-(self as i64)) as u64
    }

    /// Decode a raw return value; `None` if it is a success value.
    pub fn from_return(raw: u64) -> Option<Self> {
        let code = -(raw as i64);
        Self::ALL.iter().copied().find(|e| *e as i64 == code)
    }

    /// Split a raw return value into `Ok(value)` or `Err(errno)`.
    pub fn result(raw: u64) -> Result<u64, Self> {
        match Self::from_return(raw) {
            Some(e) => Err(e),
            None => Ok(raw),
        }
    }
}

/// A process-local handle (index into the process's handle table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Handle(pub u32);

/// Rights carried by a handle. A handle can only lose rights, never gain them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Rights(pub u32);

impl Rights {
    /// No rights.
    pub const NONE: Self = Self(0);
    /// Read data / state.
    pub const READ: Self = Self(1 << 0);
    /// Modify data / state.
    pub const WRITE: Self = Self(1 << 1);
    /// Execute / map executable.
    pub const EXEC: Self = Self(1 << 2);
    /// Map into an address space.
    pub const MAP: Self = Self(1 << 3);
    /// Send on an IPC endpoint.
    pub const SEND: Self = Self(1 << 4);
    /// Receive on an IPC endpoint.
    pub const RECV: Self = Self(1 << 5);
    /// Duplicate the handle.
    pub const DUP: Self = Self(1 << 6);
    /// Transfer the handle to another process.
    pub const TRANSFER: Self = Self(1 << 7);
    /// Rights a speculative branch must never hold (ARCHITECTURE §8).
    pub const EFFECTFUL: Self = Self(Self::WRITE.0 | Self::SEND.0 | Self::TRANSFER.0);

    /// Union.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// Rights in `self` that are not in `other`.
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
    /// Whether every right in `other` is present.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Kind of filesystem object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FileKind {
    /// Regular file.
    Regular = 1,
    /// Directory.
    Directory = 2,
    /// Character device (the console, `/dev/null`, ...).
    CharDevice = 3,
    /// Symbolic link (M10).
    Symlink = 4,
}

impl FileKind {
    /// Decode from the wire byte.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Regular),
            2 => Some(Self::Directory),
            3 => Some(Self::CharDevice),
            4 => Some(Self::Symlink),
            _ => None,
        }
    }
}

/// Clocks for `sys::CLOCK`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
pub enum ClockId {
    /// Time since boot. Never goes backwards.
    Monotonic = 0,
    /// Wall-clock time. Until Jako reads an RTC, this equals `Monotonic`.
    Realtime = 1,
}

/// File metadata, as written by `sys::STAT` / `sys::FSTAT`. Wire size: [`Stat::SIZE`] bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// Object kind.
    pub kind: FileKind,
    /// Inode number (unique within the filesystem).
    pub ino: u64,
    /// Size in bytes (0 for directories and devices).
    pub size: u64,
    /// Version counter, bumped on every change (ARCHITECTURE §6). Read-only
    /// objects keep their initial version.
    pub version: u64,
}

impl Stat {
    /// Encoded size.
    pub const SIZE: usize = 32;

    /// Little-endian layout: kind u8, 7 padding bytes, ino u64, size u64, version u64.
    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0] = self.kind as u8;
        out[8..16].copy_from_slice(&self.ino.to_le_bytes());
        out[16..24].copy_from_slice(&self.size.to_le_bytes());
        out[24..32].copy_from_slice(&self.version.to_le_bytes());
        out
    }

    /// Decode; `None` if too short or the kind is unknown.
    pub fn decode(b: &[u8]) -> Option<Self> {
        Some(Self {
            kind: FileKind::from_u8(*b.first()?)?,
            ino: u64_at(b, 8)?,
            size: u64_at(b, 16)?,
            version: u64_at(b, 24)?,
        })
    }
}

/// Header of one directory entry written by `sys::READDIR`; the name bytes
/// (UTF-8, no terminator) follow directly. Wire size: [`DirEntryHeader::SIZE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirEntryHeader {
    /// Inode number.
    pub ino: u64,
    /// Object kind.
    pub kind: FileKind,
    /// Length of the name that follows.
    pub name_len: u16,
}

impl DirEntryHeader {
    /// Encoded size.
    pub const SIZE: usize = 16;

    /// Little-endian layout: ino u64, kind u8, 1 padding byte, name_len u16, 4 padding bytes.
    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.ino.to_le_bytes());
        out[8] = self.kind as u8;
        out[10..12].copy_from_slice(&self.name_len.to_le_bytes());
        out
    }

    /// Decode; `None` if too short or the kind is unknown.
    pub fn decode(b: &[u8]) -> Option<Self> {
        let len = b.get(10..12)?;
        Some(Self {
            ino: u64_at(b, 0)?,
            kind: FileKind::from_u8(*b.get(8)?)?,
            name_len: u16::from_le_bytes([len[0], len[1]]),
        })
    }
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    let s = b.get(at..at + 8)?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Some(u64::from_le_bytes(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_roundtrip() {
        for e in Errno::ALL {
            assert_eq!(Errno::from_return(e.to_return()), Some(e));
            assert_eq!(Errno::result(e.to_return()), Err(e));
        }
        assert_eq!(Errno::from_return(0), None);
        assert_eq!(Errno::result(42), Ok(42));
    }

    #[test]
    fn errno_numbers_are_stable() {
        // These values are ABI; changing one breaks every compiled program.
        assert_eq!(Errno::NoEnt as u16, 8);
        assert_eq!(Errno::NotCapable as u16, 13);
        assert_eq!(Errno::NoEnt.to_return(), (-8i64) as u64);
        assert_eq!(Errno::Again as u16, 18);
    }

    #[test]
    fn display_rects_roundtrip() {
        let r = display::rect(1, 2, 640, 480);
        assert_eq!(display::unrect(r), (1, 2, 640, 480));
        assert_eq!(
            display::unrect(display::rect(u16::MAX, 0, 0, u16::MAX)),
            (u16::MAX, 0, 0, u16::MAX)
        );
    }

    #[test]
    fn rights_algebra() {
        let rw = Rights::READ.with(Rights::WRITE);
        assert!(rw.contains(Rights::READ));
        assert!(!rw.without(Rights::EFFECTFUL).contains(Rights::WRITE));
        assert!(rw.without(Rights::EFFECTFUL).contains(Rights::READ));
    }

    #[test]
    fn wire_structs_roundtrip() {
        let s = Stat {
            kind: FileKind::Regular,
            ino: 7,
            size: 1234,
            version: 1,
        };
        assert_eq!(Stat::decode(&s.encode()), Some(s));
        assert_eq!(Stat::decode(&[0u8; 31]), None);
        let d = DirEntryHeader {
            ino: 9,
            kind: FileKind::Directory,
            name_len: 300,
        };
        assert_eq!(DirEntryHeader::decode(&d.encode()), Some(d));
    }
}
