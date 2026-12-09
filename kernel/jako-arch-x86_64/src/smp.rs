// SPDX-License-Identifier: GPL-2.0-only
//! Multiprocessor support (ADR-0023): AP bring-up through Limine's MP
//! request, IPIs, cross-CPU calls, and TLB shootdown.
//!
//! # Cross-CPU calls
//! There is one mailbox. A caller:
//! 1. takes the mailbox;
//! 2. posts an [`Op`] and a target mask;
//! 3. sends an IPI to each target;
//! 4. spins until every target has run the op and cleared its bit.
//!
//! A target runs the op from the IPI handler. A target that is spinning
//! with interrupts disabled runs it from the spin loop instead: every
//! kernel spin loop calls [`relax`], which services the mailbox. So a CPU
//! spinning on a lock that the caller holds still answers, and two CPUs
//! that wait for each other cannot deadlock.
//!
//! Ops never take locks.
//!
//! # TLB shootdown
//! Each CPU publishes the page-table root it has loaded (`active_root`,
//! stored *before* the CR3 write). After a page-table change, the changer:
//! 1. issues a SeqCst fence;
//! 2. sends a flush to every other CPU whose published root matches (every
//!    CPU, for kernel addresses);
//! 3. waits for them.
//!
//! A CPU that misses the publication loads CR3 only after the change, so
//! its TLB cannot hold the old translation.

use crate::percpu::{self, MAX_CPUS};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};

/// Vector of the reschedule IPI.
pub const RESCHED_VECTOR: u8 = 0x21;
/// Vector of the cross-call IPI.
pub(crate) const XCALL_VECTOR: u8 = 0x22;

/// Set once other CPUs may exist (before the first AP starts).
static SMP_ACTIVE: AtomicBool = AtomicBool::new(false);
/// CPUs that finished bring-up, including the bootstrap CPU.
static ONLINE: AtomicUsize = AtomicUsize::new(1);
/// The kernel's per-AP entry, set by `start_aps`.
static AP_MAIN: crate::sync::Once<fn(usize) -> !> = crate::sync::Once::new();
/// For each CPU, the index of its SMT sibling, or `u32::MAX`.
static SIBLING: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(u32::MAX) }; MAX_CPUS];

/// Number of CPUs online.
pub fn cpu_count() -> usize {
    ONLINE.load(Ordering::Acquire)
}

/// Index of the calling CPU (0 = the bootstrap CPU).
pub fn cpu_index() -> usize {
    percpu::cpu_index()
}

/// Whether CPU `index` has finished bring-up.
pub fn online(index: usize) -> bool {
    percpu::of(index).is_some_and(|c| c.online.load(Ordering::Acquire))
}

/// Number of CPUs the firmware reports, capped at [`MAX_CPUS`].
pub fn detected_cpus() -> usize {
    crate::boot::mp_cpus().map_or(1, |cpus| cpus.len().clamp(1, MAX_CPUS))
}

/// The SMT sibling of CPU `index`, if it has one that is online.
pub fn sibling(index: usize) -> Option<usize> {
    let s = SIBLING.get(index)?.load(Ordering::Relaxed);
    (s != u32::MAX).then_some(s as usize)
}

fn online_mask() -> u64 {
    (0..MAX_CPUS)
        .filter(|&i| percpu::of(i).is_some_and(|c| c.online.load(Ordering::Acquire)))
        .fold(0, |m, i| m | (1 << i))
}

/// Start every other CPU at `main(index)`. Returns the number of CPUs
/// online afterwards. `main` runs with interrupts disabled, on the AP's
/// own boot thread (see [`crate::task::current`]).
pub fn start_aps(main: fn(usize) -> !) -> usize {
    let Some(cpus) = crate::boot::mp_cpus() else {
        return cpu_count();
    };
    let bsp = crate::boot::mp_bsp_lapic_id().unwrap_or(0);
    AP_MAIN.set(main);
    SMP_ACTIVE.store(true, Ordering::Release);
    let mut started = 1;
    for cpu in cpus.iter() {
        if cpu.lapic_id == bsp {
            continue;
        }
        if started >= MAX_CPUS {
            break;
        }
        cpu.extra.store(started as u64, Ordering::Relaxed);
        // Publishes everything above (the write is SeqCst) and starts the AP.
        cpu.goto_address.write(ap_entry);
        started += 1;
    }
    // Wait (at most 2 s) for the APs to finish bring-up.
    let deadline = crate::timer::now_ns() + 2_000_000_000;
    while ONLINE.load(Ordering::Acquire) < started && crate::timer::now_ns() < deadline {
        relax();
    }
    compute_siblings();
    cpu_count()
}

