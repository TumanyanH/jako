// SPDX-License-Identifier: GPL-2.0-only
//! The speculation engine: admission, branch lifecycle, commit, abort.
//!
//! # Memory accounting
//! Each branch is charged its declared `mem_frames` against a [`QuotaPool`]
//! (global cap and per-domain share, ADR-0025) when it is admitted. Its
//! arena (memoized result, predicted arguments, prefetched data) is capped
//! at `arena_bytes`. Both are released when the branch aborts or is reaped:
//! - an abort frees everything at once;
//! - a committed branch keeps its result until [`Engine::reap`], so the
//!   kernel can copy it out.
//!
//! # Commit checks (ARCHITECTURE §6), in this order
//! 1. the requester's domain is the branch's;
//! 2. the trigger and the exact argument bytes match;
//! 3. the capability generation is unchanged;
//! 4. the read-set is still valid, and nothing non-committable was used;
//! 5. the branch is parked.
//!
//! The first failing check aborts the branch with its [`AbortDetail`].

use alloc::vec::Vec;

use jako_intent_graph::OpClass;
use jako_mm::{DomainId, QuotaError, QuotaPool, QuotaScope};
use jako_recovery::{Arena, ArenaError, BranchState, Event, InvalidTransition, Span};

use crate::abort::{AbortCounters, AbortDetail};
use crate::governor::{Governor, GovernorInputs};
use crate::readset::{self, ObjectId, ReadSet, Versions};

/// What caused a branch: an app start, an input event class, or a syscall
/// completion, as a key chosen by the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Trigger(pub u64);

/// Speculation level (ARCHITECTURE §5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Level {
    /// A: prefetch objects into the domain's speculative tier.
    Prefetch,
    /// B: memoize a syscall result for the exact predicted arguments.
    Memoize,
}

/// A proposed branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    /// Trust domain the work runs for.
    pub domain: DomainId,
    /// What it is predicted to serve.
    pub trigger: Trigger,
    /// Level A or B.
    pub level: Level,
    /// The operation's class (from the manifest or the learner).
    pub class: OpClass,
    /// Prediction confidence, in units of 1/65536 (ADR-0025).
    pub confidence: u16,
    /// The app declared a staleness tolerance for volatile values.
    pub volatile_tolerated: bool,
    /// CPU tokens the branch costs.
    pub cost: u32,
    /// Speculative memory it may use, in frames.
    pub mem_frames: u64,
}

/// What the kernel knows at admission time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmitContext {
    /// The domain allowed to speculate on this CPU now (core scheduling),
    /// or `None` for no restriction.
    pub allowed_domain: Option<DomainId>,
    /// The domain's capability-table generation.
    pub cap_generation: u64,
}

/// Why a candidate was not admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// Speculation is off (`spec=off`).
    Disabled,
    /// The domain opted out.
    OptedOut,
    /// The class is effectful, or volatile without a tolerance.
    NotSpeculable,
    /// Confidence below the threshold.
    BelowThreshold,
    /// Another domain is allowed to speculate here now.
    WrongDomain,
    /// All branch slots are in use.
    TooManyBranches,
    /// The speculative memory quota is exhausted.
    NoMemory(QuotaScope),
    /// The quota pool tracks too many domains already.
    TooManyDomains,
    /// The governor has no tokens left this period.
    NoTokens,
}

impl Refusal {
    const COUNT: usize = 9;

    fn index(self) -> usize {
        match self {
            Self::Disabled => 0,
            Self::OptedOut => 1,
            Self::NotSpeculable => 2,
            Self::BelowThreshold => 3,
            Self::WrongDomain => 4,
            Self::TooManyBranches => 5,
            Self::NoMemory(_) => 6,
            Self::TooManyDomains => 7,
            Self::NoTokens => 8,
        }
    }
}

/// The real request a parked level-B branch may serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request<'a> {
    /// The requester's domain.
    pub domain: DomainId,
    /// The trigger the request belongs to.
    pub trigger: Trigger,
    /// The exact syscall arguments, as bytes.
    pub args: &'a [u8],
}

/// Misuse of the engine API, or an operation that aborted the branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineError {
    /// No live branch with that id.
    NoSuchBranch,
    /// The branch's state does not allow the operation.
    Invalid(InvalidTransition),
    /// The operation is for the other level.
    WrongLevel,
    /// The operation aborted the branch, for this reason.
    Aborted(AbortDetail),
}

