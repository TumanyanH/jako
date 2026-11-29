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
}

impl Errno {
    const ALL: [Errno; 17] = [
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
    /// Character device (the console).
    CharDevice = 3,
}

impl FileKind {
    /// Decode from the wire byte.
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(Self::Regular),
            2 => Some(Self::Directory),
            3 => Some(Self::CharDevice),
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
