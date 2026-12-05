// SPDX-License-Identifier: GPL-2.0-only
//! In-kernel speculation: the learner and the speculation engine, wired to
//! the syscall path (M6, extended in M7).
//!
//! - **Level B** (result memoization) for `stat` by path.
//! - **Level A** (prefetch) for files on the document disk: the pages of a
//!   predicted `open` are read into the domain's speculative tier and
//!   promoted into the shared page cache when the real read asks for them.
//!
//! # Flow
//! 1. **Trace.** Every `stat` and `open` through a pre-opened root handle
//!    (`ROOT` or `TMP`) is fed to the in-kernel learner (ADR-0024), keyed by
//!    the app. The path is canonical (`/tmp/x`, not `x` from `TMP`), and the
//!    exact `(handle, path)` form is remembered per app. Triggers are fed
//!    too: `AppStart` before a domain's first call, and `Input(code)` when
//!    the scripted keyboard delivers a key (`crate::input`).
//! 2. **Predict and admit.** Predictions come from two places:
//!    - after each traced call: the next operation, plus up to
//!      [`LOOKAHEAD`] more steps along the learned successors, with the
//!      confidences multiplied;
//!    - when an app blocks waiting for input ([`before_trigger`]): what the
//!      episode the next key starts with, given the current state
//!      (cross-trigger rows), with the same lookahead.
//!
//!    A concrete `stat` becomes a level-B candidate, and an `open` of a
//!    disk file a level-A one. Each app has its own **adaptive threshold**
//!    (ADR-0025): it starts at 0.6, and every 16 finished branches it moves
//!    down 0.05 (to 0.25 at least) when at least 60% of them were useful,
//!    and up 0.05 (to 0.9 at most) when fewer than 35% were. The engine
//!    decides the rest: budgets, quota, and one trust domain at a time.
//! 3. **Speculate.** One kernel worker thread runs the admitted branches in
//!    the `Speculative` class and in the branch's trust domain, so core
//!    scheduling keeps it off SMT siblings of other domains (M5b). It holds
//!    no handles and no `WRITE` right. It only reads.
//!    - Level B: it resolves and stats the path under the tmpfs lock, with
//!      every tmpfs object read going into the read-set, and parks the
//!      encoded result.
//!    - Level A: it reads the file's uncached pages from the device into
//!      frames from the speculative pool (charged to the domain), and parks
//!      them as the branch's tier.
//! 4. **Commit.**
//!    - Level B: when the real `stat` arrives, [`serve_stat`] runs the
//!      engine's five checks under the tmpfs lock. On success the stored
//!      result is returned. On any failure the branch is aborted and the
//!      call runs normally.
//!    - Level A: a real read that misses the page cache asks
//!      [`take_page`]. A parked page of the same domain at its current
//!      version is promoted: its frame leaves the pool and joins the cache.
//!
//! The commit invariant (ARCHITECTURE §6) is that a committed result is
//! byte-identical to what the call would return now. The **shadow check**
//! ([`set_shadow`], used by the tests) recomputes every committed level-B
//! result under the same lock and counts mismatches. Level-A pages are the
//! device's own bytes of a read-only disk.
//!
//! # Accounting
//! The worker's CPU time per branch (excluding device waits) is added to
//! **useful** when the branch committed or served at least one page, and
//! to **wasted** otherwise.
//!
//! # Memory
//! Every frame a branch holds comes from the speculative pool
//! (`arch::mm::speculative`, 32 MiB with half per domain, ADR-0025): one per
//! level-B branch, one per prefetched page. It is freed when the branch is
//! reaped, or promoted into the page cache, so pool usage returns to
//! baseline with the branches.
//!
//! The **memory-pressure dropper** aborts every branch and frees its frames:
//! - at once, when memory pressure is signalled ([`memory_pressure`]; the
//!   tests inject it this way);
//! - on CPU 0's timer tick (every 1 ms), when the free frames are below a
//!   watermark (default 4 MiB).
//!
//! No branch is admitted while memory is below the watermark.
//!
//! # Budget
//! The governor's budget per 10 ms period is `spec_budget=N` on the command
//! line (default 1000). Its power and thermal inputs are simulated
//! ([`set_power`]). An allowance of 0 (budget 0, a low battery, critical
//! heat) admits nothing, so the worker is never dispatched.
//!
//! # Locks
//! The order is tmpfs lock, then `SPEC`, then the page cache's lock. No
//! process-state lock is ever taken while `SPEC` is held (waking the worker
//! happens after it is released). Paths are resolved under `SPEC` only on
//! the document disk, which takes no tmpfs lock.

