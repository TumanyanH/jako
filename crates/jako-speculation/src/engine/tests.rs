// SPDX-License-Identifier: GPL-2.0-only
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate std;

use super::*;
use crate::abort::AbortClass;
use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

const D1: DomainId = DomainId(1);
const D2: DomainId = DomainId(2);
const T: Trigger = Trigger(7);

fn ctx() -> AdmitContext {
    AdmitContext {
        allowed_domain: None,
        cap_generation: 0,
    }
}

fn cand(domain: DomainId, level: Level) -> Candidate {
    Candidate {
        domain,
        trigger: T,
        level,
        class: OpClass::ReadOnly,
        confidence: 50_000,
        volatile_tolerated: false,
        cost: 1,
        mem_frames: 1,
    }
}

/// Object versions; an object's contents are a function of its version.
#[derive(Default)]
struct World(BTreeMap<u64, u64>);

impl Versions for World {
    fn version(&self, object: ObjectId) -> Option<u64> {
        self.0.get(&object.0).copied()
    }
}

impl World {
    fn read(&self, object: u64) -> (u64, [u8; 16]) {
        let v = self.0[&object];
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&object.to_le_bytes());
        bytes[8..].copy_from_slice(&v.to_le_bytes());
        (v, bytes)
    }
}

#[test]
fn admission_rules() {
    let mut e = Engine::new(EngineConfig::default());
    let mut c = cand(D1, Level::Memoize);
    c.confidence = 39_321;
    assert_eq!(e.admit(&c, ctx()), Err(Refusal::BelowThreshold));
    c.confidence = 39_322;
    assert!(e.admit(&c, ctx()).is_ok());
    for class in [
        OpClass::EffectfulSkip,
        OpClass::EffectfulBuffer,
        OpClass::Volatile,
    ] {
        let c = Candidate {
            class,
            ..cand(D1, Level::Memoize)
        };
        assert_eq!(e.admit(&c, ctx()), Err(Refusal::NotSpeculable));
    }
    let tolerated = Candidate {
        class: OpClass::Volatile,
        volatile_tolerated: true,
        ..cand(D1, Level::Memoize)
    };
    assert!(e.admit(&tolerated, ctx()).is_ok());
    let other = AdmitContext {
        allowed_domain: Some(D2),
        ..ctx()
    };
    assert_eq!(
        e.admit(&cand(D1, Level::Memoize), other),
        Err(Refusal::WrongDomain)
    );
    assert_eq!(e.stats().refused_for(Refusal::NotSpeculable), 3);
}

#[test]
fn memory_quota_and_tokens_are_refunded_on_refusal() {
    let cfg = EngineConfig {
        cap_frames: 4,
        per_domain_frames: 3,
        budget: 5,
        ..EngineConfig::default()
    };
    let mut e = Engine::new(cfg);
    let big = Candidate {
        mem_frames: 3,
        cost: 2,
        ..cand(D1, Level::Memoize)
    };
    assert!(e.admit(&big, ctx()).is_ok());
    assert_eq!(
        e.admit(
            &Candidate {
                mem_frames: 1,
                ..big
            },
            ctx()
        ),
        Err(Refusal::NoMemory(QuotaScope::Domain))
    );
    assert_eq!(
        e.admit(
            &Candidate {
                domain: D2,
                mem_frames: 2,
                ..big
            },
            ctx()
        ),
        Err(Refusal::NoMemory(QuotaScope::Pool))
    );
    // 3 tokens left: a cost-4 branch is refused and its frame refunded.
    let costly = Candidate {
        domain: D2,
        mem_frames: 1,
        cost: 4,
        ..big
    };
    assert_eq!(e.admit(&costly, ctx()), Err(Refusal::NoTokens));
    assert_eq!(e.quota_used(), 3);
    assert_eq!(e.governor().tokens(), 3);
}

#[test]
fn spec_off_and_opt_out_abort_live_branches() {
    let mut e = Engine::new(EngineConfig::default());
    let a = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    let b = e.admit(&cand(D2, Level::Memoize), ctx()).unwrap();
    e.set_opt_out(D1, true);
    assert_eq!(e.state(a), Some(BranchState::Aborted));
    assert_eq!(e.state(b), Some(BranchState::Admitted));
    assert_eq!(
        e.admit(&cand(D1, Level::Memoize), ctx()),
        Err(Refusal::OptedOut)
    );
    e.set_enabled(false);
    assert_eq!(e.state(b), Some(BranchState::Aborted));
    assert_eq!(
        e.admit(&cand(D2, Level::Memoize), ctx()),
        Err(Refusal::Disabled)
    );
    assert_eq!(e.quota_used(), 0);
    assert_eq!(e.counters(D1).get(AbortClass::Policy), 1);
}

