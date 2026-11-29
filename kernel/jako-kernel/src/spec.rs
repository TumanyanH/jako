// SPDX-License-Identifier: GPL-2.0-only
//! In-kernel speculation (M6): the learner and the speculation engine,
//! wired to the syscall path. This module covers level B (result
//! memoization) for `stat`.
//!
//! # Flow
//! 1. **Trace.** Every `stat` and `open` through a pre-opened root handle
//!    (`ROOT` or `TMP`) is fed to the in-kernel learner (ADR-0024), keyed by
//!    the app. The path is canonical (`/tmp/x`, not `x` from `TMP`), and the
//!    exact `(handle, path)` form is remembered per domain.
//! 2. **Predict and admit.** After each traced call, the learner proposes
//!    next operations. A concrete `stat` at confidence ≥ 0.6 (ADR-0025)
//!    becomes a level-B candidate. The engine decides admission: budgets,
//!    quota, and one trust domain at a time.
//! 3. **Speculate.** One kernel worker thread runs the admitted branches in
//!    the `Speculative` class and in the branch's trust domain, so core
//!    scheduling keeps it off SMT siblings of other domains (M5b). It
//!    resolves and stats the path under the tmpfs lock, with every tmpfs
//!    object read going into the branch's read-set, and parks the encoded
//!    result. The branch holds no handles and no `WRITE` right. It only
//!    reads.
//! 4. **Commit.** When the real `stat` arrives, [`serve_stat`] looks for a
//!    parked branch with the same trigger and runs the engine's five checks
//!    under the tmpfs lock: domain, exact args, capability generation,
//!    read-set versions, parked state. On success the stored result is
//!    returned. On any failure the branch is aborted and the call runs
//!    normally.
//!
//! The commit invariant (ARCHITECTURE §6) is that a committed result is
//! byte-identical to what the call would return now. The **shadow check**
//! ([`set_shadow`], used by the tests) recomputes every committed result
//! under the same lock and counts mismatches.
//!
//! # Locks
//! The order is tmpfs lock, then `SPEC`. No process-state lock is ever
//! taken while `SPEC` is held (waking the worker happens after it is
//! released).

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::proc;
use crate::vfs::{self, Node};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use jako_abi::{Errno, Handle, Stat, handles};
use jako_core::sched::Class;
use jako_fs::Ino;
use jako_fs::tmpfs::{Object, TmpFs};
use jako_intent_graph::{AppId, OpClass, OpKind, fnv1a64};
use jako_learner::{Event, Learner, Prediction, template};
use jako_speculation::{
    AbortClass, AbortDetail, AdmitContext, BranchId, Candidate, DomainId, Engine, EngineConfig,
    EngineError, EngineStats, GovernorInputs, Level, ObjectId, Refusal, Request, Trigger, Versions,
};

/// Predictions considered after each traced call.
const TOP_K: usize = 4;
/// Exact forms remembered per domain before the table is cleared.
const MAX_SEEN: usize = 512;
/// Governor period.
const REFILL_NS: u64 = 10_000_000;

/// Whether speculation is on (`spec=off` on the command line clears it).
static ENABLED: AtomicBool = AtomicBool::new(true);
static SPEC: IrqSpinLock<Option<Spec>> = IrqSpinLock::new(None);

/// Counters of the kernel side, next to the engine's own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpecStats {
    /// The engine's counters.
    pub engine: EngineStats,
    /// Calls fed to the learner.
    pub traced: u64,
    /// Branches the worker ran to completion (parked).
    pub speculated: u64,
    /// Real calls answered from a committed branch.
    pub served: u64,
    /// Real calls with a parked branch that failed a commit check.
    pub fell_back: u64,
    /// Of those, the ones whose read-set had gone stale (an object read by
    /// the branch changed or vanished).
    pub fell_back_stale: u64,
    /// Committed results that differed from a fresh computation (must be 0).
    pub shadow_mismatches: u64,
    /// Committed results the shadow check compared.
    pub shadow_checked: u64,
    /// Live branches right now.
    pub live_branches: usize,
    /// Speculative quota in use, in frames.
    pub quota_frames: u64,
    /// Branch arena bytes in use.
    pub arena_bytes: usize,
}

