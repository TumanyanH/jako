// SPDX-License-Identifier: GPL-2.0-only
//! Flag constants and the binary layouts Linux x86_64 user space reads.

use alloc::vec::Vec;

/// `open` flags.
pub mod o {
    /// Access mode mask.
    pub const ACCMODE: u64 = 0o3;
    /// Read only.
    pub const RDONLY: u64 = 0o0;
    /// Write only.
    pub const WRONLY: u64 = 0o1;
    /// Read and write.
    pub const RDWR: u64 = 0o2;
    /// Create if missing.
    pub const CREAT: u64 = 0o100;
    /// With `CREAT`: fail if it exists.
    pub const EXCL: u64 = 0o200;
    /// Don't make it the controlling terminal.
    pub const NOCTTY: u64 = 0o400;
    /// Truncate.
    pub const TRUNC: u64 = 0o1000;
    /// Append on every write.
    pub const APPEND: u64 = 0o2000;
    /// Non-blocking.
    pub const NONBLOCK: u64 = 0o4000;
    /// Large-file (a no-op on 64-bit).
    pub const LARGEFILE: u64 = 0o100000;
    /// Must be a directory.
    pub const DIRECTORY: u64 = 0o200000;
    /// Don't follow a final symlink (there are none).
    pub const NOFOLLOW: u64 = 0o400000;
    /// Close on `execve`.
    pub const CLOEXEC: u64 = 0o2000000;
    /// A location-only descriptor.
    pub const PATH: u64 = 0o10000000;
}

/// `*at` arguments.
pub mod at {
    /// The working directory as `dirfd`.
    pub const FDCWD: i32 = -100;
    /// Don't follow a final symlink.
    pub const SYMLINK_NOFOLLOW: u64 = 0x100;
    /// `unlinkat`: remove a directory.
    pub const REMOVEDIR: u64 = 0x200;
    /// `faccessat`: check with the effective ids.
    pub const EACCESS: u64 = 0x200;
    /// Operate on `dirfd` itself when the path is empty.
    pub const EMPTY_PATH: u64 = 0x1000;
}

/// `mmap` and `mprotect`.
pub mod mm {
    /// Readable.
    pub const PROT_READ: u64 = 1;
    /// Writable.
    pub const PROT_WRITE: u64 = 2;
    /// Executable.
    pub const PROT_EXEC: u64 = 4;
    /// Shared with other mappings of the object.
    pub const MAP_SHARED: u64 = 0x01;
    /// Private copy on write.
    pub const MAP_PRIVATE: u64 = 0x02;
    /// Exactly at `addr`, replacing what is there.
    pub const MAP_FIXED: u64 = 0x10;
    /// Not backed by a file.
    pub const MAP_ANONYMOUS: u64 = 0x20;
    /// Exactly at `addr`, failing if anything is there.
    pub const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
}

/// `fcntl` commands.
pub mod f {
    /// Duplicate to the lowest free fd ≥ arg.
    pub const DUPFD: u64 = 0;
    /// Get the descriptor flags.
    pub const GETFD: u64 = 1;
    /// Set the descriptor flags.
    pub const SETFD: u64 = 2;
    /// Get the status flags.
    pub const GETFL: u64 = 3;
    /// Set the status flags.
    pub const SETFL: u64 = 4;
    /// `DUPFD` with close-on-exec.
    pub const DUPFD_CLOEXEC: u64 = 1030;
    /// The close-on-exec descriptor flag.
    pub const FD_CLOEXEC: u64 = 1;
}

/// File type bits of `st_mode`.
pub mod mode {
    /// Directory.
    pub const DIR: u32 = 0o040000;
    /// Character device.
    pub const CHR: u32 = 0o020000;
    /// Regular file.
    pub const REG: u32 = 0o100000;
    /// FIFO.
    pub const FIFO: u32 = 0o010000;
    /// Symbolic link.
    pub const LNK: u32 = 0o120000;
}

/// `d_type` values of `linux_dirent64`.
pub mod dt {
    /// FIFO.
    pub const FIFO: u8 = 1;
    /// Character device.
    pub const CHR: u8 = 2;
    /// Directory.
    pub const DIR: u8 = 4;
    /// Regular file.
    pub const REG: u8 = 8;
    /// Symbolic link.
    pub const LNK: u8 = 10;
}

