// SPDX-License-Identifier: GPL-2.0-only
//! Processes and scheduling: connects the portable multi-CPU scheduler
//! policy (`jako_core::smp`, ADR-0023) to the frame layer's threads, timers
//! and IPIs.
//!
//! One process = one address space + one thread (for now), in its own trust
//! domain. All state sits behind one interrupt-safe lock.
//!
//! # Switching
//! Every path that switches threads:
//! 1. computes the next thread for *its own CPU* under the lock;
//! 2. releases the lock;
//! 3. if core scheduling asked for it, waits for the SMT sibling to leave
//!    its speculative task;
//! 4. switches.
//!
//! Interrupts stay disabled from the decision until the switch.
//!
//! # CPUs
//! - **Idle:** every CPU has its own idle thread. On an AP, that is the
//!   AP's boot context.
//! - **Ticks:** each CPU's timer drives its own preemption. Only CPU 0
//!   advances the global tick count and wakes sleepers.
//! - **The boot thread** (the test runner) is pinned to CPU 0, because it
//!   programs that CPU's timer.
//! - **Reschedule IPIs** kick an idle CPU when work becomes runnable, and
//!   stop a killed thread that is running on another CPU.

use crate::arch;
use crate::arch::mm::paging::{MapError, USER_END};
use crate::arch::mm::space::{AddressSpace, UserPerms};
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::{TaskError, ThreadId};
use crate::arch::trap::{SyscallFrame, UserFault};
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use jako_abi::{Errno, Rights, handles, sys};
use jako_core::cap::HandleTable;
use jako_core::elf::{self, ElfError};
use jako_core::sched::{Class, Stats};
use jako_core::smp::{SmpScheduler, SmpStats};
use jako_fs::Ino;

use crate::vfs::Node;

/// Where raw (non-ELF) test programs are loaded.
pub const CODE_BASE: u64 = 0x40_0000;
/// Top of the user stack.
pub const STACK_TOP: u64 = 0x8000_0000;
/// User stack size for ELF programs (256 KiB).
const STACK_PAGES: u64 = 64;
/// Start of the `map_anon` region (64 GiB, far above code and stack).
pub const HEAP_BASE: u64 = 0x10_0000_0000;
/// Ticks a task may run before others of its class get a turn (10 ms at 1 kHz).
const QUANTUM_TICKS: u32 = 10;
/// Frequency of the periodic scheduler tick on every CPU.
pub const TICK_HZ: u32 = 1000;
/// Trust domain of kernel threads.
pub const KERNEL_DOMAIN: u32 = 0;
/// Handle-table size per process.
const MAX_HANDLES: usize = 64;
/// Captured console output per process (for tests and diagnostics).
const MAX_CAPTURE: usize = 64 * 1024;

/// Kernel objects reachable through handles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelObject {
    /// The console (write-only).
    Console,
    /// A directory; grants lookups beneath it (and, with `WRITE`,
    /// creating and removing names beneath it).
    Dir(Node),
    /// An open regular file and its offset.
    File {
        /// The file.
        node: Node,
        /// Next byte to read or write.
        offset: u64,
    },
}

/// Why a process stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    /// Called `exit(code)`.
    Exited(u64),
    /// Hit an unresolvable fault.
    Faulted(UserFault),
    /// Killed by the kernel.
    Killed,
}

/// A process and its accounting.
#[derive(Debug)]
pub struct Process {
    /// The user address space.
    pub space: AddressSpace,
    /// Argument string (`sys::ARGS`).
    pub args: String,
    /// Number of `DEBUG_PROGRESS` calls.
    pub progress: u64,
    /// Times the scheduler dispatched this process.
    pub dispatches: u64,
    /// Tick of the first dispatch.
    pub first_dispatch_tick: Option<u64>,
    /// Why and when it stopped.
    pub exit: Option<(ExitReason, u64)>,
    /// Capabilities held by the process.
    pub handles: HandleTable<KernelObject>,
    /// Console output, captured up to `MAX_CAPTURE` bytes.
    pub output: Vec<u8>,
    /// The most recent syscall error.
    pub last_error: Option<Errno>,
    /// Next free address of the `map_anon` region.
    pub heap_next: u64,
    /// Trust domain (ARCHITECTURE §8): one per process for now.
    pub domain: u32,
    /// The app identity the learner keys on: FNV-1a of the program name
    /// (the first argument that is not an option, e.g. the `.wasm` path).
    pub app: u64,
}