use crate::arch;
use crate::arch::mm::dma::DmaBuf;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::docs;
use crate::proc;
use crate::vfs::{self, Node};
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use jako_abi::{Errno, FileKind, Handle, Stat, handles};
use jako_core::sched::Class;
use jako_fs::Ino;
use jako_fs::tmpfs::{Object, TmpFs};
use jako_intent_graph::{AppId, NodeId, OpClass, OpKind, fnv1a64};
use jako_learner::{Event, Learner, Prediction, template};
use jako_speculation::{
    AbortClass, AbortDetail, AdmitContext, BranchId, BranchState, Candidate, DomainId, Engine,
    EngineConfig, EngineError, EngineStats, GovernorInputs, Level, ObjectId, Refusal, Request,
    Trigger, Versions,
};

/// Predictions considered at each point.
const TOP_K: usize = 4;
/// Successors followed per step of lookahead.
const SUCC_K: usize = 2;
/// Steps of lookahead beyond the next operation.
pub const LOOKAHEAD: usize = 3;
/// Candidates considered at once (next operation plus lookahead).
const MAX_CANDIDATES: usize = 16;
/// Exact forms remembered per app before the table is cleared.
const MAX_SEEN: usize = 1024;
/// Governor period.
const REFILL_NS: u64 = 10_000_000;
/// Pages one level-A branch prefetches at most.
const MAX_PREFETCH_PAGES: usize = 64;

/// The adaptive threshold (1/65536 units, ADR-0025).
pub const THRESHOLD_START: u16 = 39_322;
const THRESHOLD_FLOOR: u16 = 16_384;
const THRESHOLD_CEIL: u16 = 58_982;
const THRESHOLD_STEP: u16 = 3_277;
const TUNE_WINDOW: u32 = 16;

/// Whether speculation is on (`spec=off` on the command line clears it).
static ENABLED: AtomicBool = AtomicBool::new(true);
/// Governor budget per period (`spec_budget=N`).
static BUDGET: AtomicU32 = AtomicU32::new(1_000);
/// Live branches, readable without the lock (the tick checks it).
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// Free frames below which every branch is dropped (default 4 MiB).
static WATERMARK: AtomicU64 = AtomicU64::new(1024);
static SPEC: IrqSpinLock<Option<Spec>> = IrqSpinLock::new(None);

/// Counters of the kernel side, next to the engine's own.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SpecStats {
    /// The engine's counters.
    pub engine: EngineStats,
    /// Calls fed to the learner.
    pub traced: u64,
    /// Branches the worker ran to completion (parked), both levels.
    pub speculated: u64,
    /// Of those, level-A (prefetch) branches.
    pub prefetches: u64,
    /// Real calls answered from a committed level-B branch.
    pub served: u64,
    /// Real calls with a parked level-B branch that failed a commit check.
    pub fell_back: u64,
    /// Of those, the ones whose read-set had gone stale (an object read by
    /// the branch changed or vanished).
    pub fell_back_stale: u64,
    /// Committed results that differed from a fresh computation (must be 0).
    pub shadow_mismatches: u64,
    /// Committed results the shadow check compared.
    pub shadow_checked: u64,
    /// Pages level-A branches read into the tier.
    pub pages_prefetched: u64,
    /// Pages promoted from the tier into the page cache by real reads.
    pub pages_served: u64,
    /// Finished branches that were useful (committed, or served a page).
    pub useful: u64,
    /// Finished branches that were not.
    pub wasted: u64,
    /// Worker CPU time on useful branches, in nanoseconds.
    pub cpu_useful_ns: u64,
    /// Worker CPU time on wasted branches, in nanoseconds.
    pub cpu_wasted_ns: u64,
    /// Candidates below their app's adaptive threshold.
    pub below_threshold: u64,
    /// Highest speculative-pool usage seen, in frames.
    pub pool_high_water: u64,
    /// Live branches right now.
    pub live_branches: usize,
    /// Speculative quota in use, in frames.
    pub quota_frames: u64,
    /// Branch arena bytes in use.
    pub arena_bytes: usize,
    /// Speculative-pool frames held by branches.
    pub pool_frames: u64,
    /// Times the memory-pressure dropper fired.
    pub pressure_drops: u64,
    /// Branches it aborted.
    pub pressure_aborted: u64,
    /// Predictions not admitted because memory was below the watermark.
    pub pressure_refused: u64,
}