/// Pair up SMT siblings: CPUs whose APIC ids agree above the SMT bits.
fn compute_siblings() {
    let shift = crate::cpu::smt_shift();
    if shift == 0 {
        return;
    }
    let online: alloc::vec::Vec<(usize, u32)> = (0..MAX_CPUS)
        .filter_map(|i| {
            let c = percpu::of(i)?;
            c.online
                .load(Ordering::Acquire)
                .then(|| (i, c.lapic_id.load(Ordering::Relaxed)))
        })
        .collect();
    for &(i, id) in &online {
        if let Some(&(j, _)) = online
            .iter()
            .find(|&&(j, other)| j != i && other >> shift == id >> shift)
            && let Some(s) = SIBLING.get(i)
        {
            s.store(j as u32, Ordering::Relaxed);
        }
    }
}

/// First code an AP runs (Limine jumps here on its own 256 KiB stack).
unsafe extern "C" fn ap_entry(cpu: &limine::mp::Cpu) -> ! {
    crate::cpu::disable_interrupts();
    let index = cpu.extra.load(Ordering::Relaxed) as usize;
    percpu::init(index, cpu.lapic_id);
    crate::trap::load_idt();
    crate::mm::paging::init_cpu();
    crate::syscall::init();
    crate::fpu::init_cpu();
    crate::apic::init_cpu();
    crate::task::adopt_boot_thread();
    if let Some(c) = percpu::of(index) {
        c.online.store(true, Ordering::Release);
    }
    ONLINE.fetch_add(1, Ordering::AcqRel);
    match AP_MAIN.get() {
        Some(main) => main(index),
        None => crate::cpu::halt_forever(),
    }
}

/// Mark the bootstrap CPU online (from `boot::init`).
pub(crate) fn bsp_online() {
    if let Some(c) = percpu::of(0) {
        c.online.store(true, Ordering::Release);
    }
}

/// Ask CPU `index` to reschedule (the kernel's `resched` hook runs there).
pub fn send_resched(index: usize) {
    if let Some(c) = percpu::of(index)
        && c.online.load(Ordering::Acquire)
        && index != cpu_index()
    {
        crate::apic::send_ipi(c.lapic_id.load(Ordering::Relaxed), RESCHED_VECTOR);
    }
}

/// An operation run on other CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u64)]
enum Op {
    /// Nothing; answers to prove the target is responsive.
    Ping = 0,
    /// `invlpg a` if `b` (a root, or 0 for kernel addresses) is loaded.
    FlushPage = 1,
    /// Reload CR3 if root `b` is loaded.
    FlushAll = 2,
    /// Probe-read the byte at `a`; record the result per CPU.
    Probe = 3,
}

struct Mailbox {
    busy: AtomicBool,
    op: AtomicU64,
    a: AtomicU64,
    b: AtomicU64,
    pending: AtomicU64,
}

static MAILBOX: Mailbox = Mailbox {
    busy: AtomicBool::new(false),
    op: AtomicU64::new(0),
    a: AtomicU64::new(0),
    b: AtomicU64::new(0),
    pending: AtomicU64::new(0),
};

/// Per-CPU result of the last [`Op::Probe`]: `0x100 | byte` if it read,
/// `1` if it faulted, `0` if it did not run.
static PROBE_RESULT: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// Run any cross-call addressed to this CPU. Lock-free; called from the
/// IPI handler and from every spin loop.
pub(crate) fn service() {
    if !SMP_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let me = cpu_index();
    let bit = 1u64 << me;
    if MAILBOX.pending.load(Ordering::Acquire) & bit == 0 {
        return;
    }
    let (a, b) = (
        MAILBOX.a.load(Ordering::Relaxed),
        MAILBOX.b.load(Ordering::Relaxed),
    );
    let loaded = crate::cpu::read_cr3() & crate::mm::paging::ADDR_MASK;
    match MAILBOX.op.load(Ordering::Relaxed) {
        x if x == Op::FlushPage as u64 => {
            if b == 0 || b == loaded {
                crate::cpu::invlpg(a);
            }
        }
        x if x == Op::FlushAll as u64 => {
            if b == loaded {
                crate::cpu::reload_cr3();
            }
        }
        x if x == Op::Probe as u64 => {
            let r = match crate::mm::probe_read_u8(a) {
                Ok(v) => 0x100 | u32::from(v),
                Err(_) => 1,
            };
            if let Some(slot) = PROBE_RESULT.get(me) {
                slot.store(r, Ordering::Relaxed);
            }
        }
        _ => {}
    }
    MAILBOX.pending.fetch_and(!bit, Ordering::Release);
}