/// `arch_prctl` codes.
pub mod arch_prctl {
    /// Set the GS base.
    pub const SET_GS: u64 = 0x1001;
    /// Set the FS base (the thread pointer).
    pub const SET_FS: u64 = 0x1002;
    /// Get the FS base.
    pub const GET_FS: u64 = 0x1003;
    /// Get the GS base.
    pub const GET_GS: u64 = 0x1004;
}

/// Terminal `ioctl` requests.
pub mod ioctl {
    /// Get the terminal attributes.
    pub const TCGETS: u64 = 0x5401;
    /// Get the window size.
    pub const TIOCGWINSZ: u64 = 0x5413;
}

/// Resource numbers for `getrlimit` / `prlimit64`.
pub mod rlimit {
    /// Stack size.
    pub const STACK: u64 = 3;
    /// Open files.
    pub const NOFILE: u64 = 7;
    /// No limit.
    pub const INFINITY: u64 = u64::MAX;
}

/// Clock ids.
pub mod clock {
    /// Wall-clock time.
    pub const REALTIME: u64 = 0;
    /// Monotonic time.
    pub const MONOTONIC: u64 = 1;
    /// CPU time of the process.
    pub const PROCESS_CPUTIME_ID: u64 = 2;
    /// CPU time of the thread.
    pub const THREAD_CPUTIME_ID: u64 = 3;
    /// Monotonic, including suspend.
    pub const MONOTONIC_RAW: u64 = 4;
    /// Coarse wall-clock time.
    pub const REALTIME_COARSE: u64 = 5;
    /// Coarse monotonic time.
    pub const MONOTONIC_COARSE: u64 = 6;
    /// Monotonic, including suspend.
    pub const BOOTTIME: u64 = 7;
}

/// `struct stat` as `fstat` and friends write it (144 bytes on x86_64).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stat {
    /// Device id.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
    /// Hard links.
    pub nlink: u64,
    /// Type and permission bits.
    pub mode: u32,
    /// Owner.
    pub uid: u32,
    /// Group.
    pub gid: u32,
    /// Device id, for device files.
    pub rdev: u64,
    /// Size in bytes.
    pub size: u64,
    /// Preferred I/O size.
    pub blksize: u64,
    /// 512-byte blocks allocated.
    pub blocks: u64,
    /// Modification time in nanoseconds (also used for access and change).
    pub mtime_ns: u64,
}

impl Stat {
    /// Encoded size.
    pub const SIZE: usize = 144;

    /// The x86_64 layout.
    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut b = [0u8; Self::SIZE];
        let mut put = |at: usize, v: &[u8]| {
            if let Some(dst) = b.get_mut(at..at + v.len()) {
                dst.copy_from_slice(v);
            }
        };
        put(0, &self.dev.to_le_bytes());
        put(8, &self.ino.to_le_bytes());
        put(16, &self.nlink.to_le_bytes());
        put(24, &self.mode.to_le_bytes());
        put(28, &self.uid.to_le_bytes());
        put(32, &self.gid.to_le_bytes());
        put(40, &self.rdev.to_le_bytes());
        put(48, &self.size.to_le_bytes());
        put(56, &self.blksize.to_le_bytes());
        put(64, &self.blocks.to_le_bytes());
        let (sec, nsec) = (self.mtime_ns / 1_000_000_000, self.mtime_ns % 1_000_000_000);
        for at in [72, 88, 104] {
            put(at, &sec.to_le_bytes());
            put(at + 8, &nsec.to_le_bytes());
        }
        b
    }
}