/// Engine limits and defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineConfig {
    /// Whether speculation is on (`spec=off` clears it).
    pub enabled: bool,
    /// Admission threshold, 1/65536 units (default 39322 = 0.6, ADR-0025).
    pub threshold: u16,
    /// Governor base allowance per period (`spec_budget`).
    pub budget: u32,
    /// Speculative memory cap, in frames (default 32 MiB).
    pub cap_frames: u64,
    /// Per-domain share, in frames (default half the cap).
    pub per_domain_frames: u64,
    /// Most live branches at once.
    pub max_branches: usize,
    /// Read-set cap per branch.
    pub read_set_cap: usize,
    /// Arena cap per branch, in bytes.
    pub arena_bytes: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: 39_322,
            budget: 1_000,
            cap_frames: 32 * 1024 * 1024 / 4096,
            per_domain_frames: 16 * 1024 * 1024 / 4096,
            max_branches: 64,
            read_set_cap: readset::DEFAULT_CAP,
            arena_bytes: 64 * 1024,
        }
    }
}

/// Engine counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EngineStats {
    /// Branches admitted.
    pub admitted: u64,
    /// Candidates refused, by [`Refusal`] kind (in declaration order).
    pub refused: [u64; Refusal::COUNT],
    /// Level-B branches committed.
    pub committed: u64,
    /// Level-A objects promoted from the speculative tier.
    pub promoted: u64,
    /// Level-A objects dropped because their version changed.
    pub prefetch_stale: u64,
    /// Branches aborted.
    pub aborted: u64,
}

impl EngineStats {
    /// Candidates refused for `r`.
    pub fn refused_for(&self, r: Refusal) -> u64 {
        self.refused.get(r.index()).copied().unwrap_or(0)
    }

    /// Aborted / (committed + promoted + aborted), in basis points.
    pub fn waste_bp(&self) -> u16 {
        let done = self.committed + self.promoted + self.aborted;
        (self.aborted * 10_000)
            .checked_div(done)
            .map_or(0, |bp| bp as u16)
    }
}

/// Identifies a branch. Stale ids (of reaped branches) are rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BranchId {
    index: u32,
    generation: u32,
}

#[derive(Debug, Clone, Copy)]
struct Prefetched {
    object: ObjectId,
    version: u64,
    data: Span,
    taken: bool,
}

#[derive(Debug)]
struct Branch {
    domain: DomainId,
    trigger: Trigger,
    level: Level,
    cap_generation: u64,
    volatile_tolerated: bool,
    state: BranchState,
    reads: ReadSet,
    arena: Arena,
    args: Option<Span>,
    result: Option<Span>,
    prefetched: Vec<Prefetched>,
    charged_frames: u64,
    non_committable: bool,
    promoted_any: bool,
}

/// The speculation engine. The kernel serializes calls on it.
#[derive(Debug)]
pub struct Engine {
    cfg: EngineConfig,
    slots: Vec<Option<Branch>>,
    gens: Vec<u32>,
    quota: QuotaPool,
    governor: Governor,
    opted_out: Vec<DomainId>,
    counters: Vec<(DomainId, AbortCounters)>,
    stats: EngineStats,
}

impl Engine {
    /// An engine with `cfg`. Nothing is allocated until the first branch.
    pub fn new(cfg: EngineConfig) -> Self {
        Self {
            cfg,
            slots: Vec::new(),
            gens: Vec::new(),
            quota: QuotaPool::new(cfg.cap_frames, cfg.per_domain_frames),
            governor: Governor::new(cfg.budget),
            opted_out: Vec::new(),
            counters: Vec::new(),
            stats: EngineStats::default(),
        }
    }

    /// The configuration.
    pub fn config(&self) -> EngineConfig {
        self.cfg
    }

    /// Counters so far.
    pub fn stats(&self) -> EngineStats {
        self.stats
    }

    /// Abort counters of `domain`, by coarse class (what the app may read).
    pub fn counters(&self, domain: DomainId) -> AbortCounters {
        self.counters
            .iter()
            .find(|(d, _)| *d == domain)
            .map(|&(_, c)| c)
            .unwrap_or_default()
    }

