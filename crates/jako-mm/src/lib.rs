// SPDX-License-Identifier: GPL-2.0-only
//! Portable memory-management algorithms: frame allocation, COW refcounts, speculative quota pools.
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

pub mod frame;
pub mod quota;
pub mod refcount;

pub use frame::{BitmapFrameAllocator, FrameError, Pfn};
pub use quota::{DomainId, QuotaError, QuotaPool, QuotaScope};
pub use refcount::{FrameRefcounts, RefcountError};

/// Size of a base page / physical frame.
pub const PAGE_SIZE: u64 = 4096;
