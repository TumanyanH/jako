// SPDX-License-Identifier: GPL-2.0-only
//! Whole-system undo (ROADMAP M8, ADR-0032, ADR-0033).
//!
//! At every step boundary (a key the user pressed, before it is delivered)
//! the kernel takes one atomic checkpoint of everything inside the machine:
//! - every user process: a COW snapshot of its address space (no data is
//!   copied), its registers, its handle table and its bookkeeping;
//! - the kernel objects those handles reach: the tmpfs (a COW snapshot,
//!   M8b) and the named pipes.
//!
//! Checkpoints live in a ring of [`RING`] slots. [`restore`] goes back
//! `k` steps for **all** processes at once: every user process is ended,
//! and the processes of the slot are started again from their registers,
//! with their pids. A process that exited since comes back; one that
//! started since is gone.
//!
//! # Atomicity
//! A checkpoint is taken with the machine frozen (`proc::freeze`): no user
//! thread runs anywhere, and each one is stopped at a safe point, either
//! in user mode or blocked in a syscall that has not consumed anything yet.
//! A thread blocked in a syscall is saved *before* the call
//! (`arch::task::UserState::InSyscall`) and re-executes it after a restore.
//!
//! # What never rolls back (ARCHITECTURE §14)
//! - effects that left the machine: console (serial) output is logged per
//!   step and listed in the restore [`Report`], never faked;
//! - the clock: restore never moves it, and the tmpfs version clock only
//!   moves forward;
//! - randomness: the RNG is re-seeded after every restore;
//! - the screen: a device; the compositor redraws it (it gets
//!   [`jako_abi::keys::REDRAW`]);
//! - speculation (a cache): every branch is discarded;
//! - the undo ring itself.
//!
//! # Memory
//! A step costs the memory written during it: pages a slot alone keeps
//! alive ([`stats`]). Slots beyond the budget (`undo_budget=MiB`, default
//! [`DEFAULT_BUDGET`]) or under memory pressure are dropped oldest first,
//! and their unshared pages are wiped before they are freed: checkpoints
//! must not keep old secrets around longer than needed.

use crate::arch;
use crate::arch::mm::space::AddressSpace;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::{ThreadId, UserRegs, UserState};
use crate::display::{self, Screenshot};
use crate::pipe;
use crate::proc::{self, Image, KernelObject};
use crate::vfs::{self, Node};
use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use jako_abi::keys;
use jako_core::sched::Class;
use jako_fs::tmpfs::TmpFs;

/// Steps kept at most.
pub const RING: usize = 5;
/// Memory the ring may keep alive, by default (64 MiB).
pub const DEFAULT_BUDGET: u64 = 64 << 20;
/// Below this many free frames (16 MiB), the oldest steps are dropped.
const LOW_FRAMES: u64 = 4096;
/// How long a freeze may wait for user threads to stop.
const FREEZE_TIMEOUT_NS: u64 = 200_000_000;
/// Effects logged at most (merged per step, kind and process).
const MAX_EFFECTS: usize = 256;

/// Why undo could not checkpoint or restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UndoError {
    /// The machine could not be frozen.
    Freeze(proc::FreezeError),
    /// No step that far back.
    NoSuchStep,
    /// Memory for a snapshot or a restored process ran out.
    OutOfMemory,
    /// A user thread's registers could not be read.
    Registers,
}

/// What a process looked like at a checkpoint, as digests (kept only with
/// verification on, [`set_verify`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcDigest {
    /// Every mapped page, its permissions and bytes.
    pub memory: u64,
    /// Mapped pages.
    pub pages: usize,
    /// The register file.
    pub regs: u64,
    /// Every handle: number, rights, object.
    pub handles: u64,
}

#[derive(Debug)]
struct SlotProc {
    image: Image,
    regs: UserRegs,
    state: UserState,
    digest: Option<ProcDigest>,
}

/// One checkpoint.
#[derive(Debug)]
struct Slot {
    /// The step number: checkpoints taken before it, plus one.
    step: u64,
    at_ns: u64,
    procs: Vec<SlotProc>,
    tmp: Option<TmpFs>,
    pipes: pipe::Snapshot,
    #[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
    screen: Option<Screenshot>,
    fs_digest: Option<u64>,
}