    /// Speculative memory charged, in frames.
    pub fn quota_used(&self) -> u64 {
        self.quota.stats().used
    }

    /// Bytes held in branch arenas.
    pub fn arena_bytes(&self) -> usize {
        self.slots.iter().flatten().map(|b| b.arena.used()).sum()
    }

    /// Branches not yet reaped (live or terminal).
    pub fn branches(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    /// Branches that are not terminal.
    pub fn live_branches(&self) -> usize {
        self.slots
            .iter()
            .flatten()
            .filter(|b| !b.state.is_terminal())
            .count()
    }

    /// The governor (tokens left, inputs).
    pub fn governor(&self) -> &Governor {
        &self.governor
    }

    /// State of a branch.
    pub fn state(&self, id: BranchId) -> Option<BranchState> {
        self.branch(id).map(|b| b.state)
    }

    fn branch(&self, id: BranchId) -> Option<&Branch> {
        if self.gens.get(id.index as usize) != Some(&id.generation) {
            return None;
        }
        self.slots.get(id.index as usize)?.as_ref()
    }

    fn branch_mut(&mut self, id: BranchId) -> Result<&mut Branch, EngineError> {
        if self.gens.get(id.index as usize) != Some(&id.generation) {
            return Err(EngineError::NoSuchBranch);
        }
        self.slots
            .get_mut(id.index as usize)
            .and_then(Option::as_mut)
            .ok_or(EngineError::NoSuchBranch)
    }

    fn ids(&self) -> Vec<BranchId> {
        let mut ids = Vec::new();
        if ids.try_reserve(self.slots.len()).is_err() {
            return ids;
        }
        for (i, s) in self.slots.iter().enumerate() {
            if s.is_some()
                && let Some(&generation) = self.gens.get(i)
            {
                ids.push(BranchId {
                    index: i as u32,
                    generation,
                });
            }
        }
        ids
    }

    // ---- Switches -----------------------------------------------------------

    /// Turn speculation on or off. Turning it off aborts every live branch.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.cfg.enabled = enabled;
        if !enabled {
            self.abort_all(AbortDetail::Disabled);
        }
    }

    /// Opt `domain` out of (or back into) speculation. Opting out aborts its
    /// live branches.
    pub fn set_opt_out(&mut self, domain: DomainId, out: bool) {
        let pos = self.opted_out.iter().position(|&d| d == domain);
        match (out, pos) {
            (true, None) => {
                if self.opted_out.try_reserve(1).is_ok() {
                    self.opted_out.push(domain);
                }
                self.abort_domain(domain, AbortDetail::Disabled);
            }
            (false, Some(i)) => {
                self.opted_out.swap_remove(i);
            }
            _ => {}
        }
    }

    /// Start a governor period. If the allowance is 0, every branch that is
    /// still consuming CPU (admitted or running) is aborted. Parked branches
    /// cost no CPU and stay.
    pub fn refill(&mut self, inputs: GovernorInputs) -> u32 {
        let allowance = self.governor.refill(inputs);
        if allowance == 0 {
            for id in self.ids() {
                if matches!(
                    self.state(id),
                    Some(BranchState::Admitted | BranchState::Running)
                ) {
                    let _ = self.abort(id, AbortDetail::BudgetWithdrawn);
                }
            }
        }
        allowance
    }

    // ---- Admission ----------------------------------------------------------

    /// Admit `c`, or say why not. On refusal nothing is charged.
    pub fn admit(&mut self, c: &Candidate, ctx: AdmitContext) -> Result<BranchId, Refusal> {
        let r = self.try_admit(c, ctx);
        match r {
            Ok(_) => self.stats.admitted += 1,
            Err(refusal) => {
                if let Some(n) = self.stats.refused.get_mut(refusal.index()) {
                    *n += 1;
                }
            }
        }
        r
    }