/// Append one `linux_dirent64` record to `out`: `d_ino`, `d_off` (the
/// position after this entry), `d_reclen`, `d_type` and the NUL-terminated
/// name, padded to 8 bytes. Returns `false` (and appends nothing) if it
/// would make `out` longer than `limit`.
pub fn push_dirent64(
    out: &mut Vec<u8>,
    limit: usize,
    ino: u64,
    next: u64,
    kind: u8,
    name: &[u8],
) -> bool {
    let reclen = (19 + name.len() + 1).next_multiple_of(8);
    if out.len() + reclen > limit || reclen > usize::from(u16::MAX) {
        return false;
    }
    let start = out.len();
    out.extend_from_slice(&ino.to_le_bytes());
    out.extend_from_slice(&next.to_le_bytes());
    out.extend_from_slice(&(reclen as u16).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(name);
    out.resize(start + reclen, 0);
    true
}

/// `struct utsname`: six NUL-padded 65-byte fields.
pub fn utsname(fields: [&str; 6]) -> [u8; 390] {
    let mut b = [0u8; 390];
    for (i, f) in fields.iter().enumerate() {
        let n = f.len().min(64);
        if let (Some(dst), Some(src)) = (b.get_mut(i * 65..i * 65 + n), f.as_bytes().get(..n)) {
            dst.copy_from_slice(src);
        }
    }
    b
}

/// A `struct timespec` (or, with microseconds, `struct timeval`).
pub fn timespec(ns: u64, unit: u64) -> [u8; 16] {
    let mut b = [0u8; 16];
    let (sec, sub) = (ns / 1_000_000_000, (ns % 1_000_000_000) / unit);
    b[..8].copy_from_slice(&sec.to_le_bytes());
    b[8..].copy_from_slice(&sub.to_le_bytes());
    b
}

/// Nanoseconds in a `struct timespec`, or `None` if it is invalid.
pub fn timespec_ns(b: &[u8; 16]) -> Option<u64> {
    let mut s = [0u8; 8];
    let mut n = [0u8; 8];
    s.copy_from_slice(&b[..8]);
    n.copy_from_slice(&b[8..]);
    let (sec, nsec) = (i64::from_le_bytes(s), i64::from_le_bytes(n));
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return None;
    }
    (sec as u64)
        .checked_mul(1_000_000_000)?
        .checked_add(nsec as u64)
}

#[cfg(test)]
#[allow(clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn stat_layout() {
        let s = Stat {
            dev: 1,
            ino: 2,
            nlink: 3,
            mode: mode::REG | 0o644,
            uid: 4,
            gid: 5,
            rdev: 6,
            size: 7,
            blksize: 4096,
            blocks: 8,
            mtime_ns: 9_000_000_001,
        };
        let b = s.encode();
        assert_eq!(b[24..28], (0o100644u32).to_le_bytes());
        assert_eq!(b[48..56], 7u64.to_le_bytes());
        assert_eq!(b[88..96], 9u64.to_le_bytes());
        assert_eq!(b[96..104], 1u64.to_le_bytes());
        assert_eq!(b[120..], [0; 24]);
    }

    #[test]
    fn dirent_records_are_padded_and_bounded() {
        let mut out = vec![];
        assert!(push_dirent64(&mut out, 64, 7, 1, dt::REG, b"a"));
        assert_eq!(out.len(), 24);
        assert_eq!(out[16..18], 24u16.to_le_bytes());
        assert_eq!(out[18], dt::REG);
        assert_eq!(&out[19..21], b"a\0");
        assert!(push_dirent64(&mut out, 64, 8, 2, dt::DIR, b"bcdef"));
        assert_eq!(out.len(), 56); // 19 + 5 + 1 = 25, padded to 32
        assert!(!push_dirent64(&mut out, 64, 9, 3, dt::DIR, b"g"));
        assert_eq!(out.len(), 56);
    }

    #[test]
    fn utsname_fields() {
        let u = utsname(["Linux", "jako", "", "", "x86_64", ""]);
        assert_eq!(&u[..6], b"Linux\0");
        assert_eq!(&u[65..70], b"jako\0");
        assert_eq!(&u[260..267], b"x86_64\0");
    }

    #[test]
    fn timespecs() {
        let t = timespec(1_500_000_000, 1);
        assert_eq!(timespec_ns(&t), Some(1_500_000_000));
        let tv = timespec(1_500_000_000, 1000);
        assert_eq!(tv[8..], 500_000u64.to_le_bytes());
        let mut bad = t;
        bad[8..].copy_from_slice(&2_000_000_000u64.to_le_bytes());
        assert_eq!(timespec_ns(&bad), None);
    }
}