struct Sleeper {
    deadline: u64,
    id: ThreadId,
    class: Class,
    dom: u32,
    /// The CPU the thread is pinned to, if any.
    pin: Option<usize>,
}

struct State {
    sched: SmpScheduler<ThreadId, u32>,
    procs: BTreeMap<ThreadId, Process>,
    sleepers: Vec<Sleeper>,
    /// Kernel threads blocked in [`block_current`].
    blocked: Vec<ThreadId>,
    /// Wake-ups that arrived before their thread blocked.
    wake_pending: Vec<ThreadId>,
    ticks: u64,
    /// Dispatches after which a non-evicting CPU ran speculative work next
    /// to a sibling running another domain (must stay 0).
    core_violations: u64,
    /// Per CPU: the class and domain of the last task dispatched there.
    last_run: Vec<Option<(Class, u32)>>,
    /// Switches that needed a domain barrier (to or from a speculative task
    /// of another domain).
    barriers: u64,
}

/// A scheduling decision for one CPU, carried out after the lock is released.
struct Decision {
    next: ThreadId,
    /// An SMT sibling that must leave its speculative task first.
    wait_for: Option<usize>,
    /// Issue a domain barrier (IBPB, L1D flush) before switching.
    barrier: bool,
}

impl State {
    /// Run the scheduler for `cpu` and account the dispatch.
    fn dispatch(&mut self, cpu: usize, keep_current: bool) -> Decision {
        let d = self.sched.schedule(cpu, keep_current);
        let now = self.sched.current(cpu).map(|r| (r.class, r.dom));
        let before = self.last_run.get(cpu).copied().flatten();
        let speculative = |x: Option<(Class, u32)>| x.is_some_and(|(c, _)| c == Class::Speculative);
        let domain = |x: Option<(Class, u32)>| x.map_or(KERNEL_DOMAIN, |(_, d)| d);
        let barrier = (speculative(before) || speculative(now)) && domain(before) != domain(now);
        if barrier {
            self.barriers += 1;
        }
        if let Some(slot) = self.last_run.get_mut(cpu) {
            *slot = now;
        }
        let ticks = self.ticks;
        if let Some(p) = self.procs.get_mut(&d.id) {
            p.dispatches += 1;
            p.first_dispatch_tick.get_or_insert(ticks);
        }
        if let Some(s) = self.sched.sibling(cpu) {
            for (a, b) in [(cpu, s), (s, cpu)] {
                if let Some(r) = self.sched.current(a)
                    && r.class == Class::Speculative
                    && !self.sched.is_evicting(a)
                    && self.sched.current(b).is_some_and(|x| x.dom != r.dom)
                {
                    self.core_violations += 1;
                }
            }
        }
        Decision {
            next: d.id,
            wait_for: d.wait_for,
            barrier,
        }
    }

    /// An online CPU other than `except` that is idle, to kick with an IPI.
    fn idle_cpu(&self, except: usize) -> Option<usize> {
        (0..self.sched.cpu_count())
            .find(|&c| c != except && arch::smp::online(c) && self.sched.current(c).is_none())
    }

    /// Reschedule `cpu`, whose running thread is `me`, if needed. A thread
    /// that is no longer the scheduler's current (it was killed while
    /// running here) is always switched away from.
    fn resched(&mut self, cpu: usize, me: ThreadId, tick: bool) -> Option<Decision> {
        let stale =
            self.sched.idle(cpu) != Some(me) && self.sched.current(cpu).map(|r| r.id) != Some(me);
        if stale {
            return Some(self.dispatch(cpu, false));
        }
        let needed = if tick {
            self.sched.tick(cpu)
        } else {
            self.sched.needs_resched(cpu)
        };
        needed.then(|| self.dispatch(cpu, true))
    }
}

/// Carry out a decision (interrupts disabled).
fn run(d: Decision) {
    wait_for_sibling(d.wait_for);
    if d.barrier {
        arch::cpu::domain_barrier();
    }
    let _ = arch::task::switch_to(d.next);
}

/// Core scheduling: kick the sibling and wait (at most 50 ms) until it has
/// left its speculative task.
fn wait_for_sibling(sibling: Option<usize>) {
    let Some(s) = sibling else {
        return;
    };
    arch::smp::send_resched(s);
    let deadline = arch::timer::now_ns() + 50_000_000;
    while with_state(|st| st.sched.is_evicting(s)).unwrap_or(false)
        && arch::timer::now_ns() < deadline
    {
        arch::smp::relax();
    }
}

