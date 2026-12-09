// SPDX-License-Identifier: GPL-2.0-only
//! The kernel's random numbers (`sys::RANDOM`).
//!
//! splitmix64 over a counter, mixed with the TSC and, where the CPU has it,
//! `rdrand`. NOT cryptographically secure yet (no vetted entropy pool).
//!
//! Undo re-seeds it after every restore ([`reseed`], ARCHITECTURE §14
//! rule 4): the restored processes must never see the random numbers they
//! (or anyone) already got after the checkpoint, or nonces would repeat.
//! Its state is therefore never part of a checkpoint.

use crate::arch;
use core::sync::atomic::{AtomicU64, Ordering};

static STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);
static RESEEDS: AtomicU64 = AtomicU64::new(0);

fn mix(mut z: u64) -> u64 {
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// The next random 64 bits.
pub fn next() -> u64 {
    mix(STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ arch::cpu::rdtsc())
}

/// Replace the state with fresh entropy. Returns the new reseed count.
pub fn reseed() -> u64 {
    let fresh = arch::cpu::rdrand().unwrap_or(0) ^ mix(arch::cpu::rdtsc()) ^ next();
    STATE.store(mix(fresh), Ordering::Relaxed);
    RESEEDS.fetch_add(1, Ordering::Relaxed) + 1
}

/// How many times [`reseed`] ran.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reseeds() -> u64 {
    RESEEDS.load(Ordering::Relaxed)
}

/// The state, for tests that check a reseed changed it.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn state() -> u64 {
    STATE.load(Ordering::Relaxed)
}