#[test]
fn zero_budget_dispatches_nothing() {
    let mut e = Engine::new(EngineConfig {
        budget: 0,
        ..EngineConfig::default()
    });
    for _ in 0..100 {
        let c = Candidate {
            cost: 1,
            ..cand(D1, Level::Memoize)
        };
        assert_eq!(e.admit(&c, ctx()), Err(Refusal::NoTokens));
        e.refill(GovernorInputs::default());
    }
    assert_eq!(e.stats().admitted, 0);
}

#[test]
fn withdrawn_budget_aborts_running_but_not_parked() {
    let mut e = Engine::new(EngineConfig::default());
    let running = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    e.start(running).unwrap();
    let parked = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    e.start(parked).unwrap();
    e.park(parked, b"a", b"r").unwrap();
    let critical = GovernorInputs {
        thermal: crate::governor::Thermal::Critical,
        ..GovernorInputs::default()
    };
    assert_eq!(e.refill(critical), 0);
    assert_eq!(e.state(running), Some(BranchState::Aborted));
    assert_eq!(e.state(parked), Some(BranchState::Parked));
    assert_eq!(e.counters(D1).get(AbortClass::Budget), 1);
}

#[test]
fn level_b_commit_and_each_failing_check() {
    let mut w = World::default();
    w.0.insert(1, 5);
    let run = |e: &mut Engine, w: &World| {
        let id = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
        e.start(id).unwrap();
        e.record_read(id, ObjectId(1), w.0[&1]).unwrap();
        e.park(id, b"args", b"result").unwrap();
        id
    };
    let mut e = Engine::new(EngineConfig::default());
    let ok = Request {
        domain: D1,
        trigger: T,
        args: b"args",
    };

    let id = run(&mut e, &w);
    assert_eq!(e.find_parked(D1, T), Some(id));
    e.commit(id, &ok, &w, 0).unwrap();
    assert_eq!(e.result(id), Some(&b"result"[..]));
    e.reap(id).unwrap();
    assert_eq!(e.state(id), None, "a reaped id is invalid");

    let cases: [(Request<'_>, u64, AbortDetail); 4] = [
        (Request { domain: D2, ..ok }, 0, AbortDetail::DomainMismatch),
        (
            Request {
                trigger: Trigger(8),
                ..ok
            },
            0,
            AbortDetail::TriggerMismatch,
        ),
        (
            Request {
                args: b"argz",
                ..ok
            },
            0,
            AbortDetail::ArgsMismatch,
        ),
        (ok, 1, AbortDetail::CapRevoked),
    ];
    for (req, cap_gen, want) in cases {
        let id = run(&mut e, &w);
        assert_eq!(
            e.commit(id, &req, &w, cap_gen),
            Err(EngineError::Aborted(want))
        );
        assert_eq!(e.state(id), Some(BranchState::Aborted));
    }
    let id = run(&mut e, &w);
    w.0.insert(1, 6);
    assert_eq!(
        e.commit(id, &ok, &w, 0),
        Err(EngineError::Aborted(AbortDetail::StaleRead {
            object: ObjectId(1)
        }))
    );
    // Still running when the request comes: not parked.
    let id = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    e.start(id).unwrap();
    assert_eq!(
        e.commit(id, &ok, &w, 0),
        Err(EngineError::Aborted(AbortDetail::NotParked))
    );
    let c = e.counters(D1);
    assert_eq!(
        (
            c.get(AbortClass::Stale),
            c.get(AbortClass::Mismatch),
            c.get(AbortClass::Policy)
        ),
        (1, 3, 2)
    );
    assert_eq!(e.reap_finished(), 6);
    assert_eq!((e.quota_used(), e.arena_bytes(), e.branches()), (0, 0, 0));
}

#[test]
fn volatile_without_tolerance_is_never_committed() {
    let w = World::default();
    let mut e = Engine::new(EngineConfig::default());
    let tolerated = Candidate {
        class: OpClass::Volatile,
        volatile_tolerated: true,
        ..cand(D1, Level::Memoize)
    };
    let id = e.admit(&tolerated, ctx()).unwrap();
    e.start(id).unwrap();
    e.record_volatile(id).unwrap();
    e.park(id, b"", b"t").unwrap();
    let req = Request {
        domain: D1,
        trigger: T,
        args: b"",
    };
    assert!(e.commit(id, &req, &w, 0).is_ok());

    let id = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    e.start(id).unwrap();
    e.record_volatile(id).unwrap();
    e.park(id, b"", b"t").unwrap();
    assert_eq!(
        e.commit(id, &req, &w, 0),
        Err(EngineError::Aborted(AbortDetail::NonCommittable))
    );
}

#[test]
fn arena_overflow_aborts_at_park() {
    let mut e = Engine::new(EngineConfig {
        arena_bytes: 8,
        ..EngineConfig::default()
    });
    let id = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    e.start(id).unwrap();
    assert_eq!(
        e.park(id, b"1234", b"56789"),
        Err(EngineError::Aborted(AbortDetail::OutOfMemory))
    );
    assert_eq!((e.quota_used(), e.arena_bytes()), (0, 0));
}

#[test]
fn invalid_transitions_are_errors() {
    let mut e = Engine::new(EngineConfig::default());
    let id = e.admit(&cand(D1, Level::Memoize), ctx()).unwrap();
    assert!(matches!(e.park(id, b"", b""), Err(EngineError::Invalid(_))));
    assert!(matches!(
        e.record_read(id, ObjectId(1), 1),
        Err(EngineError::Invalid(_))
    ));
    assert!(matches!(e.reap(id), Err(EngineError::Invalid(_))));
    e.start(id).unwrap();
    assert!(matches!(
        e.park_prefetch(id, &[]),
        Err(EngineError::WrongLevel)
    ));
    e.abort(id, AbortDetail::Discarded).unwrap();
    assert!(matches!(
        e.abort(id, AbortDetail::Discarded),
        Err(EngineError::Invalid(_))
    ));
}

#[test]
fn level_a_promotes_per_object_and_isolates_domains() {
    let mut w = World::default();
    w.0.insert(1, 1);
    w.0.insert(2, 1);
    let mut e = Engine::new(EngineConfig::default());
    let id = e.admit(&cand(D1, Level::Prefetch), ctx()).unwrap();
    e.start(id).unwrap();
    let (v1, b1) = w.read(1);
    let (v2, b2) = w.read(2);
    e.park_prefetch(id, &[(ObjectId(1), v1, &b1), (ObjectId(2), v2, &b2)])
        .unwrap();
    // Another domain never sees D1's tier.
    assert!(e.take_prefetched(D2, ObjectId(1), &w).is_none());
    let (hit, data) = e.take_prefetched(D1, ObjectId(1), &w).unwrap();
    assert_eq!((hit, data), (id, &b1[..]));
    assert!(
        e.take_prefetched(D1, ObjectId(1), &w).is_none(),
        "taken once"
    );
    // Object 2 changed: the stale entry is dropped, not served.
    w.0.insert(2, 2);
    assert!(e.take_prefetched(D1, ObjectId(2), &w).is_none());
    assert_eq!(e.state(id), Some(BranchState::Committed));
    let s = e.stats();
    assert_eq!((s.promoted, s.prefetch_stale), (1, 1));
}

#[test]
fn level_a_with_nothing_promoted_aborts_as_stale() {
    let mut w = World::default();
    w.0.insert(1, 1);
    let mut e = Engine::new(EngineConfig::default());
    let id = e.admit(&cand(D1, Level::Prefetch), ctx()).unwrap();
    e.start(id).unwrap();
    let (v, b) = w.read(1);
    e.park_prefetch(id, &[(ObjectId(1), v, &b)]).unwrap();
    w.0.insert(1, 2);
    assert!(e.take_prefetched(D1, ObjectId(1), &w).is_none());
    assert_eq!(e.state(id), Some(BranchState::Aborted));
    assert_eq!(e.counters(D1).get(AbortClass::Stale), 1);
}

// ---- Property tests ----------------------------------------------------------

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// The model of one level-B branch.
struct Model {
    id: BranchId,
    domain: DomainId,
    trigger: Trigger,
    cap_gen: u64,
    tolerated: bool,
    state: BranchState,
    /// (object, version) as read, in read order.
    reads: Vec<(u64, u64)>,
    volatile: bool,
    args: Vec<u8>,
    /// What the branch computed: the bytes of each object it read.
    result: Vec<u8>,
    frames: u64,
}

const OBJECTS: u64 = 10;
const DOMAINS: u32 = 4;
const READ_CAP: usize = 6;

impl Model {
    /// What the engine must decide for `req` now: ARCHITECTURE §6, in order.
    fn expected(&self, req: &Request<'_>, w: &World, cap_gen: u64) -> Result<(), AbortDetail> {
        if req.domain != self.domain {
            return Err(AbortDetail::DomainMismatch);
        }
        if req.trigger != self.trigger {
            return Err(AbortDetail::TriggerMismatch);
        }
        if self.state == BranchState::Parked && req.args != self.args.as_slice() {
            return Err(AbortDetail::ArgsMismatch);
        }
        if cap_gen != self.cap_gen {
            return Err(AbortDetail::CapRevoked);
        }
        if self.volatile && !self.tolerated {
            return Err(AbortDetail::NonCommittable);
        }
        let mut distinct: Vec<(u64, u64)> = Vec::new();
        let mut inconsistent = None;
        for &(o, v) in &self.reads {
            match distinct.iter().find(|&&(d, _)| d == o) {
                Some(&(_, first)) if first != v => {
                    inconsistent.get_or_insert(o);
                }
                Some(_) => {}
                None => distinct.push((o, v)),
            }
        }
        if distinct.len() > READ_CAP {
            return Err(AbortDetail::ReadSetOverflow);
        }
        if let Some(o) = inconsistent {
            return Err(AbortDetail::InconsistentRead {
                object: ObjectId(o),
            });
        }
        distinct.sort();
        for (o, v) in distinct {
            if w.0[&o] != v {
                return Err(AbortDetail::StaleRead {
                    object: ObjectId(o),
                });
            }
        }
        if self.state != BranchState::Parked {
            return Err(AbortDetail::NotParked);
        }
        Ok(())
    }
}

/// M6 criterion (a): random interleavings of branch reads and concurrent
/// writes (plus revocations, memory-pressure drops, budget refills and
/// reaping), checked against a model of the commit protocol after every
/// step:
/// - every branch whose read-set went stale (or that fails any other check)
///   aborts, with the reason the model predicts;
/// - no valid branch is rejected;
/// - every committed result equals what non-speculative execution produces
///   at commit time, byte for byte;
/// - memory accounting matches, and returns to zero at the end.
#[test]
fn level_b_randomized_against_model() {
    for seed in 1..=8u64 {
        level_b_run(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    }
}

fn level_b_run(seed: u64) {
    let mut rng = Rng(seed);
    let cfg = EngineConfig {
        cap_frames: 24,
        per_domain_frames: 10,
        budget: 60,
        max_branches: 16,
        read_set_cap: READ_CAP,
        ..EngineConfig::default()
    };
    let mut e = Engine::new(cfg);
    let mut w = World::default();
    for o in 0..OBJECTS {
        w.0.insert(o, 0);
    }
    let mut cap_gen = [0u64; DOMAINS as usize];
    let mut models: Vec<Model> = Vec::new();
    let (mut commits, mut aborts_by_check) = (0u64, BTreeMap::<&'static str, u64>::new());

    for step in 0..30_000 {
        match rng.below(20) {
            // Admit.
            0..=3 => {
                let domain = DomainId(rng.below(u64::from(DOMAINS)) as u32);
                let tolerated = rng.below(4) == 0;
                let c = Candidate {
                    domain,
                    trigger: Trigger(rng.below(2)),
                    level: Level::Memoize,
                    class: if rng.below(10) == 0 {
                        OpClass::Volatile
                    } else {
                        OpClass::ReadOnly
                    },
                    confidence: if rng.below(10) == 0 { 1000 } else { 60_000 },
                    volatile_tolerated: tolerated,
                    cost: 1 + rng.below(3) as u32,
                    mem_frames: 1 + rng.below(3),
                };
                let g = cap_gen[domain.0 as usize];
                if let Ok(id) = e.admit(
                    &c,
                    AdmitContext {
                        allowed_domain: None,
                        cap_generation: g,
                    },
                ) {
                    models.push(Model {
                        id,
                        domain,
                        trigger: c.trigger,
                        cap_gen: g,
                        tolerated,
                        state: BranchState::Admitted,
                        reads: Vec::new(),
                        volatile: false,
                        args: Vec::new(),
                        result: Vec::new(),
                        frames: c.mem_frames,
                    });
                }
            }
            // Start.
            4 => {
                if let Some(m) = models.iter_mut().find(|m| m.state == BranchState::Admitted) {
                    e.start(m.id).unwrap();
                    m.state = BranchState::Running;
                }
            }
            // A running branch reads an object at its current version.
            5..=8 => {
                let running: Vec<usize> = (0..models.len())
                    .filter(|&i| models[i].state == BranchState::Running)
                    .collect();
                if !running.is_empty() {
                    let m = &mut models[running[rng.below(running.len() as u64) as usize]];
                    let o = rng.below(OBJECTS);
                    let (v, bytes) = w.read(o);
                    e.record_read(m.id, ObjectId(o), v).unwrap();
                    m.reads.push((o, v));
                    m.result.extend_from_slice(&bytes);
                }
            }
            9 => {
                if let Some(m) = models.iter_mut().find(|m| m.state == BranchState::Running) {
                    e.record_volatile(m.id).unwrap();
                    m.volatile = true;
                }
            }
            // A concurrent writer.
            10..=11 => {
                *w.0.get_mut(&rng.below(OBJECTS)).unwrap() += 1;
            }
            12 => {
                if rng.below(4) == 0 {
                    cap_gen[rng.below(u64::from(DOMAINS)) as usize] += 1;
                }
            }
            // Park.
            13..=14 => {
                if let Some(m) = models.iter_mut().find(|m| m.state == BranchState::Running) {
                    m.args = vec![b'a' + rng.below(2) as u8];
                    e.park(m.id, &m.args, &m.result).unwrap();
                    m.state = BranchState::Parked;
                }
            }
            // The real request arrives.
            15..=17 => {
                let live: Vec<usize> = (0..models.len())
                    .filter(|&i| !models[i].state.is_terminal())
                    .collect();
                if live.is_empty() {
                    continue;
                }
                let m = &mut models[live[rng.below(live.len() as u64) as usize]];
                let args = if rng.below(5) == 0 {
                    vec![b'a' + rng.below(2) as u8]
                } else {
                    m.args.clone()
                };
                let req = Request {
                    domain: if rng.below(10) == 0 {
                        DomainId(rng.below(u64::from(DOMAINS)) as u32)
                    } else {
                        m.domain
                    },
                    trigger: if rng.below(10) == 0 {
                        Trigger(rng.below(2))
                    } else {
                        m.trigger
                    },
                    args: &args,
                };
                let g = cap_gen[m.domain.0 as usize];
                let want = m.expected(&req, &w, g);
                let got = e.commit(m.id, &req, &w, g);
                match want {
                    Ok(()) => {
                        assert_eq!(got, Ok(()), "step {step}: a valid branch was rejected");
                        // The committed result is what running now would compute.
                        let now: Vec<u8> = m.reads.iter().flat_map(|&(o, _)| w.read(o).1).collect();
                        assert_eq!(e.result(m.id), Some(now.as_slice()), "step {step}");
                        m.state = BranchState::Committed;
                        commits += 1;
                    }
                    Err(d) => {
                        assert_eq!(got, Err(EngineError::Aborted(d)), "step {step}");
                        m.state = BranchState::Aborted;
                        *aborts_by_check.entry(check_name(d)).or_default() += 1;
                    }
                }
            }
            // Memory pressure.
            18 => {
                if rng.below(30) == 0 {
                    e.abort_all(AbortDetail::MemoryPressure);
                    for m in models.iter_mut().filter(|m| !m.state.is_terminal()) {
                        m.state = BranchState::Aborted;
                    }
                }
            }
            // Governor period and reaping.
            _ => {
                if rng.below(10) == 0 {
                    e.refill(GovernorInputs::default());
                }
                if rng.below(4) == 0 {
                    e.reap_finished();
                    models.retain(|m| !m.state.is_terminal());
                }
            }
        }
        // Accounting: charged frames of everything not yet reaped and not aborted.
        let want: u64 = models
            .iter()
            .filter(|m| m.state != BranchState::Aborted)
            .map(|m| m.frames)
            .sum();
        assert_eq!(e.quota_used(), want, "step {step}");
        for m in &models {
            assert_eq!(e.state(m.id), Some(m.state), "step {step}");
        }
    }
    e.abort_all(AbortDetail::Discarded);
    e.reap_finished();
    assert_eq!((e.quota_used(), e.arena_bytes(), e.branches()), (0, 0, 0));
    // The run must have exercised commits and every kind of check.
    assert!(commits > 50, "only {commits} commits");
    for name in [
        "stale",
        "mismatch",
        "revoked",
        "non-committable",
        "not-parked",
    ] {
        assert!(
            aborts_by_check.get(name).copied().unwrap_or(0) > 0,
            "no {name} aborts: {aborts_by_check:?}"
        );
    }
}

fn check_name(d: AbortDetail) -> &'static str {
    match d {
        AbortDetail::StaleRead { .. }
        | AbortDetail::InconsistentRead { .. }
        | AbortDetail::ReadSetOverflow => "stale",
        AbortDetail::DomainMismatch | AbortDetail::TriggerMismatch | AbortDetail::ArgsMismatch => {
            "mismatch"
        }
        AbortDetail::CapRevoked => "revoked",
        AbortDetail::NonCommittable => "non-committable",
        AbortDetail::NotParked => "not-parked",
        _ => "other",
    }
}

/// Level A under concurrent writes: a promoted object is always the current
/// one, a stale entry is never served, and no domain sees another's tier.
#[test]
fn level_a_randomized_against_model() {
    let mut rng = Rng(0xA5A5_1234_5678_9ABD);
    let mut e = Engine::new(EngineConfig {
        budget: 1_000_000,
        max_branches: 32,
        ..EngineConfig::default()
    });
    let mut w = World::default();
    for o in 0..OBJECTS {
        w.0.insert(o, 0);
    }
    // Model tier: (domain, object, version) entries not yet taken.
    let mut tier: Vec<(DomainId, u64, u64)> = Vec::new();
    let (mut hits, mut misses) = (0, 0);
    for step in 0..20_000 {
        match rng.below(4) {
            0 => {
                let domain = DomainId(rng.below(3) as u32);
                let Ok(id) = e.admit(&cand(domain, Level::Prefetch), ctx()) else {
                    e.reap_finished();
                    continue;
                };
                e.start(id).unwrap();
                let objs: Vec<u64> = (0..1 + rng.below(3)).map(|_| rng.below(OBJECTS)).collect();
                let mut items = Vec::new();
                for &o in &objs {
                    if items.iter().any(|&(x, _, _)| x == o) {
                        continue;
                    }
                    let (v, bytes) = w.read(o);
                    items.push((o, v, bytes));
                }
                let refs: Vec<(ObjectId, u64, &[u8])> = items
                    .iter()
                    .map(|(o, v, b)| (ObjectId(*o), *v, &b[..]))
                    .collect();
                e.park_prefetch(id, &refs).unwrap();
                for (o, v, _) in &items {
                    tier.push((domain, *o, *v));
                }
            }
            1 => {
                *w.0.get_mut(&rng.below(OBJECTS)).unwrap() += 1;
            }
            _ => {
                let domain = DomainId(rng.below(3) as u32);
                let o = rng.below(OBJECTS);
                let current = w.0[&o];
                let want = tier
                    .iter()
                    .any(|&(d, x, v)| d == domain && x == o && v == current);
                let got = e
                    .take_prefetched(domain, ObjectId(o), &w)
                    .map(|(_, b)| b.to_vec());
                match (want, got) {
                    (true, Some(bytes)) => {
                        assert_eq!(bytes, w.read(o).1.to_vec(), "step {step}: stale data");
                        hits += 1;
                    }
                    (false, None) => misses += 1,
                    (want, got) => panic!("step {step}: expected hit={want}, got {got:?}"),
                }
                // Every entry for (domain, o) is consumed: the hit, and stale ones.
                tier.retain(|&(d, x, _)| !(d == domain && x == o));
            }
        }
    }
    assert!(hits > 100 && misses > 100, "hits {hits}, misses {misses}");
}
