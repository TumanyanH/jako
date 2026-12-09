// SPDX-License-Identifier: GPL-2.0-only
//! Portable kernel core policy: scheduler classes and run queues, capability handle tables, ELF validation.
//!
//! Pure policy and bookkeeping. The kernel crate wires these to the frame
//! layer (context switches, timers), so everything here is host-testable.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod cap;
pub mod elf;
pub mod sched;
pub mod smp;
pub mod time;