static STATE: IrqSpinLock<Option<State>> = IrqSpinLock::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.lock().as_mut().map(f)
}

/// Run `f` on the calling thread's process.
pub fn with_current<R>(f: impl FnOnce(&mut Process) -> R) -> Option<R> {
    let me = arch::task::current();
    with_state(|st| st.procs.get_mut(&me).map(f)).flatten()
}

/// Errors from process creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// Mapping user memory failed.
    Map(MapError),
    /// Creating the thread failed.
    Task(TaskError),
    /// A raw program does not fit in one page.
    TooLarge,
    /// The handle table could not be set up.
    Handles,
    /// The ELF image was rejected.
    Elf(ElfError),
    /// The argument string does not fit on the initial stack.
    ArgsTooLong,
}

/// Start the process layer: CPU 0's idle thread, the scheduler and the
/// hooks. The calling (boot) thread becomes an `Interactive` task pinned to
/// CPU 0.
pub fn init() -> Result<(), TaskError> {
    let idle = arch::task::spawn_kernel(arch::cpu::idle_forever)?;
    let mut sched = SmpScheduler::new(arch::smp::detected_cpus(), idle, QUANTUM_TICKS);
    sched.set_current(
        0,
        arch::task::current(),
        Class::Interactive,
        KERNEL_DOMAIN,
        true,
    );
    *STATE.lock() = Some(State {
        sched,
        procs: BTreeMap::new(),
        sleepers: Vec::new(),
        blocked: Vec::new(),
        wake_pending: Vec::new(),
        ticks: 0,
        core_violations: 0,
        last_run: alloc::vec![None; arch::smp::detected_cpus()],
        barriers: 0,
    });
    arch::trap::set_hooks(arch::trap::Hooks {
        timer_tick: on_tick,
        syscall: on_syscall,
        user_fault: on_user_fault,
        resched: on_resched,
    });
    Ok(())
}

/// Start the other CPUs and tell the scheduler about SMT siblings. Returns
/// the number of CPUs online.
pub fn start_cpus() -> usize {
    let online = arch::smp::start_aps(ap_main);
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            for cpu in 0..st.sched.cpu_count() {
                if let Some(s) = arch::smp::sibling(cpu) {
                    st.sched.set_siblings(cpu, s);
                }
            }
        })
    });
    online
}

/// An AP's life after bring-up: its boot context becomes its idle thread.
fn ap_main(cpu: usize) -> ! {
    let me = arch::task::current();
    with_state(|st| st.sched.set_idle(cpu, me));
    arch::timer::start_periodic(TICK_HZ);
    arch::cpu::idle_forever()
}

/// Load raw `program` bytes into a fresh address space and start it in
/// `class` with `arg` in `rdi` (M2 test programs).
pub fn spawn(program: &[u8], arg: u64, class: Class) -> Result<ThreadId, SpawnError> {
    spawn_regs(program, [arg, 0, 0], class)
}

/// Like [`spawn`], with `rdi`, `rsi`, `rdx` set from `regs`.
pub fn spawn_regs(program: &[u8], regs: [u64; 3], class: Class) -> Result<ThreadId, SpawnError> {
    let space = AddressSpace::new().map_err(SpawnError::Map)?;
    load(&space, program)?;
    start(
        space,
        CODE_BASE,
        STACK_TOP,
        regs,
        String::new(),
        class,
        None,
    )
}

/// Map raw `program` at [`CODE_BASE`] and one stack page below [`STACK_TOP`].
pub fn load(space: &AddressSpace, program: &[u8]) -> Result<(), SpawnError> {
    if program.len() > 4096 {
        return Err(SpawnError::TooLarge);
    }
    space
        .map_zeroed(CODE_BASE, UserPerms::READ_EXEC)
        .map_err(SpawnError::Map)?;
    space
        .write_bytes(CODE_BASE, program)
        .map_err(SpawnError::Map)?;
    space
        .map_zeroed(STACK_TOP - 4096, UserPerms::READ_WRITE)
        .map_err(SpawnError::Map)?;
    Ok(())
}

/// Start a raw program at [`CODE_BASE`] in an already loaded `space`.
pub fn spawn_in(space: AddressSpace, arg: u64, class: Class) -> Result<ThreadId, SpawnError> {
    start(
        space,
        CODE_BASE,
        STACK_TOP,
        [arg, 0, 0],
        String::new(),
        class,
        None,
    )
}

