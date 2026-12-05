// SPDX-License-Identifier: GPL-2.0-only
//! The speculative frame pool: a hard cap on memory used by speculation.
//!
//! Speculative branches get frames only from here. The accounting is
//! `jako_mm::QuotaPool`, with a global cap and a per-trust-domain cap. When
//! the pool is exhausted, the caller gets `OutOfQuota` and aborts the branch.

use super::{alloc_zeroed_frame, free_frames, owner, set_owner};
use crate::sync::IrqSpinLock;
use jako_mm::quota::QuotaStats;
use jako_mm::{DomainId, Owner, QuotaError, QuotaPool};

/// Default pool size: 32 MiB (ARCHITECTURE §10, OPEN-07).
pub const DEFAULT_CAP_FRAMES: u64 = 32 * 1024 * 1024 / 4096;
/// Default per-domain share: half the pool.
pub const DEFAULT_DOMAIN_FRAMES: u64 = DEFAULT_CAP_FRAMES / 2;
/// Owner tag of frames handed out by this pool (ADR-0023).
pub const OWNER: Owner = Owner(1);

static POOL: IrqSpinLock<QuotaPool> =
    IrqSpinLock::new(QuotaPool::new(DEFAULT_CAP_FRAMES, DEFAULT_DOMAIN_FRAMES));

/// Why a speculative allocation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpecAllocError {
    /// A quota limit was hit (or too many domains are active).
    Quota(QuotaError),
    /// The quota allowed it, but physical memory is exhausted.
    OutOfMemory,
    /// The frame did not come from this pool.
    NotPoolFrame,
}

/// Allocate one zeroed frame charged to `domain`.
pub fn alloc(domain: DomainId) -> Result<u64, SpecAllocError> {
    POOL.lock()
        .charge(domain, 1)
        .map_err(SpecAllocError::Quota)?;
    match alloc_zeroed_frame() {
        Some(phys) => {
            // The frame was just allocated, so tagging it cannot fail.
            let _ = set_owner(phys, OWNER);
            Ok(phys)
        }
        None => {
            // Undo the charge; it was made a moment ago, so release succeeds.
            let _ = POOL.lock().release(domain, 1);
            Err(SpecAllocError::OutOfMemory)
        }
    }
}

/// Free a frame obtained from [`alloc`] for the same `domain`. A frame that
/// this pool did not hand out is refused, and nothing changes.
pub fn free(domain: DomainId, phys: u64) -> Result<(), SpecAllocError> {
    if owner(phys) != Some(OWNER) {
        return Err(SpecAllocError::NotPoolFrame);
    }
    POOL.lock()
        .release(domain, 1)
        .map_err(SpecAllocError::Quota)?;
    free_frames(phys, 1).map_err(|_| SpecAllocError::OutOfMemory)
}

/// Take a frame from [`alloc`] out of the pool without freeing it: the
/// domain's charge is released and the frame becomes ordinary kernel
/// memory (a commit promotes it into a shared cache). A frame the pool did
/// not hand out is left alone.
pub fn uncharge(domain: DomainId, phys: u64) {
    if owner(phys) != Some(OWNER) {
        return;
    }
    if POOL.lock().release(domain, 1).is_ok() {
        let _ = set_owner(phys, Owner::KERNEL);
    }
}

/// Current pool usage.
pub fn stats() -> QuotaStats {
    POOL.lock().stats()
}

/// Frames charged to `domain`.
pub fn used_by(domain: DomainId) -> u64 {
    POOL.lock().used_by(domain)
}
