// SPDX-License-Identifier: GPL-2.0-only
//! Speculation engine (M6): branch admission, read-set validation, commit and
//! abort, for level A (prefetch) and level B (result memoization).
//!
//! The crate is policy and bookkeeping only, in safe `no_std` Rust. The
//! kernel runs the speculative work, supplies object versions through
//! [`Versions`], and serializes calls on an [`Engine`]. The commit protocol is
//! ARCHITECTURE §6.
//!
//! # Branch lifecycle
//! 1. [`Engine::admit`] checks the candidate (below).
//! 2. [`Engine::start`]; the branch records every versioned object it reads
//!    ([`Engine::record_read`]).
//! 3. It parks with its result:
//!    - level B ([`Engine::park`]): the predicted syscall arguments and the
//!      result;
//!    - level A ([`Engine::park_prefetch`]): prefetched objects.
//! 4. When the real request arrives:
//!    - level B: [`Engine::commit`] runs the five checks and either commits
//!      or aborts;
//!    - level A: [`Engine::take_prefetched`] promotes one object at a time,
//!      if its version is unchanged.
//!
//! A committed result is byte-identical to what non-speculative execution
//! would produce at commit time. The host property tests check exactly that.
//!
//! # Admission
//! A candidate is refused unless all of these hold:
//! - speculation is enabled and its domain has not opted out;
//! - the confidence is at least the threshold (ADR-0025);
//! - the operation class is speculable;
//! - the domain is the one allowed to speculate now;
//! - the governor has CPU tokens;
//! - the speculative memory quota has room.
//!
//! # Aborts
//! Every abort carries an [`AbortDetail`] for the kernel. Apps see only
//! per-domain counters of its coarse [`AbortClass`] (ADR-0026).

#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod abort;
pub mod engine;
pub mod governor;
pub mod readset;

pub use abort::{AbortClass, AbortCounters, AbortDetail};
pub use engine::{
    AdmitContext, BranchId, Candidate, Engine, EngineConfig, EngineError, EngineStats, Level,
    Refusal, Request, Trigger,
};
pub use governor::{Governor, GovernorInputs, Thermal};
pub use jako_mm::DomainId;
pub use jako_recovery::BranchState;
pub use readset::{ObjectId, ReadSet, Versions};