/// Load the ELF executable `image` and start it with argument string `args`
/// (readable through `sys::ARGS`). The process gets the console and the
/// initramfs root as handles 0 and 1.
pub fn spawn_elf(image: &[u8], args: &str, class: Class) -> Result<ThreadId, SpawnError> {
    let elf = elf::parse(image, USER_END).map_err(SpawnError::Elf)?;
    if args.len() > 4096 {
        return Err(SpawnError::ArgsTooLong);
    }
    let space = AddressSpace::new().map_err(SpawnError::Map)?;
    for seg in &elf.segments {
        let start = seg.vaddr & !0xFFF;
        let end = (seg.vaddr + seg.memsz).next_multiple_of(0x1000);
        let perms = UserPerms {
            write: seg.flags.write,
            exec: seg.flags.exec,
        };
        space
            .map_zeroed_range(start, (end - start) / 0x1000, perms)
            .map_err(SpawnError::Map)?;
        space
            .write_bytes(seg.vaddr, seg.data)
            .map_err(SpawnError::Map)?;
    }
    space
        .map_zeroed_range(
            STACK_TOP - STACK_PAGES * 0x1000,
            STACK_PAGES,
            UserPerms::READ_WRITE,
        )
        .map_err(SpawnError::Map)?;
    // `_start` is entered by `iretq`, not `call`. Mimic the SysV entry state
    // a function expects (rsp + 8 is 16-aligned) so the compiler's alignment
    // assumptions hold.
    let rsp = STACK_TOP - 8;
    start(
        space,
        elf.entry,
        rsp,
        [0, 0, 0],
        String::from(args),
        class,
        None,
    )
}

/// Load raw `program` and start it in `class`, pinned to CPU `cpu` (it
/// never runs anywhere else).
pub fn spawn_pinned(
    program: &[u8],
    arg: u64,
    class: Class,
    cpu: usize,
) -> Result<ThreadId, SpawnError> {
    let space = AddressSpace::new().map_err(SpawnError::Map)?;
    load(&space, program)?;
    start(
        space,
        CODE_BASE,
        STACK_TOP,
        [arg, 0, 0],
        String::new(),
        class,
        Some(cpu),
    )
}

fn start(
    space: AddressSpace,
    entry: u64,
    rsp: u64,
    regs: [u64; 3],
    args: String,
    class: Class,
    pin: Option<usize>,
) -> Result<ThreadId, SpawnError> {
    let mut table = HandleTable::new(MAX_HANDLES);
    let console = table
        .insert(KernelObject::Console, Rights::WRITE)
        .map_err(|_| SpawnError::Handles)?;
    let root = table
        .insert(KernelObject::Dir(Node::ROOT), Rights::READ)
        .map_err(|_| SpawnError::Handles)?;
    let tmp = table
        .insert(
            KernelObject::Dir(Node::Tmp(Ino::ROOT)),
            Rights::READ.with(Rights::WRITE),
        )
        .map_err(|_| SpawnError::Handles)?;
    if (console, root, tmp) != (handles::CONSOLE, handles::ROOT, handles::TMP) {
        return Err(SpawnError::Handles);
    }
    let thread = arch::task::spawn_user(&space, entry, rsp, regs).map_err(SpawnError::Task)?;
    let app = jako_intent_graph::fnv1a64(
        args.split_whitespace()
            .find(|w| !w.starts_with("--"))
            .unwrap_or("")
            .as_bytes(),
    );
    let process = Process {
        space,
        args,
        progress: 0,
        dispatches: 0,
        first_dispatch_tick: None,
        exit: None,
        handles: table,
        output: Vec::new(),
        last_error: None,
        heap_next: HEAP_BASE,
        domain: thread.0 + 1,
        app,
    };
    let dom = process.domain;
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let kick = with_state(|st| {
            st.procs.insert(thread, process);
            match pin {
                Some(p) => {
                    st.sched.make_runnable(p, thread, class, dom, true);
                    (p != cpu).then_some(p)
                }
                None => {
                    st.sched.make_runnable(cpu, thread, class, dom, false);
                    st.idle_cpu(cpu)
                }
            }
        })
        .flatten();
        if let Some(k) = kick {
            arch::smp::send_resched(k);
        }
    });
    Ok(thread)
}