/// Kinds of effects that left the machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectKind {
    /// Bytes written to the console (the serial line).
    Console,
}

/// An effect that left the machine during a step; it cannot be undone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Effect {
    /// The checkpoint the effect came after (0: before any).
    pub step: u64,
    /// What.
    pub kind: EffectKind,
    /// Which process.
    pub pid: u64,
    /// How many operations.
    pub count: u64,
    /// How many bytes.
    pub bytes: u64,
}

/// What [`restore`] did and could not do.
#[derive(Debug, Clone)]
pub struct Report {
    /// How many steps back.
    pub steps_back: usize,
    /// The step restored.
    pub to_step: u64,
    /// Pids running again.
    pub restored: Vec<u64>,
    /// Pids that had ended and came back.
    pub came_back: Vec<u64>,
    /// Pids that had started after the step, now gone.
    pub ended: Vec<u64>,
    /// Restored processes that were blocked in a syscall at the step: they
    /// execute that call again.
    pub restarted: usize,
    /// Effects since the step that left the machine and stay done.
    pub not_undone: Vec<Effect>,
    /// The clock when the step was taken, and now (it is not rolled back).
    pub step_ns: u64,
    /// The clock right after the restore.
    pub now_ns: u64,
    /// RNG reseeds so far (one more than before the restore).
    pub rng_reseeds: u64,
    /// Steps still available after this one.
    pub depth_left: usize,
    /// Time the machine was frozen for the restore (verification excluded).
    pub frozen_ns: u64,
    /// With verification on: the restored state compared to the step's.
    #[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
    pub verify: Option<Verify>,
}

/// The restored state compared with the checkpoint (verification on).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verify {
    /// Processes compared.
    pub procs: usize,
    /// Processes whose registers, memory and handles all match.
    pub equal: usize,
    /// Mismatches, one line each.
    pub problems: Vec<String>,
    /// Whether the tmpfs contents match the step's.
    pub fs_equal: bool,
}

/// What [`checkpoint`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepInfo {
    /// The new step's number.
    pub step: u64,
    /// Processes captured.
    pub procs: usize,
    /// Time the machine was frozen for the checkpoint (a verification
    /// screenshot excluded).
    pub frozen_ns: u64,
    /// The whole checkpoint, including budget accounting.
    pub total_ns: u64,
    /// Steps now in the ring.
    pub depth: usize,
    /// Steps dropped so far (ring full, budget, memory pressure).
    pub dropped: u64,
}

/// Memory a slot keeps alive: pages no newer slot and nothing live shares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotStats {
    /// The step.
    pub step: u64,
    /// Processes in it.
    pub procs: usize,
    /// User frames only this slot holds.
    pub frames: usize,
    /// Tmpfs bytes only this slot holds (nodes and pages).
    pub fs_bytes: usize,
    /// Buffered pipe bytes (copied, not shared).
    pub pipe_bytes: usize,
}

impl SlotStats {
    /// Total bytes.
    pub fn bytes(&self) -> u64 {
        self.frames as u64 * 4096 + self.fs_bytes as u64 + self.pipe_bytes as u64
    }
}

/// Requests for the undo worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Request {
    /// A key: a step boundary, then deliver it.
    Key(u16),
    /// Deliver a non-step event (the clock tick).
    Event(u16),
    /// The hotkey: go back one step.
    Undo,
    /// The pointer moved (and the buttons now held): a step boundary only
    /// when a button went down (a click), so moving never fills the ring.
    Pointer { buttons: u8, dx: i32, dy: i32 },
}

struct Undo {
    enabled: bool,
    verify: bool,
    screenshots: bool,
    budget: u64,
    ring: VecDeque<Slot>,
    /// Checkpoints taken so far.
    steps: u64,
    dropped: u64,
    effects: Vec<Effect>,
    last: Option<Report>,
    requests: VecDeque<Request>,
    worker: Option<ThreadId>,
    freeze_max_ns: u64,
    /// Steps dropped for the budget or memory pressure (not ring overflow).
    budget_dropped: u64,
    /// The worker is handling a request.
    busy: bool,
}

