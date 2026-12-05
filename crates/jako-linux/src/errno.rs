// SPDX-License-Identifier: GPL-2.0-only
//! Linux error numbers (x86_64) and the mapping from Jako's own errors.
//!
//! A Linux system call returns `-errno` in `rax` on failure.

use jako_abi::Errno;

/// Operation not permitted.
pub const EPERM: i32 = 1;
/// No such file or directory.
pub const ENOENT: i32 = 2;
/// No such process.
pub const ESRCH: i32 = 3;
/// Bad file descriptor.
pub const EBADF: i32 = 9;
/// No child processes.
pub const ECHILD: i32 = 10;
/// Interrupted system call.
pub const EINTR: i32 = 4;
/// I/O error (a hung-up terminal).
pub const EIO: i32 = 5;
/// No such device (no controlling terminal).
pub const ENXIO: i32 = 6;
/// Timed out.
pub const ETIMEDOUT: i32 = 110;
/// Argument list too long.
pub const E2BIG: i32 = 7;
/// Exec format error.
pub const ENOEXEC: i32 = 8;
/// Accessing a corrupted shared library.
pub const ELIBBAD: i32 = 80;
/// Try again.
pub const EAGAIN: i32 = 11;
/// Too many levels of symbolic links.
pub const ELOOP: i32 = 40;
/// Out of memory.
pub const ENOMEM: i32 = 12;
/// Permission denied.
pub const EACCES: i32 = 13;
/// Bad address.
pub const EFAULT: i32 = 14;
/// Device or resource busy.
pub const EBUSY: i32 = 16;
/// File exists.
pub const EEXIST: i32 = 17;
/// Cross-device link.
pub const EXDEV: i32 = 18;
/// No such device.
pub const ENODEV: i32 = 19;
/// Not a directory.
pub const ENOTDIR: i32 = 20;
/// Is a directory.
pub const EISDIR: i32 = 21;
/// Invalid argument.
pub const EINVAL: i32 = 22;
/// Too many open files.
pub const EMFILE: i32 = 24;
/// Not a terminal.
pub const ENOTTY: i32 = 25;
/// No space left on device.
pub const ENOSPC: i32 = 28;
/// Illegal seek.
pub const ESPIPE: i32 = 29;
/// Read-only filesystem.
pub const EROFS: i32 = 30;
/// Broken pipe.
pub const EPIPE: i32 = 32;
/// Result out of range.
pub const ERANGE: i32 = 34;
/// File name too long.
pub const ENAMETOOLONG: i32 = 36;
/// Function not implemented.
pub const ENOSYS: i32 = 38;
/// Directory not empty.
pub const ENOTEMPTY: i32 = 39;

/// The Linux errno for a Jako error.
///
/// Capability failures (`Perm`, `NotCapable`) become `EACCES`: to a Linux
/// program, a missing right looks like a permission check that failed.
pub const fn from_jako(e: Errno) -> i32 {
    match e {
        Errno::NoSys => ENOSYS,
        Errno::Inval => EINVAL,
        Errno::Fault => EFAULT,
        Errno::NoMem | Errno::OutOfQuota => ENOMEM,
        Errno::Perm | Errno::NotCapable => EACCES,
        Errno::BadHandle => EBADF,
        Errno::NoEnt => ENOENT,
        Errno::NotDir => ENOTDIR,
        Errno::IsDir => EISDIR,
        Errno::ReadOnly => EROFS,
        Errno::NameTooLong => ENAMETOOLONG,
        Errno::Range => ERANGE,
        Errno::Exist => EEXIST,
        Errno::NotEmpty => ENOTEMPTY,
        Errno::NoSpace => ENOSPC,
        Errno::Again => EAGAIN,
        Errno::Loop => ELOOP,
    }
}

/// `-errno` as the 64-bit value a system call leaves in `rax`.
pub const fn to_return(errno: i32) -> u64 {
    (-(errno as i64)) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn returns_are_negative() {
        assert_eq!(to_return(ENOENT) as i64, -2);
        assert_eq!(to_return(ENOSYS) as i64, -38);
    }

    #[test]
    fn maps_jako_errors() {
        assert_eq!(from_jako(Errno::NoEnt), ENOENT);
        assert_eq!(from_jako(Errno::ReadOnly), EROFS);
        assert_eq!(from_jako(Errno::NotCapable), EACCES);
        assert_eq!(from_jako(Errno::BadHandle), EBADF);
    }
}
