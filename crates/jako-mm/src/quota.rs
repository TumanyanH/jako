// SPDX-License-Identifier: GPL-2.0-only
//! Speculative memory quota pool (ARCHITECTURE §10).
//!
//! Speculative branches allocate frames only through this pool. The pool has
//! a hard global cap, and each trust domain gets at most a fraction of it.
//! Exhaustion is an ordinary error (`OutOfQuota`), never a panic, so the
//! speculation engine can abort the branch and carry on.

/// Identifier of a trust domain (ARCHITECTURE §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DomainId(pub u32);

/// Which limit was hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaScope {
    /// The domain used up its share.
    Domain,
    /// The whole pool is used up.
    Pool,
}

/// Errors from [`QuotaPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuotaError {
    /// Charging would exceed a limit.
    OutOfQuota(QuotaScope),
    /// The pool tracks at most `MAX_DOMAINS` domains at once.
    TooManyDomains,
    /// Releasing more than the domain holds.
    NotCharged,
}

/// Maximum number of domains with outstanding charges at the same time.
pub const MAX_DOMAINS: usize = 32;

/// Usage snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaStats {
    /// Frames charged across all domains.
    pub used: u64,
    /// Global cap in frames.
    pub cap: u64,
    /// Per-domain cap in frames.
    pub per_domain_cap: u64,
}

/// Frame accounting for speculative memory.
#[derive(Debug)]
pub struct QuotaPool {
    cap: u64,
    per_domain_cap: u64,
    used: u64,
    domains: [Option<(DomainId, u64)>; MAX_DOMAINS],
}

impl QuotaPool {
    /// A pool of `cap` frames where one domain may hold at most `per_domain_cap`.
    pub const fn new(cap: u64, per_domain_cap: u64) -> Self {
        let per_domain_cap = if per_domain_cap < cap {
            per_domain_cap
        } else {
            cap
        };
        Self {
            cap,
            per_domain_cap,
            used: 0,
            domains: [None; MAX_DOMAINS],
        }
    }

    /// Current usage.
    pub fn stats(&self) -> QuotaStats {
        QuotaStats {
            used: self.used,
            cap: self.cap,
            per_domain_cap: self.per_domain_cap,
        }
    }

    /// Frames charged to `domain`.
    pub fn used_by(&self, domain: DomainId) -> u64 {
        self.domains
            .iter()
            .flatten()
            .find(|(d, _)| *d == domain)
            .map_or(0, |&(_, n)| n)
    }

    /// Charge `frames` to `domain`. Nothing changes on error.
    pub fn charge(&mut self, domain: DomainId, frames: u64) -> Result<(), QuotaError> {
        let domain_used = self.used_by(domain);
        if domain_used.saturating_add(frames) > self.per_domain_cap {
            return Err(QuotaError::OutOfQuota(QuotaScope::Domain));
        }
        if self.used.saturating_add(frames) > self.cap {
            return Err(QuotaError::OutOfQuota(QuotaScope::Pool));
        }
        let slot = match self
            .domains
            .iter()
            .position(|s| matches!(s, Some((d, _)) if *d == domain))
        {
            Some(i) => i,
            None => self
                .domains
                .iter()
                .position(Option::is_none)
                .ok_or(QuotaError::TooManyDomains)?,
        };
        if let Some(entry) = self.domains.get_mut(slot) {
            *entry = Some((domain, domain_used + frames));
        }
        self.used += frames;
        Ok(())
    }

    /// Return `frames` previously charged to `domain`.
    pub fn release(&mut self, domain: DomainId, frames: u64) -> Result<(), QuotaError> {
        let entry = self
            .domains
            .iter_mut()
            .find(|s| matches!(s, Some((d, _)) if *d == domain))
            .ok_or(QuotaError::NotCharged)?;
        let held = entry.map_or(0, |(_, n)| n);
        if frames > held {
            return Err(QuotaError::NotCharged);
        }
        *entry = if held == frames {
            None
        } else {
            Some((domain, held - frames))
        };
        self.used -= frames;
        Ok(())
    }

    /// Release everything `domain` holds (e.g. under memory pressure). Returns the frame count.
    pub fn release_all(&mut self, domain: DomainId) -> u64 {
        let mut freed = 0;
        for entry in &mut self.domains {
            if let Some((d, n)) = *entry
                && d == domain
            {
                freed = n;
                *entry = None;
            }
        }
        self.used -= freed;
        freed
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const A: DomainId = DomainId(1);
    const B: DomainId = DomainId(2);

    #[test]
    fn domain_cap_then_pool_cap() {
        let mut p = QuotaPool::new(10, 6);
        p.charge(A, 6).unwrap();
        assert_eq!(
            p.charge(A, 1),
            Err(QuotaError::OutOfQuota(QuotaScope::Domain))
        );
        p.charge(B, 4).unwrap();
        assert_eq!(
            p.charge(B, 1),
            Err(QuotaError::OutOfQuota(QuotaScope::Pool))
        );
        assert_eq!(p.stats().used, 10);
    }

    #[test]
    fn errors_leave_state_unchanged() {
        let mut p = QuotaPool::new(4, 4);
        p.charge(A, 3).unwrap();
        assert!(p.charge(A, 2).is_err());
        assert_eq!(p.used_by(A), 3);
        assert_eq!(p.release(A, 4), Err(QuotaError::NotCharged));
        assert_eq!(p.used_by(A), 3);
        assert_eq!(p.release(B, 1), Err(QuotaError::NotCharged));
    }

    #[test]
    fn release_frees_slot_and_quota() {
        let mut p = QuotaPool::new(8, 8);
        p.charge(A, 5).unwrap();
        p.release(A, 2).unwrap();
        assert_eq!(p.used_by(A), 3);
        assert_eq!(p.release_all(A), 3);
        assert_eq!(p.stats().used, 0);
        // All slots are reusable after release.
        for d in 0..MAX_DOMAINS as u32 {
            p.charge(DomainId(d), 0).unwrap();
        }
        assert_eq!(p.charge(DomainId(999), 0), Err(QuotaError::TooManyDomains));
    }

    #[test]
    fn per_domain_cap_is_clamped_to_pool() {
        let p = QuotaPool::new(4, 100);
        assert_eq!(p.stats().per_domain_cap, 4);
    }
}