static UNDO: IrqSpinLock<Undo> = IrqSpinLock::new(Undo {
    enabled: false,
    verify: false,
    screenshots: false,
    budget: DEFAULT_BUDGET,
    ring: VecDeque::new(),
    steps: 0,
    dropped: 0,
    effects: Vec::new(),
    last: None,
    requests: VecDeque::new(),
    worker: None,
    freeze_max_ns: 0,
    budget_dropped: 0,
    busy: false,
});

fn with<R>(f: impl FnOnce(&mut Undo) -> R) -> R {
    arch::cpu::without_interrupts(|| f(&mut UNDO.lock()))
}

/// Turn step boundaries on or off (the desktop turns them on).
pub fn set_enabled(on: bool) {
    with(|u| u.enabled = on);
}

/// Whether input keys are step boundaries.
pub fn enabled() -> bool {
    with(|u| u.enabled)
}

/// Keep digests and screenshots with every step, and compare them on
/// restore (tests; costs a pass over all memory per step).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_verify(on: bool) {
    with(|u| u.verify = on);
}

/// Keep a screenshot with every step (the M8c test; reading the
/// framebuffer back costs a pass over every pixel per step).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn set_screenshots(on: bool) {
    with(|u| u.screenshots = on);
}

/// Set the memory budget in bytes.
pub fn set_budget(bytes: u64) {
    with(|u| u.budget = bytes);
}

/// The memory budget in bytes.
#[cfg_attr(feature = "test-boot", allow(dead_code))]
pub fn budget() -> u64 {
    with(|u| u.budget)
}

/// Steps available to undo.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn depth() -> usize {
    with(|u| u.ring.len())
}

/// Steps dropped so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn dropped() -> u64 {
    with(|u| u.dropped)
}

/// Steps dropped for the budget or memory pressure.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn budget_dropped() -> u64 {
    with(|u| u.budget_dropped)
}

/// Requests the worker has not finished.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn pending() -> usize {
    with(|u| u.requests.len() + usize::from(u.busy))
}

/// Checkpoints taken so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn steps() -> u64 {
    with(|u| u.steps)
}

/// The longest freeze so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn freeze_max_ns() -> u64 {
    with(|u| u.freeze_max_ns)
}

/// The last restore's report.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn last_report() -> Option<Report> {
    with(|u| u.last.clone())
}

/// The screenshot kept with the step `steps_back` back (screenshots on).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn screen_of(steps_back: usize) -> Option<Screenshot> {
    with(|u| {
        let i = u.ring.len().checked_sub(steps_back)?;
        u.ring.get(i)?.screen.clone()
    })
}

/// The tmpfs digest kept with the step `steps_back` back (verification on).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn fs_digest_of(steps_back: usize) -> Option<u64> {
    with(|u| {
        let i = u.ring.len().checked_sub(steps_back)?;
        u.ring.get(i)?.fs_digest
    })
}

/// The process digests kept with the step `steps_back` back, by pid.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn digests_of(steps_back: usize) -> Vec<(u64, ProcDigest)> {
    with(|u| {
        let Some(slot) = u
            .ring
            .len()
            .checked_sub(steps_back)
            .and_then(|i| u.ring.get(i))
        else {
            return Vec::new();
        };
        slot.procs
            .iter()
            .filter_map(|p| Some((p.image.pid, p.digest?)))
            .collect()
    })
}

/// Forget everything: drop every slot and the effect log (tests).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn reset() {
    let old = with(|u| {
        u.effects.clear();
        u.last = None;
        u.steps = 0;
        u.dropped = 0;
        u.budget_dropped = 0;
        u.freeze_max_ns = 0;
        core::mem::take(&mut u.ring)
    });
    for slot in old {
        drop_slot(slot);
    }
}

/// Log an effect that left the machine (called by the console write).
pub fn record_effect(kind: EffectKind, pid: u64, bytes: u64) {
    with(|u| {
        let step = u.steps;
        if let Some(e) = u.effects.last_mut()
            && (e.step, e.kind, e.pid) == (step, kind, pid)
        {
            e.count += 1;
            e.bytes += bytes;
            return;
        }
        if u.effects.len() >= MAX_EFFECTS {
            u.effects.remove(0);
        }
        u.effects.push(Effect {
            step,
            kind,
            pid,
            count: 1,
            bytes,
        });
    });
}

