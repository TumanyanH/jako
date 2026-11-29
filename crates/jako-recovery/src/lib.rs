// SPDX-License-Identifier: GPL-2.0-only
//! Deterministic recovery: explicit state machines and fallible arenas.
//!
//! - [`state`]: the speculative-branch state machine. Every transition is
//!   checked, and an invalid one is an error value, never a silent no-op.
//! - [`arena`]: a byte arena with a hard cap. Allocation fails with an error
//!   (`Full`, `Oom`) instead of panicking, so a branch that runs out of
//!   memory is aborted and the kernel carries on.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod arena;
pub mod state;

pub use arena::{Arena, ArenaError, Span};
pub use state::{BranchState, Event, InvalidTransition};