/// What a branch does.
enum Work {
    /// Level B: `stat` of `path` from `dir`, parked with `args`.
    Stat {
        dir: Node,
        path: String,
        args: Vec<u8>,
    },
    /// Level A: read these pages of a disk file.
    Prefetch { ino: Ino, pages: Vec<u64> },
}

/// A branch waiting for the worker.
struct Job {
    id: BranchId,
    domain: u32,
    trigger: u64,
    work: Work,
}

/// How an app named a path: the handle and the path relative to it.
#[derive(Clone)]
struct Exact {
    handle: u32,
    dir: Node,
    path: String,
}

/// A pool frame a branch holds: a level-B result frame (`object: None`)
/// or a prefetched page.
struct Held {
    id: BranchId,
    domain: u32,
    object: Option<ObjectId>,
    buf: DmaBuf,
}

/// Worker CPU time of a branch, until it finishes.
struct Cpu {
    id: BranchId,
    app: AppId,
    ns: u64,
}

/// An app's adaptive threshold and its current window of outcomes.
#[derive(Clone, Copy)]
struct Tune {
    threshold: u16,
    useful: u32,
    total: u32,
}

impl Default for Tune {
    fn default() -> Self {
        Self {
            threshold: THRESHOLD_START,
            useful: 0,
            total: 0,
        }
    }
}

struct Spec {
    engine: Engine,
    learner: Learner,
    jobs: VecDeque<Job>,
    /// The `(domain, trigger)` the worker is running now.
    inflight: Option<(u32, u64)>,
    /// Parked branches, oldest first: `(id, domain, trigger)`.
    parked: VecDeque<(BranchId, u32, u64)>,
    /// Per app: template -> exact form.
    seen: BTreeMap<u64, BTreeMap<String, Exact>>,
    /// Domains that have started (fed `AppStart`).
    started: Vec<u32>,
    worker: Option<ThreadId>,
    /// The domain the worker serves, while it has work.
    serving: Option<u32>,
    worker_idle: bool,
    shadow: bool,
    last_refill: u64,
    /// Simulated power and thermal inputs of the governor.
    power: GovernorInputs,
    held: Vec<Held>,
    cpu: Vec<Cpu>,
    /// Level-A branches that served at least one page.
    served_branches: Vec<BranchId>,
    tune: BTreeMap<u64, Tune>,
    stats: SpecStats,
}

