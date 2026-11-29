// SPDX-License-Identifier: GPL-2.0-only
//! Why branches abort: a detailed reason for the kernel, and coarse
//! per-domain counters for apps (ADR-0026).

use crate::readset::ObjectId;

/// The coarse abort classes an app may observe (ADR-0026).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AbortClass {
    /// A read-set object changed, or was read inconsistently.
    Stale = 0,
    /// The real request differed from the prediction.
    Mismatch = 1,
    /// CPU, memory or power budget.
    Budget = 2,
    /// Domain, revocation, opt-out, or a non-committable operation.
    Policy = 3,
}

impl AbortClass {
    /// All classes, in counter order.
    pub const ALL: [AbortClass; 4] = [
        AbortClass::Stale,
        AbortClass::Mismatch,
        AbortClass::Budget,
        AbortClass::Policy,
    ];
}

/// The detailed reason for an abort. Visible only to the kernel (and,
/// through a debug capability, to a debugger).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbortDetail {
    /// An object in the read-set has a newer version.
    StaleRead {
        /// The object.
        object: ObjectId,
    },
    /// The branch read the same object at two different versions.
    InconsistentRead {
        /// The object.
        object: ObjectId,
    },
    /// An object in the read-set no longer exists.
    ObjectGone {
        /// The object.
        object: ObjectId,
    },
    /// The real request came from a different trigger.
    TriggerMismatch,
    /// The real syscall arguments differ from the predicted ones.
    ArgsMismatch,
    /// The real request arrived while the branch was still running.
    NotParked,
    /// The branch read more objects than the read-set cap allows.
    ReadSetOverflow,
    /// The branch's arena or the speculative memory quota ran out.
    OutOfMemory,
    /// The kernel needed the memory back (memory-pressure drop).
    MemoryPressure,
    /// The governor withdrew the budget.
    BudgetWithdrawn,
    /// The request came from another trust domain.
    DomainMismatch,
    /// Capabilities were revoked since the branch was admitted.
    CapRevoked,
    /// The branch used a volatile value without a declared tolerance.
    NonCommittable,
    /// Speculation was disabled, or the domain opted out.
    Disabled,
    /// The kernel discarded the branch for another reason (exit, kill).
    Discarded,
}

impl AbortDetail {
    /// The coarse class apps may see.
    pub const fn class(self) -> AbortClass {
        match self {
            Self::StaleRead { .. } | Self::InconsistentRead { .. } | Self::ObjectGone { .. } => {
                AbortClass::Stale
            }
            Self::TriggerMismatch | Self::ArgsMismatch | Self::NotParked => AbortClass::Mismatch,
            Self::ReadSetOverflow
            | Self::OutOfMemory
            | Self::MemoryPressure
            | Self::BudgetWithdrawn => AbortClass::Budget,
            Self::DomainMismatch
            | Self::CapRevoked
            | Self::NonCommittable
            | Self::Disabled
            | Self::Discarded => AbortClass::Policy,
        }
    }
}

/// Per-domain abort counters, by coarse class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AbortCounters {
    counts: [u64; 4],
}

impl AbortCounters {
    /// Count one abort.
    pub fn count(&mut self, class: AbortClass) {
        if let Some(c) = self.counts.get_mut(class as usize) {
            *c += 1;
        }
    }

    /// Aborts of `class`.
    pub fn get(&self, class: AbortClass) -> u64 {
        self.counts.get(class as usize).copied().unwrap_or(0)
    }

    /// All aborts.
    pub fn total(&self) -> u64 {
        self.counts.iter().sum()
    }
}