    fn try_admit(&mut self, c: &Candidate, ctx: AdmitContext) -> Result<BranchId, Refusal> {
        if !self.cfg.enabled {
            return Err(Refusal::Disabled);
        }
        if self.opted_out.contains(&c.domain) {
            return Err(Refusal::OptedOut);
        }
        let speculable = match c.class {
            OpClass::Pure | OpClass::ReadOnly => true,
            OpClass::Volatile => c.volatile_tolerated,
            // Buffered effects need level C (branch adoption), which M6
            // does not implement; everything else is never speculated.
            OpClass::EffectfulBuffer | OpClass::EffectfulSkip => false,
        };
        if !speculable {
            return Err(Refusal::NotSpeculable);
        }
        if c.confidence < self.cfg.threshold {
            return Err(Refusal::BelowThreshold);
        }
        if ctx.allowed_domain.is_some_and(|d| d != c.domain) {
            return Err(Refusal::WrongDomain);
        }
        let slot = match self.slots.iter().position(Option::is_none) {
            Some(i) => i,
            None if self.slots.len() < self.cfg.max_branches => {
                if self.slots.try_reserve(1).is_err() || self.gens.try_reserve(1).is_err() {
                    return Err(Refusal::NoMemory(QuotaScope::Pool));
                }
                self.slots.push(None);
                self.gens.push(0);
                self.slots.len() - 1
            }
            None => return Err(Refusal::TooManyBranches),
        };
        match self.quota.charge(c.domain, c.mem_frames) {
            Ok(()) => {}
            Err(QuotaError::OutOfQuota(scope)) => return Err(Refusal::NoMemory(scope)),
            Err(_) => return Err(Refusal::TooManyDomains),
        }
        if !self.governor.try_spend(c.cost) {
            // Charged a moment ago, so the release cannot fail.
            let _ = self.quota.release(c.domain, c.mem_frames);
            return Err(Refusal::NoTokens);
        }
        let generation = self.gens.get(slot).copied().unwrap_or(0);
        let branch = Branch {
            domain: c.domain,
            trigger: c.trigger,
            level: c.level,
            cap_generation: ctx.cap_generation,
            volatile_tolerated: c.volatile_tolerated,
            state: BranchState::Admitted,
            reads: ReadSet::new(self.cfg.read_set_cap),
            arena: Arena::new(self.cfg.arena_bytes),
            args: None,
            result: None,
            prefetched: Vec::new(),
            charged_frames: c.mem_frames,
            non_committable: false,
            promoted_any: false,
        };
        if let Some(s) = self.slots.get_mut(slot) {
            *s = Some(branch);
        }
        Ok(BranchId {
            index: slot as u32,
            generation,
        })
    }

    // ---- Running ------------------------------------------------------------