/// Append console output to the calling process's capture buffer.
pub fn capture_output(data: &[u8]) {
    with_current(|p| {
        let room = MAX_CAPTURE.saturating_sub(p.output.len());
        p.output
            .extend_from_slice(data.get(..room.min(data.len())).unwrap_or(&[]));
    });
}

/// Scheduler tick count (1 kHz while the timer runs).
pub fn ticks() -> u64 {
    with_state(|st| st.ticks).unwrap_or(0)
}

/// Scheduler statistics (all CPUs).
pub fn sched_stats() -> Stats {
    smp_stats().sched
}

/// Multi-CPU scheduler statistics: dispatches, steals, evictions.
pub fn smp_stats() -> SmpStats {
    with_state(|st| st.sched.stats()).unwrap_or_default()
}

/// Core-scheduling violations seen at dispatch time (must stay 0).
pub fn core_violations() -> u64 {
    with_state(|st| st.core_violations).unwrap_or(0)
}

/// Switches that needed a domain barrier so far.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn domain_barriers() -> u64 {
    with_state(|st| st.barriers).unwrap_or(0)
}

/// Inspect a process.
pub fn with_process<R>(id: ThreadId, f: impl FnOnce(&Process) -> R) -> Option<R> {
    STATE
        .lock()
        .as_ref()
        .and_then(|st| st.procs.get(&id).map(f))
}

/// Block the calling thread for `n` timer ticks (CPU 0's ticks).
pub fn sleep_ticks(n: u64) {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let me = arch::task::current();
        let d = with_state(|st| {
            let (class, dom, pinned) = st
                .sched
                .current(cpu)
                .map_or((Class::Interactive, KERNEL_DOMAIN, false), |r| {
                    (r.class, r.dom, r.pinned)
                });
            st.sleepers.push(Sleeper {
                deadline: st.ticks + n,
                id: me,
                class,
                dom,
                pin: pinned.then_some(cpu),
            });
            st.dispatch(cpu, false)
        });
        if let Some(d) = d {
            run(d);
        }
    });
}

/// Create a kernel thread running `f`. It starts blocked: it first runs
/// after [`wake`].
pub fn spawn_blocked_kernel_thread(f: fn() -> !) -> Result<ThreadId, TaskError> {
    arch::cpu::without_interrupts(|| {
        let id = arch::task::spawn_kernel(f)?;
        with_state(|st| st.blocked.push(id));
        Ok(id)
    })
}

/// Block the calling kernel thread until [`wake`]. Returns at once if a
/// wake-up arrived since the thread last blocked.
pub fn block_current() {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let me = arch::task::current();
        let d = with_state(|st| {
            if let Some(i) = st.wake_pending.iter().position(|&t| t == me) {
                st.wake_pending.swap_remove(i);
                return None;
            }
            st.blocked.push(me);
            Some(st.dispatch(cpu, false))
        })
        .flatten();
        if let Some(d) = d {
            run(d);
        }
    });
}

/// Make the blocked kernel thread `id` runnable in `class` and trust domain
/// `dom`, preferably on an idle CPU. If it is not blocked yet, its next
/// [`block_current`] returns at once.
pub fn wake(id: ThreadId, class: Class, dom: u32) {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let kick = with_state(|st| {
            let Some(i) = st.blocked.iter().position(|&t| t == id) else {
                if !st.wake_pending.contains(&id) {
                    st.wake_pending.push(id);
                }
                return None;
            };
            st.blocked.swap_remove(i);
            let q = st.idle_cpu(cpu).unwrap_or(cpu);
            st.sched.make_runnable(q, id, class, dom, false);
            (q != cpu).then_some(q)
        })
        .flatten();
        if let Some(k) = kick {
            arch::smp::send_resched(k);
        }
    });
}

/// Give up the CPU to other runnable tasks of the same or higher class.
pub fn yield_now() {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        if let Some(d) = with_state(|st| st.dispatch(cpu, true)) {
            run(d);
        }
    });
}

/// Stop a process that is not the caller. Its record stays until [`collect`].
/// If it is running on another CPU, that CPU is told to switch away.
pub fn kill(id: ThreadId) -> Result<(), TaskError> {
    arch::cpu::without_interrupts(|| {
        arch::task::kill(id)?;
        let (running_on, dom) = with_state(|st| {
            let running_on = st.sched.remove(id);
            st.sleepers.retain(|s| s.id != id);
            let ticks = st.ticks;
            let dom = st.procs.get_mut(&id).map(|p| {
                p.exit.get_or_insert((ExitReason::Killed, ticks));
                p.domain
            });
            (running_on, dom)
        })
        .unwrap_or((None, None));
        if let Some(dom) = dom {
            crate::spec::forget_domain(dom);
        }
        if let Some(cpu) = running_on {
            arch::smp::send_resched(cpu);
        }
        Ok(())
    })
}