/// Spin-loop body: a pause hint plus servicing cross-calls.
pub fn relax() {
    core::hint::spin_loop();
    service();
}

/// Run `op` on every CPU in `targets` (never the caller) and wait. Returns
/// `false` if some target did not answer within 1 s (a halted CPU).
fn xcall(targets: u64, op: Op, a: u64, b: u64) -> bool {
    let targets = targets & online_mask() & !(1u64 << cpu_index());
    if targets == 0 {
        return true;
    }
    while MAILBOX
        .busy
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        relax();
    }
    MAILBOX.op.store(op as u64, Ordering::Relaxed);
    MAILBOX.a.store(a, Ordering::Relaxed);
    MAILBOX.b.store(b, Ordering::Relaxed);
    MAILBOX.pending.store(targets, Ordering::Release);
    for i in 0..MAX_CPUS {
        if targets & (1 << i) != 0
            && let Some(c) = percpu::of(i)
        {
            crate::apic::send_ipi(c.lapic_id.load(Ordering::Relaxed), XCALL_VECTOR);
        }
    }
    let deadline = crate::timer::now_ns() + 1_000_000_000;
    let mut answered = true;
    while MAILBOX.pending.load(Ordering::Acquire) != 0 {
        if crate::timer::now_ns() > deadline {
            answered = false;
            MAILBOX.pending.store(0, Ordering::Release);
            break;
        }
        core::hint::spin_loop();
    }
    MAILBOX.busy.store(false, Ordering::Release);
    answered
}

/// CPUs other than the caller that may have `root` loaded.
fn cpus_with_root(root: u64) -> u64 {
    fence(Ordering::SeqCst);
    (0..MAX_CPUS)
        .filter(|&i| percpu::of(i).is_some_and(|c| c.active_root.load(Ordering::SeqCst) == root))
        .fold(0, |m, i| m | (1 << i))
}

/// Record that the calling CPU is about to load `root` into CR3.
pub(crate) fn publish_root(root: u64) {
    percpu::this().active_root.store(root, Ordering::SeqCst);
}

/// Flush user page `virt` of the space rooted at `root` on every CPU.
pub(crate) fn flush_user_page(root: u64, virt: u64) {
    if crate::cpu::read_cr3() & crate::mm::paging::ADDR_MASK == root {
        crate::cpu::invlpg(virt);
    }
    xcall(cpus_with_root(root), Op::FlushPage, virt, root);
}

/// Flush every non-global entry of the space rooted at `root` on every CPU.
pub(crate) fn flush_user_all(root: u64) {
    if crate::cpu::read_cr3() & crate::mm::paging::ADDR_MASK == root {
        crate::cpu::reload_cr3();
    }
    xcall(cpus_with_root(root), Op::FlushAll, 0, root);
}

/// Flush kernel page `virt` on every CPU.
pub(crate) fn flush_kernel_page(virt: u64) {
    crate::cpu::invlpg(virt);
    fence(Ordering::SeqCst);
    xcall(u64::MAX, Op::FlushPage, virt, 0);
}

/// Check that every other online CPU answers a cross-call.
pub fn ping_all() -> bool {
    xcall(u64::MAX, Op::Ping, 0, 0)
}

/// Have every other online CPU probe-read the byte at kernel address
/// `addr`. Returns, per CPU index, `Some(Ok(byte))`, `Some(Err(()))` for a
/// fault, or `None` if the CPU is offline or is the caller (test support
/// for TLB shootdown).
pub fn probe_on_others(addr: u64) -> [Option<Result<u8, ()>>; MAX_CPUS] {
    for slot in &PROBE_RESULT {
        slot.store(0, Ordering::Relaxed);
    }
    xcall(u64::MAX, Op::Probe, addr, 0);
    let me = cpu_index();
    let online = online_mask();
    core::array::from_fn(|i| {
        if i == me || online & (1 << i) == 0 {
            return None;
        }
        match PROBE_RESULT.get(i).map(|r| r.load(Ordering::Relaxed)) {
            Some(r) if r & 0x100 != 0 => Some(Ok(r as u8)),
            Some(1) => Some(Err(())),
            _ => None,
        }
    })
}

/// Whether the local APICs run in x2APIC mode (M13a).
pub fn x2apic() -> bool {
    crate::apic::x2apic()
}
