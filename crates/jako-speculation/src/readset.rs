// SPDX-License-Identifier: GPL-2.0-only
//! Read-sets: the versioned objects a branch read, and at which version.
//!
//! Every speculable kernel object has a monotonic version that is bumped on
//! every mutation (ARCHITECTURE §6). A branch is valid at commit time only if:
//! - every object it read still has the version it read;
//! - it never saw two versions of the same object.
//!
//! The set is capped (64 entries by default). A branch that reads more
//! objects is non-committable. Entries are kept sorted by object id, which
//! is also the order in which the kernel takes the objects' locks to
//! validate them.

use alloc::vec::Vec;

use crate::abort::AbortDetail;

/// Default read-set cap (ARCHITECTURE §6).
pub const DEFAULT_CAP: usize = 64;

/// Identity of a versioned kernel object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub u64);

/// Current object versions, supplied by the kernel at validation time.
pub trait Versions {
    /// The current version of `object`, or `None` if it no longer exists.
    fn version(&self, object: ObjectId) -> Option<u64>;
}

/// The objects a branch read, with their versions.
#[derive(Debug, Clone)]
pub struct ReadSet {
    entries: Vec<(ObjectId, u64)>,
    cap: usize,
    overflow: bool,
    inconsistent: Option<ObjectId>,
}

impl ReadSet {
    /// An empty read-set of at most `cap` entries.
    pub const fn new(cap: usize) -> Self {
        Self {
            entries: Vec::new(),
            cap,
            overflow: false,
            inconsistent: None,
        }
    }

    /// Record that `object` was read at `version`. Never fails: overflow
    /// (including allocation failure) and inconsistency are remembered and
    /// reported by [`Self::validate`].
    pub fn record(&mut self, object: ObjectId, version: u64) {
        match self.entries.binary_search_by_key(&object, |&(id, _)| id) {
            Ok(i) => {
                if self.entries.get(i).is_some_and(|&(_, v)| v != version) {
                    self.inconsistent.get_or_insert(object);
                }
            }
            Err(i) => {
                if self.entries.len() >= self.cap || self.entries.try_reserve(1).is_err() {
                    self.overflow = true;
                    return;
                }
                self.entries.insert(i, (object, version));
            }
        }
    }

    /// Number of distinct objects recorded.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether nothing was recorded.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries, sorted by object id (the lock order).
    pub fn entries(&self) -> &[(ObjectId, u64)] {
        &self.entries
    }

    /// Check the set against the current versions.
    pub fn validate(&self, versions: &impl Versions) -> Result<(), AbortDetail> {
        if self.overflow {
            return Err(AbortDetail::ReadSetOverflow);
        }
        if let Some(object) = self.inconsistent {
            return Err(AbortDetail::InconsistentRead { object });
        }
        for &(object, read) in &self.entries {
            match versions.version(object) {
                None => return Err(AbortDetail::ObjectGone { object }),
                Some(now) if now != read => return Err(AbortDetail::StaleRead { object }),
                Some(_) => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::collections::BTreeMap;

    struct Map(BTreeMap<u64, u64>);

    impl Versions for Map {
        fn version(&self, object: ObjectId) -> Option<u64> {
            self.0.get(&object.0).copied()
        }
    }

    #[test]
    fn valid_stale_gone_inconsistent_overflow() {
        let mut world = Map(BTreeMap::from([(1, 10), (2, 20), (3, 30)]));
        let mut rs = ReadSet::new(2);
        rs.record(ObjectId(2), 20);
        rs.record(ObjectId(1), 10);
        rs.record(ObjectId(2), 20); // re-read at the same version: fine
        assert_eq!(rs.validate(&world), Ok(()));
        assert_eq!(rs.entries(), &[(ObjectId(1), 10), (ObjectId(2), 20)]);

        world.0.insert(1, 11);
        assert_eq!(
            rs.validate(&world),
            Err(AbortDetail::StaleRead {
                object: ObjectId(1)
            })
        );
        world.0.insert(1, 10);
        world.0.remove(&2);
        assert_eq!(
            rs.validate(&world),
            Err(AbortDetail::ObjectGone {
                object: ObjectId(2)
            })
        );
        world.0.insert(2, 20);

        let mut twice = rs.clone();
        twice.record(ObjectId(1), 11);
        assert_eq!(
            twice.validate(&world),
            Err(AbortDetail::InconsistentRead {
                object: ObjectId(1)
            })
        );

        rs.record(ObjectId(3), 30); // third object, cap 2
        assert_eq!(rs.validate(&world), Err(AbortDetail::ReadSetOverflow));
    }
}