/// Remove a stopped process and release its resources. Returns its final
/// record. A thread killed while running on another CPU is released once
/// that CPU has switched away from it (waits at most 100 ms).
pub fn collect(id: ThreadId) -> Option<Process> {
    let deadline = arch::timer::now_ns() + 100_000_000;
    loop {
        arch::task::reap();
        if !arch::task::exists(id) || arch::timer::now_ns() > deadline {
            break;
        }
        arch::smp::relax();
    }
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            if st.procs.get(&id).is_some_and(|p| p.exit.is_some()) {
                st.procs.remove(&id)
            } else {
                None
            }
        })
    })
    .flatten()
}

/// End the calling user thread and switch away for good.
pub fn exit_current(reason: ExitReason) -> ! {
    arch::cpu::disable_interrupts();
    if let Some(dom) = with_current(|p| p.domain) {
        crate::spec::forget_domain(dom);
    }
    let cpu = arch::smp::cpu_index();
    let me = arch::task::current();
    let d = with_state(|st| {
        let ticks = st.ticks;
        if let Some(p) = st.procs.get_mut(&me) {
            p.exit = Some((reason, ticks));
        }
        st.sched.remove(me);
        st.dispatch(cpu, false)
    });
    match d {
        Some(d) => {
            wait_for_sibling(d.wait_for);
            if d.barrier {
                arch::cpu::domain_barrier();
            }
            arch::task::exit_current(d.next)
        }
        None => panic!("process exit before proc::init"),
    }
}

/// Timer hook (interrupt context, IF=0), on every CPU.
fn on_tick() {
    let cpu = arch::smp::cpu_index();
    if cpu == 0 {
        crate::spec::on_tick();
    }
    let me = arch::task::current();
    let (d, kick) = with_state(|st| {
        let mut woke = false;
        if cpu == 0 {
            st.ticks += 1;
            let now = st.ticks;
            let mut i = 0;
            while let Some(s) = st.sleepers.get(i) {
                if s.deadline <= now {
                    let s = st.sleepers.swap_remove(i);
                    let (q, pinned) = s.pin.map_or((cpu, false), |p| (p, true));
                    st.sched.make_runnable(q, s.id, s.class, s.dom, pinned);
                    woke = true;
                } else {
                    i += 1;
                }
            }
        }
        let kick = if woke { st.idle_cpu(cpu) } else { None };
        (st.resched(cpu, me, true), kick)
    })
    .unwrap_or((None, None));
    if let Some(k) = kick {
        arch::smp::send_resched(k);
    }
    if let Some(d) = d {
        run(d);
    }
}

/// Reschedule-IPI hook (interrupt context, IF=0).
fn on_resched() {
    let cpu = arch::smp::cpu_index();
    let me = arch::task::current();
    if let Some(d) = with_state(|st| st.resched(cpu, me, false)).flatten() {
        run(d);
    }
}

/// Syscall hook (IF=0).
fn on_syscall(frame: &mut SyscallFrame<'_>) {
    let args = frame.args();
    let result = match frame.number() {
        sys::EXIT => exit_current(ExitReason::Exited(args[0])),
        sys::DEBUG_PROGRESS => {
            with_current(|p| p.progress += 1);
            Ok(0)
        }
        sys::YIELD => {
            yield_now();
            Ok(0)
        }
        sys::SLEEP => {
            sleep_ticks(args[0].div_ceil(1_000_000_000 / u64::from(TICK_HZ)).max(1));
            Ok(0)
        }
        number => crate::syscall::dispatch(number, args),
    };
    frame.set_return(match result {
        Ok(value) => value,
        Err(e) => {
            with_current(|p| p.last_error = Some(e));
            e.to_return()
        }
    });
}

/// User-fault hook: the process is terminated.
fn on_user_fault(fault: &UserFault) -> ! {
    println!(
        "jako: process {:?} faulted: {fault:?}",
        arch::task::current()
    );
    exit_current(ExitReason::Faulted(*fault))
}