impl Spec {
    fn new() -> Self {
        let mut engine = Engine::new(EngineConfig {
            budget: BUDGET.load(Ordering::Relaxed),
            threshold: THRESHOLD_FLOOR,
            ..EngineConfig::default()
        });
        engine.set_enabled(ENABLED.load(Ordering::Relaxed));
        Self {
            engine,
            learner: Learner::new(learner_config()),
            jobs: VecDeque::new(),
            inflight: None,
            parked: VecDeque::new(),
            seen: BTreeMap::new(),
            started: Vec::new(),
            worker: None,
            serving: None,
            worker_idle: true,
            shadow: false,
            last_refill: 0,
            power: GovernorInputs::default(),
            held: Vec::new(),
            cpu: Vec::new(),
            served_branches: Vec::new(),
            tune: BTreeMap::new(),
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

    /// Book the outcome of every finished branch that has CPU time on
    /// record, and tune its app's threshold. Must run before reaping.
    fn account(&mut self) {
        let mut i = 0;
        while let Some(c) = self.cpu.get(i) {
            let state = self.engine.state(c.id);
            if matches!(
                state,
                Some(BranchState::Admitted | BranchState::Running | BranchState::Parked)
            ) {
                i += 1;
                continue;
            }
            let c = self.cpu.swap_remove(i);
            let useful =
                state == Some(BranchState::Committed) || self.served_branches.contains(&c.id);
            self.served_branches.retain(|&b| b != c.id);
            if useful {
                self.stats.useful += 1;
                self.stats.cpu_useful_ns += c.ns;
            } else {
                self.stats.wasted += 1;
                self.stats.cpu_wasted_ns += c.ns;
            }
            let t = self.tune.entry(c.app.0).or_default();
            t.total += 1;
            t.useful += u32::from(useful);
            if t.total >= TUNE_WINDOW {
                let precision_bp = t.useful * 10_000 / t.total;
                if precision_bp >= 6_000 {
                    t.threshold = t
                        .threshold
                        .saturating_sub(THRESHOLD_STEP)
                        .max(THRESHOLD_FLOOR);
                } else if precision_bp < 3_500 {
                    t.threshold = t
                        .threshold
                        .saturating_add(THRESHOLD_STEP)
                        .min(THRESHOLD_CEIL);
                }
                t.useful = 0;
                t.total = 0;
            }
        }
    }

    /// Free a finished branch and its pool frames.
    fn reap(&mut self, id: BranchId) {
        self.account();
        let _ = self.engine.reap(id);
        if self.engine.state(id).is_none() {
            self.release(id);
        }
        self.parked.retain(|&(p, _, _)| p != id);
    }

    /// Free the frames `id` still holds.
    fn release(&mut self, id: BranchId) {
        self.held.retain(|h| h.id != id);
    }

    /// Free every finished branch and the frames of branches that are gone.
    fn sweep(&mut self) {
        self.account();
        self.engine.reap_finished();
        let engine = &self.engine;
        self.held.retain(|h| engine.state(h.id).is_some());
        self.parked.retain(|&(id, _, _)| engine.state(id).is_some());
    }

    /// Abort every branch, drop queued work, and free everything.
    fn drop_all(&mut self, detail: AbortDetail) -> usize {
        let n = self.engine.abort_all(detail);
        self.jobs.clear();
        self.sweep();
        n
    }

    /// Drop the oldest parked branch to make room.
    fn evict_oldest(&mut self) -> bool {
        match self.parked.pop_front() {
            Some((id, _, _)) => {
                let _ = self.engine.abort(id, AbortDetail::Discarded);
                self.reap(id);
                true
            }
            None => false,
        }
    }

    fn threshold(&self, app: AppId) -> u16 {
        self.tune
            .get(&app.0)
            .map_or(THRESHOLD_START, |t| t.threshold)
    }

    fn note_pool(&mut self) {
        let used = arch::mm::speculative::stats().used;
        self.stats.pool_high_water = self.stats.pool_high_water.max(used);
    }
}

/// The kernel learner's configuration. Speculation needs concrete paths,
/// so the extension-class rule (which turns `notes/a.md`, `notes/b.md`, ...
/// into `notes/<*>.md` after 64 names, ARCHITECTURE §11) is off: a
/// collapsed template can never be prefetched. The per-app memory cap
/// (1 MiB, ADR-0017) still bounds the model.
fn learner_config() -> jako_learner::Config {
    jako_learner::Config {
        collapse_after: 0,
        ..jako_learner::Config::default()
    }
}

/// Tmpfs versions for read-set validation.
struct TmpVersions<'a>(&'a TmpFs);

impl Versions for TmpVersions<'_> {
    fn version(&self, object: ObjectId) -> Option<u64> {
        self.0.version_by_id(object.0)
    }
}

/// Document-disk versions: the disk is read-only, so every page is at 1.
struct DiskVersions;

impl Versions for DiskVersions {
    fn version(&self, _: ObjectId) -> Option<u64> {
        Some(1)
    }
}

/// The object id of page `page` of disk file `ino`.
fn page_id(ino: Ino, page: u64) -> ObjectId {
    ObjectId((0xD << 60) | ((ino.0 & 0xFFFF_FFFF) << 24) | (page & 0xFF_FFFF))
}

/// Start the subsystem: `enabled` is false for `spec=off`, and `budget` is
/// the governor's budget per period (`spec_budget=N`). Creates the worker
/// thread (blocked until there is work).
pub fn init(enabled: bool, budget: u32) -> Result<(), arch::task::TaskError> {
    ENABLED.store(enabled, Ordering::Relaxed);
    BUDGET.store(budget, Ordering::Relaxed);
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
            s.drop_all(AbortDetail::Disabled);
        }
    });
}

/// Abort and free every branch, and drop all queued work.
pub fn discard_all() {
    with_spec(|s| {
        s.drop_all(AbortDetail::Discarded);
    });
}

/// Set the governor's budget per period. It takes effect at the next
/// [`reset`] (tests) or boot (`spec_budget=N`).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_budget(budget: u32) {
    BUDGET.store(budget, Ordering::Relaxed);
}

/// Set the simulated power and thermal inputs, and start a governor period
/// with them at once. An allowance of 0 aborts every running branch.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_power(inputs: GovernorInputs) {
    with_spec(|s| {
        s.power = inputs;
        s.engine.refill(inputs);
        s.sweep();
    });
}

/// Memory pressure: abort every branch and free its pool frames now.
/// Callable from any context, including interrupts. Returns how many
/// branches were aborted.
pub fn memory_pressure() -> usize {
    with_spec(|s| {
        let n = s.drop_all(AbortDetail::MemoryPressure);
        s.stats.pressure_drops += 1;
        s.stats.pressure_aborted += n as u64;
        n
    })
    .unwrap_or(0)
}