/// A branch waiting for the worker.
struct Job {
    id: BranchId,
    domain: u32,
    trigger: u64,
    dir: Node,
    path: String,
    args: Vec<u8>,
}

/// How an app named a path: the handle and the path relative to it.
#[derive(Clone)]
struct Exact {
    handle: u32,
    dir: Node,
    path: String,
}

struct Spec {
    engine: Engine,
    learner: Learner,
    jobs: VecDeque<Job>,
    /// The `(domain, trigger)` the worker is running now.
    inflight: Option<(u32, u64)>,
    /// Parked branches, oldest first: `(id, domain, trigger)`.
    parked: VecDeque<(BranchId, u32, u64)>,
    /// Per domain: template -> exact form.
    seen: BTreeMap<u32, BTreeMap<String, Exact>>,
    worker: Option<ThreadId>,
    /// The domain the worker serves, while it has work.
    serving: Option<u32>,
    worker_idle: bool,
    shadow: bool,
    last_refill: u64,
    stats: SpecStats,
}

impl Spec {
    fn new() -> Self {
        let mut engine = Engine::new(EngineConfig::default());
        engine.set_enabled(ENABLED.load(Ordering::Relaxed));
        Self {
            engine,
            learner: Learner::new(jako_learner::Config::default()),
            jobs: VecDeque::new(),
            inflight: None,
            parked: VecDeque::new(),
            seen: BTreeMap::new(),
            worker: None,
            serving: None,
            worker_idle: true,
            shadow: false,
            last_refill: 0,
            stats: SpecStats::default(),
        }
    }

    /// Whether a branch for `(domain, trigger)` is queued, running or parked.
    fn pending(&self, domain: u32, trigger: u64) -> bool {
        self.inflight == Some((domain, trigger))
            || self
                .jobs
                .iter()
                .any(|j| j.domain == domain && j.trigger == trigger)
            || self
                .parked
                .iter()
                .any(|&(_, d, t)| d == domain && t == trigger)
    }

    fn reap(&mut self, id: BranchId) {
        let _ = self.engine.reap(id);
        self.parked.retain(|&(p, _, _)| p != id);
    }

    /// Drop the oldest parked branch to make room.
    fn evict_oldest(&mut self) -> bool {
        match self.parked.pop_front() {
            Some((id, _, _)) => {
                let _ = self.engine.abort(id, AbortDetail::Discarded);
                let _ = self.engine.reap(id);
                true
            }
            None => false,
        }
    }
}

/// Tmpfs versions for read-set validation.
struct TmpVersions<'a>(&'a TmpFs);

impl Versions for TmpVersions<'_> {
    fn version(&self, object: ObjectId) -> Option<u64> {
        self.0.version_by_id(object.0)
    }
}

/// Start the subsystem: `enabled` is false for `spec=off`. Creates the
/// worker thread (blocked until there is work).
pub fn init(enabled: bool) -> Result<(), arch::task::TaskError> {
    ENABLED.store(enabled, Ordering::Relaxed);
    let worker = proc::spawn_blocked_kernel_thread(worker_main)?;
    let mut s = Spec::new();
    s.worker = Some(worker);
    *SPEC.lock() = Some(s);
    Ok(())
}

/// Whether speculation is on.
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Turn speculation on or off. Turning it off aborts every branch.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
    with_spec(|s| {
        s.engine.set_enabled(on);
        if !on {
            s.engine.abort_all(AbortDetail::Disabled);
            s.jobs.clear();
            s.parked.clear();
            s.engine.reap_finished();
        }
    });
}

/// Abort and free every branch, and drop all queued work.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn discard_all() {
    with_spec(|s| {
        s.engine.abort_all(AbortDetail::Discarded);
        s.jobs.clear();
        s.parked.clear();
        s.engine.reap_finished();
    });
}

