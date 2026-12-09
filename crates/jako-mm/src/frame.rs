// SPDX-License-Identifier: GPL-2.0-only
//! Physical frame numbers and frame-allocator errors. The allocator itself
//! is [`crate::buddy`] (ADR-0023).

use core::fmt;

/// Physical frame number (physical address / 4096).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pfn(pub u64);

impl Pfn {
    /// Frame containing physical address `addr`.
    pub const fn containing(addr: u64) -> Self {
        Self(addr / crate::PAGE_SIZE)
    }

    /// Physical address of the first byte of this frame.
    pub const fn addr(self) -> u64 {
        self.0 * crate::PAGE_SIZE
    }
}

impl fmt::Debug for Pfn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pfn({:#x})", self.addr())
    }
}

/// Errors from the frame allocator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The range extends past the frames the allocator manages.
    OutOfRange,
    /// A frame being freed was not allocated (double free).
    NotAllocated,
    /// A frame is still in use: referenced, or allocated where free or
    /// reserved frames were expected.
    InUse,
    /// `count` was zero.
    InvalidArgument,
    /// The metadata table is too small for the requested frame count.
    TableTooSmall,
}
