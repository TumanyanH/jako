// SPDX-License-Identifier: GPL-2.0-only
//! Speculation engine: branch admission, copy-on-write sandboxes, read-set validation, commit and rollback.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