/// Recompute every committed result and count mismatches (tests).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_shadow(on: bool) {
    with_spec(|s| s.shadow = on);
}

/// Forget everything learned and reset all counters (tests, between runs,
/// with no app running). Every branch is aborted, and the call waits (at
/// most 1 s) for the worker to finish the branch it is running.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset() {
    with_spec(|s| {
        s.jobs.clear();
        s.engine.abort_all(AbortDetail::Discarded);
    });
    for _ in 0..1000 {
        if with_spec(|s| s.inflight.is_none()).unwrap_or(true) {
            break;
        }
        proc::sleep_ticks(1);
    }
    with_spec(|s| {
        let fresh = Spec {
            worker: s.worker,
            worker_idle: s.worker_idle,
            shadow: s.shadow,
            ..Spec::new()
        };
        *s = fresh;
    });
}

/// Current counters.
pub fn stats() -> SpecStats {
    with_spec(|s| {
        let mut st = s.stats;
        st.engine = s.engine.stats();
        st.live_branches = s.engine.branches();
        st.quota_frames = s.engine.quota_used();
        st.arena_bytes = s.engine.arena_bytes();
        st
    })
    .unwrap_or_default()
}

fn with_spec<R>(f: impl FnOnce(&mut Spec) -> R) -> Option<R> {
    SPEC.lock().as_mut().map(f)
}

/// A domain ended: abort and free its branches, drop its queued work.
pub fn forget_domain(domain: u32) {
    with_spec(|s| {
        s.engine
            .abort_domain(DomainId(domain), AbortDetail::Discarded);
        s.jobs.retain(|j| j.domain != domain);
        s.parked.retain(|&(_, d, _)| d != domain);
        s.seen.remove(&domain);
        s.engine.reap_finished();
    });
}

// ---- encoding ----------------------------------------------------------------

fn trigger_of(op: OpKind, handle: u32, path: &str) -> u64 {
    let mut key = Vec::new();
    if key.try_reserve(5 + path.len()).is_err() {
        return 0;
    }
    key.push(op as u8);
    key.extend_from_slice(&handle.to_le_bytes());
    key.extend_from_slice(path.as_bytes());
    fnv1a64(&key)
}

fn args_of(handle: u32, path: &str) -> Option<Vec<u8>> {
    let mut a = Vec::new();
    a.try_reserve_exact(4 + path.len()).ok()?;
    a.extend_from_slice(&handle.to_le_bytes());
    a.extend_from_slice(path.as_bytes());
    Some(a)
}

fn encode_result(r: &Result<Stat, Errno>) -> Vec<u8> {
    let mut out = Vec::new();
    if out.try_reserve_exact(1 + Stat::SIZE).is_err() {
        return out;
    }
    match r {
        Ok(st) => {
            out.push(0);
            out.extend_from_slice(&st.encode());
        }
        Err(e) => {
            out.push(1);
            out.extend_from_slice(&e.to_return().to_le_bytes());
        }
    }
    out
}

fn decode_result(b: &[u8]) -> Option<Result<Stat, Errno>> {
    match b.split_first()? {
        (0, rest) => Some(Ok(Stat::decode(rest)?)),
        (1, rest) => {
            let raw = u64::from_le_bytes(rest.try_into().ok()?);
            Some(Err(Errno::result(raw).err()?))
        }
        _ => None,
    }
}

/// The canonical absolute path of `path` from a pre-opened root handle, or
/// `None` for any other directory (not traced).
fn canonical(handle: u32, dir: Node, path: &str) -> Option<String> {
    let base = match (Handle(handle), dir) {
        (handles::ROOT, Node::Init(Ino::ROOT)) => "",
        (handles::TMP, Node::Tmp(Ino::ROOT)) => "/tmp",
        _ => return None,
    };
    let mut c = String::new();
    c.try_reserve(base.len() + 1 + path.len()).ok()?;
    c.push_str(base);
    c.push('/');
    c.push_str(path.trim_start_matches('/'));
    Some(c)
}

// ---- the syscall side ----------------------------------------------------------

