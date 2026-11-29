// SPDX-License-Identifier: GPL-2.0-only
//! Install-time WebAssembly analyzer: syscall-site discovery, effect classification and program-slice extraction.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
