// SPDX-License-Identifier: GPL-2.0-only
//! Deterministic recovery: error taxonomy, explicit state machines, rollback journals and fallible arenas.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