/// The caller's trust domain, app and capability generation.
fn caller() -> Option<(u32, AppId, u64)> {
    proc::with_current(|p| (p.domain, AppId(p.app), p.handles.generation()))
}

/// Serve a real `stat(handle, path)` from a parked branch, if one commits.
/// `None` means: run the call normally.
pub fn serve_stat(handle: u32, dir: Node, path: &str) -> Option<Result<Stat, Errno>> {
    if !enabled() {
        return None;
    }
    let (domain, _, cap_generation) = caller()?;
    let trigger = trigger_of(OpKind::Stat, handle, path);
    let args = args_of(handle, path)?;
    vfs::with_tmp(|tmp| {
        let mut guard = SPEC.lock();
        let Some(s) = guard.as_mut() else {
            return Ok(None);
        };
        let Some(id) = s.engine.find_parked(DomainId(domain), Trigger(trigger)) else {
            return Ok(None);
        };
        let req = Request {
            domain: DomainId(domain),
            trigger: Trigger(trigger),
            args: &args,
        };
        let committed = s.engine.commit(id, &req, &TmpVersions(tmp), cap_generation);
        let result = match committed {
            Ok(()) => s.engine.result(id).and_then(decode_result),
            Err(EngineError::Aborted(d)) if d.class() == AbortClass::Stale => {
                s.stats.fell_back_stale += 1;
                None
            }
            Err(_) => None,
        };
        s.reap(id);
        let Some(result) = result else {
            s.stats.fell_back += 1;
            return Ok(None);
        };
        s.stats.served += 1;
        if s.shadow {
            s.stats.shadow_checked += 1;
            let fresh = vfs::stat_path_in(tmp, dir, path, &mut ());
            if fresh != result {
                s.stats.shadow_mismatches += 1;
            }
        }
        Ok(Some(result))
    })
    .ok()
    .flatten()
}

/// Feed a completed call to the learner and admit what it predicts next.
pub fn observe(op: OpKind, handle: u32, dir: Node, path: &str) {
    if !enabled() {
        return;
    }
    let Some(canon) = canonical(handle, dir, path) else {
        return;
    };
    let Some((domain, app, cap_generation)) = caller() else {
        return;
    };
    let now = arch::timer::now_ns();
    let wake = with_spec(|s| {
        s.stats.traced += 1;
        if now.saturating_sub(s.last_refill) >= REFILL_NS {
            s.last_refill = now;
            s.engine.refill(GovernorInputs::default());
        }
        let first = !s.seen.contains_key(&domain);
        if first {
            let _ = s
                .learner
                .observe(app, now, Event::Trigger(jako_learner::Trigger::AppStart));
        }
        let node = s.learner.observe(app, now, Event::Op { op, path: &canon });
        remember(s, domain, app, node.ok().flatten(), handle, dir, path);
        admit_predictions(s, domain, app, cap_generation);
        start_worker(s)
    })
    .flatten();
    if let Some((worker, dom)) = wake {
        proc::wake(worker, Class::Speculative, dom);
    }
}

/// Remember the exact form of the template `node` stands for.
fn remember(
    s: &mut Spec,
    domain: u32,
    app: AppId,
    node: Option<jako_learner::NodeId>,
    handle: u32,
    dir: Node,
    path: &str,
) {
    let Some(node) = node else {
        return;
    };
    let Some((_, tpl)) = s.learner.model(app).and_then(|m| m.describe(node)) else {
        return;
    };
    if !template::is_concrete(tpl) {
        return;
    }
    let tpl = String::from(tpl);
    let table = s.seen.entry(domain).or_default();
    if table.len() >= MAX_SEEN && !table.contains_key(&tpl) {
        table.clear();
    }
    table.insert(
        tpl,
        Exact {
            handle,
            dir,
            path: String::from(path),
        },
    );
}

