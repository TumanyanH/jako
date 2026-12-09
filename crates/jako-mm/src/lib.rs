// SPDX-License-Identifier: GPL-2.0-only
//! Portable memory-management algorithms: the buddy frame allocator with
//! per-frame metadata (COW refcounts, owners), and speculative quota pools.
//!
//! Everything here is safe Rust over plain slices. The frame layer
//! (`jako-arch-*`) supplies the backing memory and does the unsafe parts.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

pub mod buddy;
pub mod frame;
pub mod quota;

pub use buddy::{BuddyFrameAllocator, FrameMeta, META_BYTES, Owner, RefcountError};
pub use frame::{FrameError, Pfn};
pub use quota::{DomainId, QuotaError, QuotaPool, QuotaScope};

/// Size of a base page / physical frame.
pub const PAGE_SIZE: u64 = 4096;