// ---- digests --------------------------------------------------------------

fn mix(h: u64, w: u64) -> u64 {
    (h ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(27)
}

fn regs_digest(r: &UserRegs) -> u64 {
    let mut h = 0xA5A5;
    for w in r.gprs {
        h = mix(h, w);
    }
    h = mix(mix(mix(mix(h, r.rip), r.rsp), r.rflags), r.fs_base);
    for w in r.fx.0.as_chunks::<8>().0 {
        h = mix(h, u64::from_le_bytes(*w));
    }
    h
}

fn node_word(n: Node) -> u64 {
    match n {
        Node::Init(i) => i.0,
        Node::Tmp(i) => i.0 ^ (1 << 62),
        Node::Disk(i) => i.0 ^ (2 << 62),
        Node::Ns(id, d) => (3 << 62) ^ (u64::from(id.0) << 16) ^ u64::from(d),
        Node::Union { upper, lower } => (3 << 62) ^ (1 << 61) ^ upper.0 ^ lower.0.rotate_left(32),
        Node::Dev(d) => (3 << 62) ^ (1 << 60) ^ d as u64,
        Node::Proc(p) => (3 << 62) ^ crate::procfs::ino(p),
    }
}

fn handles_digest(t: &jako_core::cap::HandleTable<KernelObject>) -> u64 {
    let mut h = mix(0x4A4B, t.generation());
    for (handle, cap) in t.iter() {
        h = mix(h, u64::from(handle.0) << 32 | u64::from(cap.rights.0));
        h = match &cap.object {
            KernelObject::Console => mix(h, 1),
            KernelObject::Dir(n) => mix(mix(h, 2), node_word(*n)),
            KernelObject::File { node, offset } => mix(mix(mix(h, 3), node_word(*node)), *offset),
            KernelObject::Pipe(p) => mix(mix(h, 4), u64::from(p.0)),
            KernelObject::Display => mix(h, 5),
            KernelObject::Pty { id, master } => {
                mix(mix(h, 6), u64::from(*id) << 1 | u64::from(*master))
            }
            KernelObject::EventFd(id) => mix(mix(h, 7), u64::from(*id)),
            KernelObject::Epoll(id) => mix(mix(h, 8), u64::from(*id)),
        };
    }
    h
}

fn digest(space: &AddressSpace, regs: &UserRegs, image: &Image) -> ProcDigest {
    let (memory, pages) = space.digest();
    ProcDigest {
        memory,
        pages,
        regs: regs_digest(regs),
        handles: handles_digest(&image.handles),
    }
}

// ---- checkpoint -----------------------------------------------------------

/// Take a checkpoint of the whole machine now (a step boundary). Call from
/// a kernel thread.
pub fn checkpoint() -> Result<StepInfo, UndoError> {
    let t0 = arch::timer::now_ns();
    let (verify, screenshots) = with(|u| (u.verify, u.screenshots));
    let frozen = proc::freeze(FREEZE_TIMEOUT_NS).map_err(UndoError::Freeze)?;
    let mut procs = Vec::new();
    // Threads share a space (M9c): one snapshot per space, shared again.
    let mut spaces: Vec<(u64, arch::mm::space::AddressSpace)> = Vec::new();
    for c in proc::capture_all() {
        let (regs, state) = arch::task::user_regs(c.thread).map_err(|_| UndoError::Registers)?;
        let id = c.image.space.id();
        let space = match spaces.iter().find(|(i, _)| *i == id) {
            Some((_, s)) => s.clone(),
            None => {
                let s = c
                    .image
                    .space
                    .snapshot()
                    .map_err(|_| UndoError::OutOfMemory)?;
                spaces.push((id, s.clone()));
                s
            }
        };
        procs.push(SlotProc {
            image: Image { space, ..c.image },
            regs,
            state,
            digest: None,
        });
    }
    // The slot keeps its own copy of each Linux group (shared by its
    // threads), never the live one.
    crate::linux::Task::copy_groups(procs.iter_mut().map(|p: &mut SlotProc| &mut p.image.linux));
    let tmp = vfs::snapshot_tmp();
    let pipes = pipe::snapshot();
    let at_ns = arch::timer::now_ns();
    // Verification only: a screenshot of the step, taken before anything
    // can draw again. Reading the framebuffer back is slow, so it is not
    // counted in the freeze time a checkpoint itself costs.
    let screen = if screenshots {
        display::capture()
    } else {
        None
    };
    drop(frozen);
    let frozen_ns = at_ns - t0;

    // The snapshots are immutable (no thread runs in them), so their
    // digests can be taken after the thaw.
    let fs_digest = if verify {
        for p in &mut procs {
            p.digest = Some(digest(&p.image.space, &p.regs, &p.image));
        }
        tmp.as_ref().map(TmpFs::content_digest)
    } else {
        None
    };
    let n = procs.len();
    let (step, evicted) = with(|u| {
        u.steps += 1;
        u.freeze_max_ns = u.freeze_max_ns.max(frozen_ns);
        let step = u.steps;
        u.ring.push_back(Slot {
            step,
            at_ns,
            procs,
            tmp,
            pipes,
            screen,
            fs_digest,
        });
        let mut evicted = Vec::new();
        while u.ring.len() > RING {
            if let Some(s) = u.ring.pop_front() {
                evicted.push(s);
                u.dropped += 1;
            }
        }
        (step, evicted)
    });
    for s in evicted {
        drop_slot(s);
    }
    enforce_budget();
    let (depth, dropped) = with(|u| (u.ring.len(), u.dropped));
    Ok(StepInfo {
        step,
        procs: n,
        frozen_ns,
        total_ns: arch::timer::now_ns() - t0,
        depth,
        dropped,
    })
}

/// Wipe what only `slot` holds, then free it.
fn drop_slot(mut slot: Slot) {
    for p in &slot.procs {
        p.image.space.wipe_unshared();
    }
    if let Some(t) = slot.tmp.as_mut() {
        t.wipe_unshared();
    }
}

/// Drop the oldest steps while the ring is over budget or memory is low.
/// Under low memory, caches (`/scratch/cache`, M10) go first: they are
/// droppable by definition.
fn enforce_budget() {
    if arch::mm::free_frame_count() < LOW_FRAMES {
        vfs::drop_caches();
    }
    loop {
        let (len, budget) = with(|u| (u.ring.len(), u.budget));
        if len <= 1 {
            return;
        }
        let total: u64 = stats().iter().map(SlotStats::bytes).sum();
        let low = arch::mm::free_frame_count() < LOW_FRAMES;
        if total <= budget && !low {
            return;
        }
        let old = with(|u| {
            let s = u.ring.pop_front();
            if s.is_some() {
                u.dropped += 1;
                u.budget_dropped += 1;
            }
            s
        });
        match old {
            Some(s) => drop_slot(s),
            None => return,
        }
    }
}

/// Memory each step keeps alive, oldest first. A page counts for the
/// newest slot that holds it and is not shared with anything newer (the
/// live system included): exactly what was written during the step after
/// the slot.
pub fn stats() -> Vec<SlotStats> {
    // Clone what we need out of the lock: spaces are reference-counted, a
    // tmpfs clone shares every page.
    struct View {
        step: u64,
        spaces: Vec<AddressSpace>,
        tmp: Option<TmpFs>,
        pipe_bytes: usize,
    }
    let views: Vec<View> = with(|u| {
        u.ring
            .iter()
            .map(|s| View {
                step: s.step,
                spaces: s.procs.iter().map(|p| p.image.space.clone()).collect(),
                tmp: s.tmp.clone(),
                pipe_bytes: s.pipes.bytes(),
            })
            .collect()
    });
    let mut frames: BTreeSet<u64> = BTreeSet::new();
    let mut fs: BTreeSet<usize> = BTreeSet::new();
    for c in proc::capture_all() {
        frames.extend(c.image.space.frames());
    }
    if let Some(t) = vfs::snapshot_tmp() {
        t.for_each_allocation(|id, _| {
            fs.insert(id);
        });
    }
    let mut out = Vec::new();
    for v in views.iter().rev() {
        let mut own = 0;
        for s in &v.spaces {
            for f in s.frames() {
                if frames.insert(f) {
                    own += 1;
                }
            }
        }
        let mut fs_bytes = 0;
        if let Some(t) = &v.tmp {
            t.for_each_allocation(|id, size| {
                if fs.insert(id) {
                    fs_bytes += size;
                }
            });
        }
        out.push(SlotStats {
            step: v.step,
            procs: v.spaces.len(),
            frames: own,
            fs_bytes,
            pipe_bytes: v.pipe_bytes,
        });
    }
    out.reverse();
    out
}

// ---- restore --------------------------------------------------------------

/// Go back `steps_back` steps (1 = the most recent checkpoint): every
/// process, the tmpfs and the pipes become what they were then. That step
/// and every newer one leave the ring. Call from a kernel thread.
pub fn restore(steps_back: usize) -> Result<Report, UndoError> {
    let t0 = arch::timer::now_ns();
    let mut taken = with(|u| {
        if steps_back == 0 || steps_back > u.ring.len() {
            return None;
        }
        let at = u.ring.len() - steps_back;
        Some(u.ring.split_off(at))
    })
    .ok_or(UndoError::NoSuchStep)?;
    let Some(slot) = taken.pop_front() else {
        return Err(UndoError::NoSuchStep);
    };
    let frozen = match proc::freeze(FREEZE_TIMEOUT_NS) {
        Ok(f) => f,
        Err(e) => {
            // Put the steps back untouched.
            with(|u| {
                u.ring.push_back(slot);
                u.ring.extend(taken);
            });
            return Err(UndoError::Freeze(e));
        }
    };

    // End every user process (live or exited and not collected).
    let before: BTreeSet<u64> = proc::capture_all().iter().map(|c| c.image.pid).collect();
    for t in proc::user_threads() {
        let _ = proc::kill(t);
        let _ = proc::collect(t);
    }
    // Kernel objects, then the processes that reach them.
    if let Some(tmp) = &slot.tmp {
        vfs::restore_tmp(tmp);
    }
    pipe::restore(&slot.pipes);
    crate::spec::discard_all();
    let rng_reseeds = crate::rng::reseed();
    let mut restored = Vec::new();
    let mut threads = Vec::new();
    let mut failure = None;
    // Restore into COW copies, so the slot itself stays intact: one copy
    // per space and per Linux group, shared by their threads again.
    let mut spaces: Vec<(u64, arch::mm::space::AddressSpace)> = Vec::new();
    let mut images = Vec::new();
    for p in &slot.procs {
        let id = p.image.space.id();
        let space = match spaces.iter().find(|(i, _)| *i == id) {
            Some((_, s)) => s.clone(),
            None => match p.image.space.snapshot() {
                Ok(s) => {
                    spaces.push((id, s.clone()));
                    s
                }
                Err(_) => {
                    failure = Some(UndoError::OutOfMemory);
                    break;
                }
            },
        };
        images.push(Image {
            space,
            ..p.image.clone()
        });
    }
    crate::linux::Task::copy_groups(images.iter_mut().map(|i| &mut i.linux));
    for (image, p) in images.into_iter().zip(&slot.procs) {
        match proc::restore_process(image, &p.regs) {
            Ok(t) => {
                restored.push(p.image.pid);
                threads.push(t);
            }
            Err(_) => {
                failure = Some(UndoError::OutOfMemory);
                break;
            }
        }
    }
    let now_ns = arch::timer::now_ns();
    // Verification reads the restored threads before they ever run (not
    // counted in the freeze time).
    let verify = with(|u| u.verify).then(|| verify_restored(&slot, &threads));
    drop(frozen);
    let frozen_ns = now_ns - t0;

    let came_back = restored
        .iter()
        .copied()
        .filter(|p| !before.contains(p))
        .collect();
    let ended = before
        .iter()
        .copied()
        .filter(|p| !restored.contains(p))
        .collect();
    let report = with(|u| {
        let not_undone = u
            .effects
            .iter()
            .copied()
            .filter(|e| e.step >= slot.step)
            .collect();
        u.effects.retain(|e| e.step < slot.step);
        // New effects belong to the step the machine is now in.
        u.steps = u.steps.max(slot.step);
        let r = Report {
            steps_back,
            to_step: slot.step,
            restored: restored.clone(),
            came_back,
            ended,
            restarted: slot
                .procs
                .iter()
                .filter(|p| matches!(p.state, UserState::InSyscall(_)))
                .count(),
            not_undone,
            step_ns: slot.at_ns,
            now_ns,
            rng_reseeds,
            depth_left: u.ring.len(),
            frozen_ns,
            verify,
        };
        u.last = Some(r.clone());
        r
    });
    drop_slot(slot);
    for s in taken {
        drop_slot(s);
    }
    match failure {
        Some(e) => Err(e),
        None => Ok(report),
    }
}

fn verify_restored(slot: &Slot, threads: &[ThreadId]) -> Verify {
    let mut v = Verify {
        procs: slot.procs.len(),
        ..Verify::default()
    };
    for (p, &t) in slot.procs.iter().zip(threads) {
        let Some(want) = p.digest else {
            v.problems
                .push(alloc::format!("pid {}: no digest", p.image.pid));
            continue;
        };
        let regs = arch::task::user_regs(t);
        let (space, handles) = proc::with_process(t, |q| (q.space.clone(), q.handles.clone()))
            .unwrap_or((p.image.space.clone(), jako_core::cap::HandleTable::new(0)));
        let got = match regs {
            Ok((r, _)) => ProcDigest {
                regs: regs_digest(&r),
                handles: handles_digest(&handles),
                ..digest(&space, &r, &p.image)
            },
            Err(e) => {
                v.problems
                    .push(alloc::format!("pid {}: registers: {e:?}", p.image.pid));
                continue;
            }
        };
        if got == want {
            v.equal += 1;
        } else {
            v.problems.push(alloc::format!(
                "pid {}: memory {} regs {} handles {}",
                p.image.pid,
                got.memory == want.memory,
                got.regs == want.regs,
                got.handles == want.handles
            ));
        }
    }
    v.fs_equal = match (&slot.fs_digest, slot.tmp.is_some()) {
        (Some(d), true) => vfs::tmp_digest() == *d,
        _ => true,
    };
    v
}

// ---- status for the compositor ---------------------------------------------

/// The `UNDO_STATUS` text: one line for the status bar. It says how far
/// back undo can go, and after a restore what it could not undo.
pub fn status_text() -> String {
    let (depth, last, budget) = with(|u| (u.ring.len(), u.last.clone(), u.budget_dropped));
    let mut s = String::new();
    let _ = write!(s, "undo: {depth} step{}", if depth == 1 { "" } else { "s" });
    if budget > 0 {
        let _ = write!(s, " (budget)");
    }
    if let Some(r) = last {
        let _ = write!(s, " | went back {}", r.steps_back);
        let console: u64 = r
            .not_undone
            .iter()
            .filter(|e| e.kind == EffectKind::Console)
            .map(|e| e.bytes)
            .sum();
        if console > 0 {
            let _ = write!(s, ", kept {console} B console out");
        }
    }
    s
}

// ---- the worker: input events as step boundaries ----------------------------

/// Start the worker thread that turns keys into steps. Idempotent.
pub fn start_worker() -> Result<(), arch::task::TaskError> {
    if with(|u| u.worker.is_some()) {
        return Ok(());
    }
    let t = proc::spawn_blocked_kernel_thread(worker)?;
    with(|u| u.worker = Some(t));
    Ok(())
}

fn post(r: Request) {
    let worker = with(|u| {
        // Consecutive moves with the same buttons coalesce.
        if let (
            Request::Pointer { buttons, dx, dy },
            Some(Request::Pointer {
                buttons: b,
                dx: x,
                dy: y,
            }),
        ) = (&r, u.requests.back_mut())
            && b == buttons
        {
            *x += dx;
            *y += dy;
        } else if u.requests.len() < 256 {
            u.requests.push_back(r);
        }
        u.worker
    });
    if let Some(t) = worker {
        proc::wake_as(t, Class::Interactive, proc::KERNEL_DOMAIN);
    }
}

/// A key from the keyboard (interrupt context is fine). The undo hotkey
/// goes back one step; any other key is a step boundary, then delivered to
/// the compositor.
pub fn post_key(code: u16) {
    post(if code == keys::UNDO {
        Request::Undo
    } else {
        Request::Key(code)
    });
}

/// The pointer moved by (`dx`, `dy`) with `buttons` held (interrupt
/// context is fine).
pub fn post_pointer(buttons: u8, dx: i32, dy: i32) {
    post(Request::Pointer { buttons, dx, dy });
}

/// The buttons last delivered to the compositor.
static BUTTONS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

fn deliver_pointer(buttons: u8, dx: i32, dy: i32) {
    DELIVERED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    let clamp = |v: i32| v.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    let [xl, xh] = clamp(dx).to_le_bytes();
    let [yl, yh] = clamp(dy).to_le_bytes();
    let _ = pipe::write_named(keys::WM_PIPE, &[keys::POINTER, buttons, xl, xh, yl, yh]);
}

/// An event for the compositor that is not a step (the clock).
pub fn post_event(code: u16) {
    post(Request::Event(code));
}

/// Keys and pointer records delivered to the compositor so far (tests).
static DELIVERED: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// Keys and pointer records delivered so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn delivered() -> u64 {
    DELIVERED.load(core::sync::atomic::Ordering::Relaxed)
}