/// Set the free-frame watermark of the memory-pressure dropper.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_watermark(frames: u64) {
    WATERMARK.store(frames, Ordering::Relaxed);
}

/// Whether free memory is below the watermark.
fn low_memory() -> bool {
    arch::mm::free_frame_count() < WATERMARK.load(Ordering::Relaxed)
}

/// The watermark check of the memory-pressure dropper (CPU 0's timer
/// tick, interrupt context).
pub fn on_tick() {
    if LIVE.load(Ordering::Relaxed) == 0 {
        return;
    }
    if low_memory() {
        memory_pressure();
    }
}

/// The coarse abort counters of `domain` (ADR-0026), in [`AbortClass`]
/// order: stale, mismatch, budget, policy.
pub fn counters(domain: u32) -> [u64; 4] {
    with_spec(|s| {
        let c = s.engine.counters(DomainId(domain));
        [
            AbortClass::Stale,
            AbortClass::Mismatch,
            AbortClass::Budget,
            AbortClass::Policy,
        ]
        .map(|k| c.get(k))
    })
    .unwrap_or_default()
}

/// The current adaptive threshold of the app named `name` (1/65536).
pub fn threshold_of(name: &str) -> u16 {
    with_spec(|s| s.threshold(AppId(fnv1a64(name.as_bytes())))).unwrap_or(THRESHOLD_START)
}

/// Recompute every committed result and count mismatches (tests).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_shadow(on: bool) {
    with_spec(|s| s.shadow = on);
}

/// Wait (at most 1 s) until the worker has finished the branch it runs.
pub fn wait_idle() {
    for _ in 0..1000 {
        if with_spec(|s| s.inflight.is_none() && s.jobs.is_empty()).unwrap_or(true) {
            return;
        }
        proc::sleep_ticks(1);
    }
}

/// Forget everything learned and reset all counters (tests, between runs,
/// with no app running). Every branch is aborted, and the call waits (at
/// most 1 s) for the worker to finish the branch it is running.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset() {
    with_spec(|s| {
        s.drop_all(AbortDetail::Discarded);
    });
    wait_idle();
    with_spec(|s| {
        s.sweep();
        let fresh = Spec {
            worker: s.worker,
            worker_idle: s.worker_idle,
            shadow: s.shadow,
            power: s.power,
            ..Spec::new()
        };
        *s = fresh;
    });
}

/// Reset the counters, keeping what was learned and the thresholds (the
/// demo, between sessions).
pub fn reset_stats() {
    with_spec(|s| {
        let high = arch::mm::speculative::stats().used;
        s.stats = SpecStats {
            pool_high_water: high,
            ..SpecStats::default()
        };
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
        st.pool_frames = s.held.len() as u64;
        st
    })
    .unwrap_or_default()
}

fn with_spec<R>(f: impl FnOnce(&mut Spec) -> R) -> Option<R> {
    let mut guard = SPEC.lock();
    let s = guard.as_mut()?;
    let r = f(s);
    LIVE.store(s.engine.branches(), Ordering::Relaxed);
    Some(r)
}

