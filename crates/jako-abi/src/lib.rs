// SPDX-License-Identifier: MIT OR Apache-2.0
//! Stable kernel/user ABI: syscall numbers, error codes, handle and rights types shared by kernel and apps.
//!
//! Calling convention (x86_64): number in `rax`, arguments in `rdi`, `rsi`,
//! `rdx`, `r10`, `r8`, `r9`. The kernel returns a value >= 0 in `rax`, or
//! `-(errno)` on failure. `rcx` and `r11` are clobbered by `syscall`.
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
}

/// Error codes returned (negated) by system calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
}

impl Errno {
    /// The value placed in `rax`: `-(errno)` as a two's-complement u64.
    pub const fn to_return(self) -> u64 {
        (-(self as i64)) as u64
    }

    /// Decode a raw return value; `None` if it is a success value.
    pub const fn from_return(raw: u64) -> Option<Self> {
        Some(match -(raw as i64) {
            1 => Self::NoSys,
            2 => Self::Inval,
            3 => Self::Fault,
            4 => Self::NoMem,
            5 => Self::Perm,
            6 => Self::BadHandle,
            7 => Self::OutOfQuota,
            _ => return None,
        })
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errno_roundtrip() {
        for e in [
            Errno::NoSys,
            Errno::Inval,
            Errno::Fault,
            Errno::NoMem,
            Errno::Perm,
            Errno::BadHandle,
            Errno::OutOfQuota,
        ] {
            assert_eq!(Errno::from_return(e.to_return()), Some(e));
        }
        assert_eq!(Errno::from_return(0), None);
        assert_eq!(Errno::from_return(42), None);
    }

    #[test]
    fn rights_algebra() {
        let rw = Rights::READ.with(Rights::WRITE);
        assert!(rw.contains(Rights::READ));
        assert!(!rw.without(Rights::EFFECTFUL).contains(Rights::WRITE));
        assert!(rw.without(Rights::EFFECTFUL).contains(Rights::READ));
    }
}