fn deliver(code: u16) {
    if code != keys::TICK {
        DELIVERED.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    let [lo, hi] = code.to_le_bytes();
    let _ = pipe::write_named(keys::WM_PIPE, &[keys::EVENT, 0, lo, hi]);
}

fn worker() -> ! {
    loop {
        let next = with(|u| {
            let r = u.requests.pop_front();
            u.busy = r.is_some();
            r
        });
        match next {
            None => proc::block_current(),
            Some(Request::Event(code)) => deliver(code),
            Some(Request::Pointer { buttons, dx, dy }) => {
                // A press is a step (a click is one step, not two).
                let old = BUTTONS.swap(buttons, core::sync::atomic::Ordering::Relaxed);
                if buttons & !old != 0
                    && enabled()
                    && let Err(e) = checkpoint()
                {
                    println!("jako: undo: checkpoint failed: {e:?}");
                }
                deliver_pointer(buttons, dx, dy);
            }
            Some(Request::Key(code)) => {
                if enabled()
                    && let Err(e) = checkpoint()
                {
                    println!("jako: undo: checkpoint failed: {e:?}");
                }
                deliver(code);
            }
            Some(Request::Undo) => {
                match restore(1) {
                    Ok(r) => print_report(&r),
                    Err(e) => println!("jako: undo: nothing restored: {e:?}"),
                }
                deliver(keys::REDRAW);
            }
        }
        with(|u| u.busy = false);
    }
}

/// One line per restore on the console, so the log says what was undone
/// and what was not.
pub fn print_report(r: &Report) {
    print!(
        "jako: undo: back {} step(s) to step {}: {} process(es)",
        r.steps_back,
        r.to_step,
        r.restored.len()
    );
    if !r.came_back.is_empty() {
        print!(", came back {:?}", r.came_back);
    }
    if !r.ended.is_empty() {
        print!(", ended {:?}", r.ended);
    }
    print!(
        " ({} re-entering a syscall); frozen {} us",
        r.restarted,
        r.frozen_ns / 1000
    );
    println!();
    for e in &r.not_undone {
        println!(
            "jako: undo:   not undone: {:?} from pid {} ({} write(s), {} B), after step {}",
            e.kind, e.pid, e.count, e.bytes, e.step
        );
    }
    println!(
        "jako: undo:   clock not rolled back ({} ms after the step); rng reseeded (#{}); {} step(s) left",
        r.now_ns.saturating_sub(r.step_ns) / 1_000_000,
        r.rng_reseeds,
        r.depth_left
    );
}