fn admit_predictions(s: &mut Spec, domain: u32, app: AppId, cap_generation: u64) {
    let mut preds = [Prediction::default(); TOP_K];
    let n = s.learner.predict(app, &mut preds);
    for p in preds.iter().take(n) {
        let Some((OpKind::Stat, tpl)) = s.learner.model(app).and_then(|m| m.describe(p.node))
        else {
            continue;
        };
        let Some(exact) = s.seen.get(&domain).and_then(|t| t.get(tpl)).cloned() else {
            continue;
        };
        let trigger = trigger_of(OpKind::Stat, exact.handle, &exact.path);
        if s.pending(domain, trigger) {
            continue;
        }
        let Some(args) = args_of(exact.handle, &exact.path) else {
            continue;
        };
        let candidate = Candidate {
            domain: DomainId(domain),
            trigger: Trigger(trigger),
            level: Level::Memoize,
            class: OpClass::ReadOnly,
            confidence: (u32::from(p.confidence_bp) * 65536 / 10_000).min(65535) as u16,
            volatile_tolerated: false,
            cost: 1,
            mem_frames: 1,
        };
        let ctx = AdmitContext {
            allowed_domain: s.serving.map(DomainId),
            cap_generation,
        };
        let mut admitted = s.engine.admit(&candidate, ctx);
        if admitted == Err(Refusal::TooManyBranches) && s.evict_oldest() {
            admitted = s.engine.admit(&candidate, ctx);
        }
        let Ok(id) = admitted else {
            continue;
        };
        s.serving = Some(domain);
        if s.jobs.try_reserve(1).is_err() {
            let _ = s.engine.abort(id, AbortDetail::OutOfMemory);
            let _ = s.engine.reap(id);
            continue;
        }
        s.jobs.push_back(Job {
            id,
            domain,
            trigger,
            dir: exact.dir,
            path: exact.path,
            args,
        });
    }
}

/// If the worker is idle and there is work, mark it busy and say whom to
/// wake, in which domain.
fn start_worker(s: &mut Spec) -> Option<(ThreadId, u32)> {
    let job = s.jobs.front()?;
    if !s.worker_idle {
        return None;
    }
    s.worker_idle = false;
    Some((s.worker?, job.domain))
}

// ---- the worker ------------------------------------------------------------------

fn worker_main() -> ! {
    loop {
        let job = with_spec(|s| {
            let job = s.jobs.pop_front();
            match &job {
                Some(j) => s.inflight = Some((j.domain, j.trigger)),
                None => {
                    s.inflight = None;
                    s.serving = None;
                    s.worker_idle = true;
                }
            }
            job
        })
        .flatten();
        match job {
            Some(job) => run_job(job),
            None => proc::block_current(),
        }
    }
}

/// Run one level-B `stat` branch and park its result.
fn run_job(job: Job) {
    let started = with_spec(|s| s.engine.start(job.id).is_ok()).unwrap_or(false);
    if !started {
        with_spec(|s| s.reap(job.id));
        return;
    }
    let mut reads: Vec<(u64, u64)> = Vec::new();
    let mut overflow = false;
    let result = vfs::with_tmp(|tmp| {
        let mut rec = |o: Object, v: u64| {
            if reads.try_reserve(1).is_ok() {
                reads.push((o.id(), v));
            } else {
                overflow = true;
            }
        };
        Ok(vfs::stat_path_in(tmp, job.dir, &job.path, &mut rec))
    })
    .unwrap_or(Err(Errno::NoEnt));
    let encoded = encode_result(&result);
    with_spec(|s| {
        s.inflight = None;
        let mut ok = !overflow && !encoded.is_empty();
        for &(o, v) in &reads {
            ok &= s.engine.record_read(job.id, ObjectId(o), v).is_ok();
        }
        if ok && s.engine.park(job.id, &job.args, &encoded).is_ok() {
            s.stats.speculated += 1;
            if s.parked.try_reserve(1).is_ok() {
                s.parked.push_back((job.id, job.domain, job.trigger));
                return;
            }
        }
        // Aborted meanwhile (the domain ended, memory ran out): free it.
        let _ = s.engine.abort(job.id, AbortDetail::OutOfMemory);
        s.reap(job.id);
    });
}
