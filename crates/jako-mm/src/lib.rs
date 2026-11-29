// SPDX-License-Identifier: GPL-2.0-only
//! Portable memory-management algorithms: physical frame allocation (later: COW refcounts, speculative quota pools).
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

pub use frame::{BitmapFrameAllocator, FrameError, Pfn};

/// Size of a base page / physical frame.
pub const PAGE_SIZE: u64 = 4096;