    fn transition(&mut self, id: BranchId, event: Event) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        b.state = b.state.apply(event).map_err(EngineError::Invalid)?;
        Ok(())
    }

    /// Begin executing an admitted branch.
    pub fn start(&mut self, id: BranchId) -> Result<(), EngineError> {
        self.transition(id, Event::Start)
    }

    /// Record that the running branch read `object` at `version`.
    pub fn record_read(
        &mut self,
        id: BranchId,
        object: ObjectId,
        version: u64,
    ) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        if b.state != BranchState::Running {
            return Err(EngineError::Invalid(InvalidTransition {
                from: b.state,
                event: Event::Park,
            }));
        }
        b.reads.record(object, version);
        Ok(())
    }

    /// Record that the running branch used a volatile value (clock,
    /// randomness). Without a declared tolerance it becomes non-committable.
    pub fn record_volatile(&mut self, id: BranchId) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        if !b.volatile_tolerated {
            b.non_committable = true;
        }
        Ok(())
    }

    /// Park a running level-B branch with its predicted `args` and `result`.
    /// If they do not fit the arena, the branch is aborted.
    pub fn park(&mut self, id: BranchId, args: &[u8], result: &[u8]) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        if b.level != Level::Memoize {
            return Err(EngineError::WrongLevel);
        }
        b.state.apply(Event::Park).map_err(EngineError::Invalid)?;
        let stored = b
            .arena
            .alloc(args)
            .and_then(|a| b.arena.alloc(result).map(|r| (a, r)));
        match stored {
            Ok((a, r)) => {
                b.args = Some(a);
                b.result = Some(r);
                b.state = BranchState::Parked;
                Ok(())
            }
            Err(ArenaError::Full | ArenaError::Oom) => {
                self.abort(id, AbortDetail::OutOfMemory)?;
                Err(EngineError::Aborted(AbortDetail::OutOfMemory))
            }
        }
    }

    /// Park a running level-A branch with the objects it prefetched, each
    /// with the version it was read at. They also join the read-set.
    pub fn park_prefetch(
        &mut self,
        id: BranchId,
        items: &[(ObjectId, u64, &[u8])],
    ) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        if b.level != Level::Prefetch {
            return Err(EngineError::WrongLevel);
        }
        b.state.apply(Event::Park).map_err(EngineError::Invalid)?;
        let mut failed = b.prefetched.try_reserve(items.len()).is_err();
        for &(object, version, data) in items {
            if failed {
                break;
            }
            b.reads.record(object, version);
            match b.arena.alloc(data) {
                Ok(span) => b.prefetched.push(Prefetched {
                    object,
                    version,
                    data: span,
                    taken: false,
                }),
                Err(_) => failed = true,
            }
        }
        if failed {
            self.abort(id, AbortDetail::OutOfMemory)?;
            return Err(EngineError::Aborted(AbortDetail::OutOfMemory));
        }
        b.state = BranchState::Parked;
        Ok(())
    }

    // ---- Commit (level B) -----------------------------------------------------

    /// The oldest parked level-B branch of `domain` for `trigger`.
    pub fn find_parked(&self, domain: DomainId, trigger: Trigger) -> Option<BranchId> {
        self.ids().into_iter().find(|&id| {
            self.branch(id).is_some_and(|b| {
                b.state == BranchState::Parked
                    && b.level == Level::Memoize
                    && b.domain == domain
                    && b.trigger == trigger
            })
        })
    }

    /// Run the commit checks for `req` against the current `versions` and
    /// capability generation. On success the branch is committed and its
    /// result is available from [`Self::result`] until it is reaped. On
    /// failure it is aborted and `Err(Aborted(detail))` says why.
    pub fn commit(
        &mut self,
        id: BranchId,
        req: &Request<'_>,
        versions: &impl Versions,
        cap_generation: u64,
    ) -> Result<(), EngineError> {
        let b = self.branch(id).ok_or(EngineError::NoSuchBranch)?;
        if b.state.is_terminal() {
            return Err(EngineError::Invalid(InvalidTransition {
                from: b.state,
                event: Event::Commit,
            }));
        }
        if b.level != Level::Memoize {
            return Err(EngineError::WrongLevel);
        }
        let check = if req.domain != b.domain {
            Err(AbortDetail::DomainMismatch)
        } else if req.trigger != b.trigger {
            Err(AbortDetail::TriggerMismatch)
        } else if b.state == BranchState::Parked
            && b.args.and_then(|a| b.arena.get(a)) != Some(req.args)
        {
            Err(AbortDetail::ArgsMismatch)
        } else if cap_generation != b.cap_generation {
            Err(AbortDetail::CapRevoked)
        } else if b.non_committable {
            Err(AbortDetail::NonCommittable)
        } else if let Err(d) = b.reads.validate(versions) {
            Err(d)
        } else if b.state != BranchState::Parked {
            Err(AbortDetail::NotParked)
        } else {
            Ok(())
        };
        match check {
            Ok(()) => {
                self.transition(id, Event::Commit)?;
                self.stats.committed += 1;
                Ok(())
            }
            Err(detail) => {
                self.abort(id, detail)?;
                Err(EngineError::Aborted(detail))
            }
        }
    }

    /// The result of a committed level-B branch.
    pub fn result(&self, id: BranchId) -> Option<&[u8]> {
        let b = self.branch(id)?;
        if b.state != BranchState::Committed {
            return None;
        }
        b.arena.get(b.result?)
    }

    // ---- Promotion (level A) --------------------------------------------------

    /// Serve a real read of `object` for `domain` from the domain's
    /// speculative tier, if a parked prefetch holds it at its current
    /// version. The read consumes every tier entry for the object: one at the
    /// current version is promoted, duplicates are dropped, and entries at an
    /// older version are dropped as stale.
    ///
    /// Returns the branch and its copy of the data. A branch whose entries
    /// are all used up is committed if it promoted anything, and otherwise
    /// aborted as stale.
    pub fn take_prefetched(
        &mut self,
        domain: DomainId,
        object: ObjectId,
        versions: &impl Versions,
    ) -> Option<(BranchId, &[u8])> {
        let now = versions.version(object);
        let mut hit = None;
        for id in self.ids() {
            let Ok(b) = self.branch_mut(id) else {
                continue;
            };
            if b.state != BranchState::Parked || b.level != Level::Prefetch || b.domain != domain {
                continue;
            }
            let mut stale = 0;
            for e in b
                .prefetched
                .iter_mut()
                .filter(|e| !e.taken && e.object == object)
            {
                e.taken = true;
                if Some(e.version) != now {
                    stale += 1;
                } else if hit.is_none() {
                    b.promoted_any = true;
                    hit = Some((id, e.data));
                }
            }
            self.stats.prefetch_stale += stale;
            // The branch holding the hit stays until the data is copied out.
            if hit.is_none_or(|(h, _)| h != id) {
                self.finish_prefetch_if_done(id);
            }
        }
        let (id, span) = hit?;
        self.stats.promoted += 1;
        self.finish_prefetch_if_done(id);
        let b = self.branch(id)?;
        Some((id, b.arena.get(span)?))
    }

    fn finish_prefetch_if_done(&mut self, id: BranchId) {
        let Ok(b) = self.branch_mut(id) else {
            return;
        };
        if b.prefetched.iter().any(|e| !e.taken) {
            return;
        }
        if b.promoted_any {
            b.state = BranchState::Committed;
        } else {
            let object = b.prefetched.first().map_or(ObjectId(0), |e| e.object);
            let _ = self.abort(id, AbortDetail::StaleRead { object });
        }
    }

    // ---- Abort and reap ---------------------------------------------------------

    fn release(&mut self, id: BranchId) {
        if let Ok(b) = self.branch_mut(id) {
            let (domain, frames) = (b.domain, b.charged_frames);
            b.charged_frames = 0;
            b.arena.reset();
            b.prefetched = Vec::new();
            if frames > 0 {
                let _ = self.quota.release(domain, frames);
            }
        }
    }

    /// Abort a branch: it never commits, and its memory is returned now.
    pub fn abort(&mut self, id: BranchId, detail: AbortDetail) -> Result<(), EngineError> {
        let b = self.branch_mut(id)?;
        b.state = b.state.apply(Event::Abort).map_err(EngineError::Invalid)?;
        let domain = b.domain;
        self.release(id);
        self.stats.aborted += 1;
        match self.counters.iter_mut().find(|(d, _)| *d == domain) {
            Some((_, c)) => c.count(detail.class()),
            None => {
                if self.counters.try_reserve(1).is_ok() {
                    let mut c = AbortCounters::default();
                    c.count(detail.class());
                    self.counters.push((domain, c));
                }
            }
        }
        Ok(())
    }

    /// Abort every live branch (memory pressure, `spec=off`). Returns how
    /// many were aborted.
    pub fn abort_all(&mut self, detail: AbortDetail) -> usize {
        let mut n = 0;
        for id in self.ids() {
            if self.state(id).is_some_and(|s| !s.is_terminal()) && self.abort(id, detail).is_ok() {
                n += 1;
            }
        }
        n
    }

    /// Abort every live branch of `domain`.
    pub fn abort_domain(&mut self, domain: DomainId, detail: AbortDetail) -> usize {
        let mut n = 0;
        for id in self.ids() {
            let mine = self
                .branch(id)
                .is_some_and(|b| b.domain == domain && !b.state.is_terminal());
            if mine && self.abort(id, detail).is_ok() {
                n += 1;
            }
        }
        n
    }

    /// Free a finished (committed or aborted) branch. Its id becomes invalid.
    pub fn reap(&mut self, id: BranchId) -> Result<(), EngineError> {
        let state = self.state(id).ok_or(EngineError::NoSuchBranch)?;
        if !state.is_terminal() {
            return Err(EngineError::Invalid(InvalidTransition {
                from: state,
                event: Event::Abort,
            }));
        }
        self.release(id);
        if let Some(s) = self.slots.get_mut(id.index as usize) {
            *s = None;
        }
        if let Some(g) = self.gens.get_mut(id.index as usize) {
            *g = g.wrapping_add(1);
        }
        Ok(())
    }

    /// Free every finished branch. Returns how many were freed.
    pub fn reap_finished(&mut self) -> usize {
        let mut n = 0;
        for id in self.ids() {
            if self.state(id).is_some_and(BranchState::is_terminal) && self.reap(id).is_ok() {
                n += 1;
            }
        }
        n
    }
}

#[cfg(test)]
mod tests;