/// A domain ended: abort and free its branches, drop its queued work.
/// What its app taught the learner stays.
pub fn forget_domain(domain: u32) {
    with_spec(|s| {
        s.engine
            .abort_domain(DomainId(domain), AbortDetail::Discarded);
        s.jobs.retain(|j| j.domain != domain);
        s.parked.retain(|&(_, d, _)| d != domain);
        s.started.retain(|&d| d != domain);
        s.sweep();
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
        // The namespace root (M10), and the session's `/tmp`.
        (handles::ROOT, Node::Ns(_, 0)) => "",
        (handles::TMP, Node::Tmp(_)) => "/tmp",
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
        LIVE.store(s.engine.branches(), Ordering::Relaxed);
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

/// A real read of the current domain missed the page cache: take page
/// `page` of disk file `ino` from the domain's tier, if a parked prefetch
/// holds it. The frame is promoted out of the pool.
pub fn take_page(domain: u32, ino: Ino, page: u64) -> Option<DmaBuf> {
    if !enabled() {
        return None;
    }
    let object = page_id(ino, page);
    with_spec(|s| {
        if !s
            .held
            .iter()
            .any(|h| h.domain == domain && h.object == Some(object))
        {
            return None;
        }
        let (branch, _) = s
            .engine
            .take_prefetched(DomainId(domain), object, &DiskVersions)?;
        let i = s
            .held
            .iter()
            .position(|h| h.id == branch && h.object == Some(object))?;
        let held = s.held.swap_remove(i);
        s.stats.pages_served += 1;
        if !s.served_branches.contains(&branch) && s.served_branches.try_reserve(1).is_ok() {
            s.served_branches.push(branch);
        }
        s.sweep();
        Some(held.buf.promote())
    })
    .flatten()
}

/// Whether the domain's tier holds page `page` of disk file `ino`.
pub fn has_page(domain: u32, ino: Ino, page: u64) -> bool {
    let object = page_id(ino, page);
    with_spec(|s| {
        s.held
            .iter()
            .any(|h| h.domain == domain && h.object == Some(object))
    })
    .unwrap_or(false)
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
        refill(s, now);
        if !s.started.contains(&domain) && s.started.try_reserve(1).is_ok() {
            s.started.push(domain);
            let _ = s
                .learner
                .observe(app, now, Event::Trigger(jako_learner::Trigger::AppStart));
        }
        let node = s.learner.observe(app, now, Event::Op { op, path: &canon });
        remember(s, app, node.ok().flatten(), handle, dir, path);
        let mut preds = [Prediction::default(); TOP_K];
        let n = s.learner.predict(app, &mut preds);
        admit_all(
            s,
            domain,
            app,
            cap_generation,
            preds.get(..n).unwrap_or(&[]),
        );
        start_worker(s)
    })
    .flatten();
    if let Some((worker, dom)) = wake {
        proc::wake_as(worker, Class::Speculative, dom);
    }
}

/// The current app is about to wait for `trigger` (it blocks for input):
/// speculate on the episode the trigger will start.
pub fn before_trigger(trigger: jako_learner::Trigger) {
    if !enabled() {
        return;
    }
    let Some((domain, app, cap_generation)) = caller() else {
        return;
    };
    let now = arch::timer::now_ns();
    let wake = with_spec(|s| {
        refill(s, now);
        let mut preds = [Prediction::default(); TOP_K];
        let n = s.learner.predict_trigger(app, trigger, &mut preds);
        admit_all(
            s,
            domain,
            app,
            cap_generation,
            preds.get(..n).unwrap_or(&[]),
        );
        start_worker(s)
    })
    .flatten();
    if let Some((worker, dom)) = wake {
        proc::wake_as(worker, Class::Speculative, dom);
    }
}

/// The current app received `trigger` (a key): start a new episode.
pub fn on_trigger(trigger: jako_learner::Trigger) {
    if !enabled() {
        return;
    }
    let Some((_, app, _)) = caller() else {
        return;
    };
    let now = arch::timer::now_ns();
    with_spec(|s| {
        let _ = s.learner.observe(app, now, Event::Trigger(trigger));
    });
}

fn refill(s: &mut Spec, now: u64) {
    if now.saturating_sub(s.last_refill) >= REFILL_NS {
        s.last_refill = now;
        let power = s.power;
        s.engine.refill(power);
        s.sweep();
    }
}

/// Remember the exact form of the template `node` stands for.
fn remember(s: &mut Spec, app: AppId, node: Option<NodeId>, handle: u32, dir: Node, path: &str) {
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
    let table = s.seen.entry(app.0).or_default();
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

/// The first predictions, plus their learned successors up to
/// [`LOOKAHEAD`] steps on, each with the product of the confidences along
/// the way (basis points).
fn with_lookahead(s: &Spec, app: AppId, first: &[Prediction]) -> Vec<(NodeId, u16)> {
    let mut out: Vec<(NodeId, u16)> = Vec::new();
    if out.try_reserve(MAX_CANDIDATES).is_err() {
        return out;
    }
    let floor_bp = (u32::from(THRESHOLD_FLOOR) * 10_000 / 65_536) as u16;
    let mut frontier: Vec<(NodeId, u16)> =
        first.iter().map(|p| (p.node, p.confidence_bp)).collect();
    for _ in 0..=LOOKAHEAD {
        let mut next: Vec<(NodeId, u16)> = Vec::new();
        for &(node, conf) in &frontier {
            if conf < floor_bp || out.len() >= MAX_CANDIDATES {
                continue;
            }
            if out.iter().any(|&(n, _)| n == node) {
                continue;
            }
            out.push((node, conf));
            let mut succ = [Prediction::default(); SUCC_K];
            let k = s.learner.successors(app, node, &mut succ);
            for p in succ.iter().take(k) {
                let c = (u32::from(conf) * u32::from(p.confidence_bp) / 10_000) as u16;
                if next.try_reserve(1).is_ok() {
                    next.push((p.node, c));
                }
            }
        }
        frontier = next;
        if frontier.is_empty() {
            break;
        }
    }
    out
}

fn admit_all(s: &mut Spec, domain: u32, app: AppId, cap_generation: u64, first: &[Prediction]) {
    if first.is_empty() {
        return;
    }
    if low_memory() {
        s.stats.pressure_refused += 1;
        return;
    }
    let threshold = s.threshold(app);
    for (node, conf_bp) in with_lookahead(s, app, first) {
        let confidence = (u32::from(conf_bp) * 65_536 / 10_000).min(65_535) as u16;
        let Some((op, tpl)) = s.learner.model(app).and_then(|m| m.describe(node)) else {
            continue;
        };
        if !matches!(op, OpKind::Stat | OpKind::Open) {
            continue;
        }
        let Some(exact) = s.seen.get(&app.0).and_then(|t| t.get(tpl)).cloned() else {
            continue;
        };
        if confidence < threshold {
            s.stats.below_threshold += 1;
            continue;
        }
        let trigger = trigger_of(op, exact.handle, &exact.path);
        if s.pending(domain, trigger) {
            continue;
        }
        let (work, level, frames) = match op {
            OpKind::Stat => {
                let Some(args) = args_of(exact.handle, &exact.path) else {
                    continue;
                };
                (
                    Work::Stat {
                        dir: exact.dir,
                        path: exact.path,
                        args,
                    },
                    Level::Memoize,
                    1,
                )
            }
            _ => {
                let Some((ino, pages)) = prefetch_plan(s, domain, &exact) else {
                    continue;
                };
                let n = pages.len() as u64;
                (Work::Prefetch { ino, pages }, Level::Prefetch, n)
            }
        };
        let candidate = Candidate {
            domain: DomainId(domain),
            trigger: Trigger(trigger),
            level,
            class: OpClass::ReadOnly,
            confidence,
            volatile_tolerated: false,
            cost: 1 + (frames / 16) as u32,
            mem_frames: frames,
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
        // A level-B branch gets its frame now; level A allocates per page.
        if level == Level::Memoize {
            let frame = DmaBuf::from_pool(DomainId(domain)).ok();
            match frame {
                Some(buf) if s.held.try_reserve(1).is_ok() => s.held.push(Held {
                    id,
                    domain,
                    object: None,
                    buf,
                }),
                _ => {
                    let _ = s.engine.abort(id, AbortDetail::OutOfMemory);
                    s.reap(id);
                    continue;
                }
            }
            s.note_pool();
        }
        if s.jobs.try_reserve(1).is_err() || s.cpu.try_reserve(1).is_err() {
            let _ = s.engine.abort(id, AbortDetail::OutOfMemory);
            s.reap(id);
            continue;
        }
        s.cpu.push(Cpu { id, app, ns: 0 });
        s.jobs.push_back(Job {
            id,
            domain,
            trigger,
            work,
        });
        // Only set while the worker has this domain's work queued.
        s.serving = Some(domain);
    }
}

/// For a predicted `open`: the disk file and its pages that are neither
/// cached nor already in the domain's tier. `None` if there is nothing to
/// prefetch. Only paths on the document disk are resolved here (no tmpfs
/// lock is taken under `SPEC`).
fn prefetch_plan(s: &Spec, domain: u32, exact: &Exact) -> Option<(Ino, Vec<u64>)> {
    let canon = canonical(exact.handle, exact.dir, &exact.path)?;
    if !canon.starts_with("/docs/") {
        return None;
    }
    let Ok(Node::Disk(ino)) = vfs::resolve(exact.dir, &exact.path, &mut ()) else {
        return None;
    };
    let fs = docs::get()?;
    if fs.kind(ino).ok()? != FileKind::Regular {
        return None;
    }
    let (_, _, npages) = docs::layout(ino).ok()?;
    let mut pages = Vec::new();
    for p in 0..npages {
        if pages.len() >= MAX_PREFETCH_PAGES {
            break;
        }
        let object = page_id(ino, p);
        let in_tier = s
            .held
            .iter()
            .any(|h| h.domain == domain && h.object == Some(object));
        if !in_tier && !docs::cached(ino, p) {
            pages.try_reserve(1).ok()?;
            pages.push(p);
        }
    }
    (!pages.is_empty()).then_some((ino, pages))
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

/// Run one branch and park its result.
fn run_job(job: Job) {
    let t0 = arch::timer::now_ns();
    let started = with_spec(|s| s.engine.start(job.id).is_ok()).unwrap_or(false);
    if !started {
        with_spec(|s| {
            s.inflight = None;
            s.reap(job.id);
        });
        return;
    }
    let (domain, id, trigger) = (job.domain, job.id, job.trigger);
    match job.work {
        Work::Stat { dir, path, args } => run_stat(id, domain, trigger, t0, dir, &path, &args),
        Work::Prefetch { ino, pages } => run_prefetch(id, domain, trigger, t0, ino, &pages),
    }
}

fn add_cpu(s: &mut Spec, id: BranchId, ns: u64) {
    if let Some(c) = s.cpu.iter_mut().find(|c| c.id == id) {
        c.ns += ns;
    }
}

fn run_stat(id: BranchId, domain: u32, trigger: u64, t0: u64, dir: Node, path: &str, args: &[u8]) {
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
        Ok(vfs::stat_path_in(tmp, dir, path, &mut rec))
    })
    .unwrap_or(Err(Errno::NoEnt));
    let encoded = encode_result(&result);
    with_spec(|s| {
        s.inflight = None;
        add_cpu(s, id, arch::timer::now_ns() - t0);
        let mut ok = !overflow && !encoded.is_empty();
        for &(o, v) in &reads {
            ok &= s.engine.record_read(id, ObjectId(o), v).is_ok();
        }
        if ok && s.engine.park(id, args, &encoded).is_ok() {
            s.stats.speculated += 1;
            if s.parked.try_reserve(1).is_ok() {
                s.parked.push_back((id, domain, trigger));
                return;
            }
        }
        // Aborted meanwhile (the domain ended, memory ran out): free it.
        let _ = s.engine.abort(id, AbortDetail::OutOfMemory);
        s.reap(id);
    });
}

fn run_prefetch(id: BranchId, domain: u32, trigger: u64, t0: u64, ino: Ino, pages: &[u64]) {
    // Frames from the pool, one per page, in runs of consecutive pages.
    let mut got: Vec<(u64, DmaBuf)> = Vec::new();
    let mut io_ns = 0u64;
    let mut i = 0;
    while i < pages.len() {
        let first = pages.get(i).copied().unwrap_or(0);
        let mut run: Vec<DmaBuf> = Vec::new();
        while let Some(&p) = pages.get(i + run.len()) {
            if p != first + run.len() as u64 || run.len() >= crate::blk::MAX_PAGES {
                break;
            }
            match DmaBuf::from_pool(DomainId(domain)) {
                Ok(b) if run.try_reserve(1).is_ok() => run.push(b),
                _ => break,
            }
        }
        if run.is_empty() {
            break; // out of pool: park what we have
        }
        let refs: Vec<&DmaBuf> = run.iter().collect();
        let t = arch::timer::now_ns();
        let ok = docs::read_from_disk(ino, first, &refs).is_ok();
        io_ns += arch::timer::now_ns() - t;
        i += run.len();
        if !ok {
            break;
        }
        for (k, b) in run.into_iter().enumerate() {
            if got.try_reserve(1).is_ok() {
                got.push((first + k as u64, b));
            }
        }
    }
    let cpu = (arch::timer::now_ns() - t0).saturating_sub(io_ns);
    with_spec(|s| {
        s.inflight = None;
        add_cpu(s, id, cpu);
        let items: Vec<(ObjectId, u64, &[u8])> = got
            .iter()
            .map(|(p, _)| (page_id(ino, *p), 1u64, &[][..]))
            .collect();
        let parked = !items.is_empty()
            && items.len() == got.len()
            && s.held.try_reserve(got.len()).is_ok()
            && s.engine.park_prefetch(id, &items).is_ok();
        drop(items);
        if parked {
            s.stats.speculated += 1;
            s.stats.prefetches += 1;
            s.stats.pages_prefetched += got.len() as u64;
            for (p, buf) in got {
                s.held.push(Held {
                    id,
                    domain,
                    object: Some(page_id(ino, p)),
                    buf,
                });
            }
            s.note_pool();
            if s.parked.try_reserve(1).is_ok() {
                s.parked.push_back((id, domain, trigger));
            }
            return;
        }
        let _ = s.engine.abort(id, AbortDetail::OutOfMemory);
        s.reap(id);
        // `got` is dropped here: its frames go back to the pool.
    });
}
