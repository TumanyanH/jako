// SPDX-License-Identifier: GPL-2.0-only
//! WebAssembly runtime adapter: engine wrapper with fuel metering and snapshot-able instances.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
