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
use crate::arch::task::{TaskError, ThreadId, UserRegs};
use crate::arch::trap::{SyscallFrame, UserFault};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use jako_abi::{Errno, Rights, handles, sys};
use jako_core::cap::HandleTable;
use jako_core::elf::{self, ElfError};
use jako_core::sched::{Class, Stats};
use jako_core::smp::{SmpScheduler, SmpStats};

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
    /// A named pipe (M8, `crate::pipe`).
    Pipe(crate::pipe::PipeId),
    /// The screen (M8c, `crate::display`); only the compositor holds it.
    Display,
    /// An end of a pseudo-terminal (M9d, Linux personality): the master
    /// (the terminal emulator's end) or the slave (`/dev/pts/N`).
    Pty {
        /// The pty.
        id: u32,
        /// Which end.
        master: bool,
    },
    /// An `eventfd` counter (M9d).
    EventFd(u32),
    /// An `epoll` instance (M9d).
    Epoll(u32),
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
    /// A Linux process ended by a signal's default action (M9a).
    Signaled(u64),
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
    /// The process id: stable across undo restores (a restored process gets
    /// a new thread but keeps its pid), never reused.
    pub pid: u64,
    /// The scheduling class it was started in.
    pub class: Class,
    /// The CPU it is pinned to, if any.
    pub pin: Option<usize>,
    /// The Linux personality's state, for a Linux process (M9a): its
    /// system calls use the Linux ABI (`crate::linux`).
    pub linux: Option<Box<crate::linux::Task>>,
    /// The session it belongs to (M10): its root handle names that
    /// session's namespace, and its tmp handle the session's `/tmp`.
    pub session: u32,
    /// The parent's pid (M9b), or 0 for a process the kernel started (or an
    /// orphan, whose parent ended).
    pub ppid: u64,
    /// Whose capture buffer console output goes to: the pid of the
    /// process the kernel started, so a script's children add to its
    /// output (M9b). 0 means this process's own.
    pub capture: u64,
    /// The thread group (M9c): the pid of its first thread. A process's
    /// threads are records with the same `tgid`; `pid` is the thread id.
    pub tgid: u64,
    /// In a kernel wait that re-checks once per tick ([`poll_wait`]):
    /// waiting for an event, not working, though it wakes every tick.
    /// Cleared on the way back to user mode.
    pub polling: bool,
    /// Timer ticks (ms) it was running on a CPU (`/proc`, U5).
    pub cpu_ticks: u64,
}

/// The session kernel-started programs join ([`set_default_session`]).
static DEFAULT_SESSION: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(crate::namespace::BOOT_SESSION);

/// The session programs started by the kernel join from now on (the
/// desktop starts its own, M10). Children of a process join its session.
pub fn set_default_session(session: u32) {
    DEFAULT_SESSION.store(session, Ordering::Relaxed);
}

/// The session programs started by the kernel join.
pub fn default_session() -> u32 {
    DEFAULT_SESSION.load(Ordering::Relaxed)
}

/// The session of process `id`.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn session_of(id: ThreadId) -> Option<u32> {
    with_process(id, |p| p.session)
}

/// Trust domains are never reused: a restored process keeps its domain, so
/// a reused number could put two unrelated processes in one domain.
static NEXT_DOMAIN: AtomicU32 = AtomicU32::new(1);
static NEXT_PID: AtomicU64 = AtomicU64::new(1);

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
    /// Threads blocked in [`block_current`], with how to make them
    /// runnable again.
    blocked: Vec<Sleeper>,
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
    /// Undo (M8): while set, no user thread is dispatched. One the
    /// scheduler picks is parked in `parked` instead, to be made runnable
    /// again by [`thaw`].
    frozen: bool,
    parked: Vec<Sleeper>,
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
        let mut d = self.sched.schedule(cpu, keep_current);
        // Frozen: park every user thread the scheduler picks. It stopped at
        // a safe point (in user mode, or blocked in a syscall), because
        // those are the only places a user thread is switched from.
        while self.frozen && self.procs.contains_key(&d.id) {
            if let Some(r) = self.sched.current(cpu) {
                self.parked.push(Sleeper {
                    deadline: 0,
                    id: r.id,
                    class: r.class,
                    dom: r.dom,
                    pin: r.pinned.then_some(cpu),
                });
            }
            self.sched.remove(d.id);
            d = self.sched.schedule(cpu, false);
        }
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
        let freeze = self.frozen && self.procs.contains_key(&me);
        (needed || freeze).then(|| self.dispatch(cpu, true))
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
    /// No such file in the initramfs.
    NotFound,
    /// The session's namespace could not be built (M10).
    Namespace(Errno),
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
        frozen: false,
        parked: Vec::new(),
    });
    arch::trap::set_hooks(arch::trap::Hooks {
        timer_tick: on_tick,
        syscall: on_syscall,
        demand_fault: crate::linux::demand_fault,
        user_fault: on_user_fault,
        resched: on_resched,
        user_return: on_user_return,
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
    spawn_elf_with(image, args, class, false)
}

/// [`spawn_elf`], and with `display` the process also gets the screen as
/// handle 3 ([`handles::DISPLAY`]): the compositor (M8c).
pub fn spawn_elf_with(
    image: &[u8],
    args: &str,
    class: Class,
    display: bool,
) -> Result<ThreadId, SpawnError> {
    spawn_elf_full(image, args, class, display, None)
}

/// [`spawn_elf`] on pty `term` (U5): the process's console handle is the
/// pty's slave end, readable and writable, and it leads the pty's session.
pub fn spawn_elf_on(
    image: &[u8],
    args: &str,
    class: Class,
    term: u32,
) -> Result<ThreadId, SpawnError> {
    spawn_elf_full(image, args, class, false, Some(term))
}

fn spawn_elf_full(
    image: &[u8],
    args: &str,
    class: Class,
    display: bool,
    term: Option<u32>,
) -> Result<ThreadId, SpawnError> {
    let elf = elf::parse(image, USER_END).map_err(SpawnError::Elf)?;
    if elf.brand != elf::Brand::Jako {
        return Err(SpawnError::Elf(ElfError::NotSupported));
    }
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
    start_with(
        space,
        elf.entry,
        rsp,
        [0, 0, 0],
        String::from(args),
        class,
        None,
        display,
        None,
        term,
    )
}

/// Start the executable at `path` in the initramfs with argument string
/// `args`: a native Jako program (branded ELF, ADR-0034) gets `args`
/// through `sys::ARGS`; any other static ELF runs under the Linux
/// personality with `argv = [path, args...]`.
pub fn spawn_program(path: &str, args: &str, class: Class) -> Result<ThreadId, SpawnError> {
    spawn_program_in(path, args, class, default_session())
}

/// [`spawn_program`] in `session` (a child inherits its parent's).
pub fn spawn_program_in(
    path: &str,
    args: &str,
    class: Class,
    session: u32,
) -> Result<ThreadId, SpawnError> {
    let prev = default_session();
    set_default_session(session);
    let r = spawn_program_now(path, args, class);
    set_default_session(prev);
    r
}

fn spawn_program_now(path: &str, args: &str, class: Class) -> Result<ThreadId, SpawnError> {
    // A native program is an OS-image path; anything else is a Linux
    // program in the session's Linux view (M9b: static or dynamic).
    if let Some(image) = crate::vfs::read_file(path)
        && let Ok(elf) = elf::parse(image, USER_END)
        && elf.brand == elf::Brand::Jako
    {
        return spawn_elf(image, args, class);
    }
    crate::linux::spawn(path, args, class)
}

/// Start a Linux process (`crate::linux::spawn` built its space and stack).
pub fn start_linux(
    space: AddressSpace,
    entry: u64,
    rsp: u64,
    args: String,
    class: Class,
    linux: Box<crate::linux::Task>,
    term: Option<u32>,
) -> Result<ThreadId, SpawnError> {
    start_with(
        space,
        entry,
        rsp,
        [0, 0, 0],
        args,
        class,
        None,
        false,
        Some(linux),
        term,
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
    start_with(space, entry, rsp, regs, args, class, pin, false, None, None)
}

#[allow(clippy::too_many_arguments)]
fn start_with(
    space: AddressSpace,
    entry: u64,
    rsp: u64,
    regs: [u64; 3],
    args: String,
    class: Class,
    pin: Option<usize>,
    display: bool,
    linux: Option<Box<crate::linux::Task>>,
    term: Option<u32>,
) -> Result<ThreadId, SpawnError> {
    let mut table = HandleTable::new(MAX_HANDLES);
    // On a pty (U5) the console is its slave end.
    let (console_object, console_rights) = match term {
        Some(id) => (
            KernelObject::Pty { id, master: false },
            Rights::READ.with(Rights::WRITE),
        ),
        None => (KernelObject::Console, Rights::WRITE),
    };
    let console = table
        .insert(console_object, console_rights)
        .map_err(|_| SpawnError::Handles)?;
    // The root names the session's namespace (M10): read-write, because
    // writes are decided by what a path reaches (the image is read-only,
    // the tmpfs domains are not).
    let session = default_session();
    let view = if linux.is_some() {
        crate::namespace::View::Linux
    } else {
        crate::namespace::View::Native
    };
    let ns_root = crate::namespace::root(session, view).map_err(SpawnError::Namespace)?;
    let session_tmp = crate::vfs::session_tmp(session).map_err(SpawnError::Namespace)?;
    let root = table
        .insert(KernelObject::Dir(ns_root), Rights::READ.with(Rights::WRITE))
        .map_err(|_| SpawnError::Handles)?;
    let tmp = table
        .insert(
            KernelObject::Dir(Node::Tmp(session_tmp)),
            Rights::READ.with(Rights::WRITE),
        )
        .map_err(|_| SpawnError::Handles)?;
    if (console, root, tmp) != (handles::CONSOLE, handles::ROOT, handles::TMP) {
        return Err(SpawnError::Handles);
    }
    if display && table.insert(KernelObject::Display, Rights::WRITE) != Ok(handles::DISPLAY) {
        return Err(SpawnError::Handles);
    }
    let thread = arch::task::spawn_user(&space, entry, rsp, regs).map_err(SpawnError::Task)?;
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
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
        domain: NEXT_DOMAIN.fetch_add(1, Ordering::Relaxed),
        app,
        pid,
        class,
        pin,
        linux,
        session,
        ppid: 0,
        capture: 0,
        tgid: pid,
        polling: false,
        cpu_ticks: 0,
    };
    if let Some(id) = term {
        // Before it runs: the pty's session and foreground group are its.
        crate::linux::bind_pty(id, pid);
    }
    admit(thread, process);
    Ok(thread)
}

/// Whether a live process holds `object` in its native handle table (U5:
/// a terminal app's end of a pty).
pub fn any_handle(object: &KernelObject) -> bool {
    let mut found = false;
    for_each_process(|p| {
        if !found && p.exit.is_none() {
            found = p.handles.iter().any(|(_, c)| c.object == *object);
        }
    });
    found
}

fn app_of(args: &str) -> u64 {
    jako_intent_graph::fnv1a64(
        args.split_whitespace()
            .find(|w| !w.starts_with("--"))
            .unwrap_or("")
            .as_bytes(),
    )
}

/// Fork the calling (Linux) process (M9b): the child gets `space` (a
/// copy-on-write snapshot of the parent's), starts at `regs`, and copies
/// the parent's handles, session and capture. Returns the child's pid.
pub fn fork_current(
    space: AddressSpace,
    regs: &UserRegs,
    linux: Box<crate::linux::Task>,
) -> Result<u64, SpawnError> {
    let (handles, args, class, session, app, ppid, capture) = with_current(|p| {
        (
            p.handles.clone(),
            p.args.clone(),
            p.class,
            p.session,
            p.app,
            p.tgid,
            if p.capture != 0 { p.capture } else { p.tgid },
        )
    })
    .ok_or(SpawnError::Handles)?;
    let thread = arch::task::spawn_user_regs(&space, regs).map_err(SpawnError::Task)?;
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let process = Process {
        space,
        args,
        progress: 0,
        dispatches: 0,
        first_dispatch_tick: None,
        exit: None,
        handles,
        output: Vec::new(),
        last_error: None,
        heap_next: HEAP_BASE,
        domain: NEXT_DOMAIN.fetch_add(1, Ordering::Relaxed),
        app,
        pid,
        class,
        pin: None,
        linux: Some(linux),
        session,
        ppid,
        capture,
        tgid: pid,
        polling: false,
        cpu_ticks: 0,
    };
    admit(thread, process);
    Ok(pid)
}

/// Start a thread of the calling process (M9c `clone(CLONE_THREAD)`): it
/// shares the address space and the Linux group in `task`, starts at
/// `regs`, and joins the caller's thread group. Returns its thread id.
pub fn spawn_thread(regs: &UserRegs, task: Box<crate::linux::Task>) -> Result<u64, SpawnError> {
    let (space, handles, args, class, session, app, ppid, capture, tgid, domain) =
        with_current(|p| {
            (
                p.space.clone(),
                p.handles.clone(),
                p.args.clone(),
                p.class,
                p.session,
                p.app,
                p.ppid,
                p.capture,
                p.tgid,
                p.domain,
            )
        })
        .ok_or(SpawnError::Handles)?;
    let thread = arch::task::spawn_user_regs(&space, regs).map_err(SpawnError::Task)?;
    let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
    let process = Process {
        space,
        args,
        progress: 0,
        dispatches: 0,
        first_dispatch_tick: None,
        exit: None,
        handles,
        output: Vec::new(),
        last_error: None,
        heap_next: HEAP_BASE,
        domain,
        app,
        pid,
        class,
        pin: None,
        linux: Some(task),
        session,
        ppid,
        capture,
        tgid,
        polling: false,
        cpu_ticks: 0,
    };
    admit(thread, process);
    Ok(pid)
}

/// Run `f` on thread `id`'s record.
pub fn with_process_mut<R>(id: ThreadId, f: impl FnOnce(&mut Process) -> R) -> Option<R> {
    arch::cpu::without_interrupts(|| with_state(|st| st.procs.get_mut(&id).map(f))).flatten()
}

/// The live threads of thread group `tgid`.
pub fn threads_of(tgid: u64) -> Vec<ThreadId> {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs
                .iter()
                .filter(|(_, p)| p.tgid == tgid && p.exit.is_none())
                .map(|(&t, _)| t)
                .collect()
        })
        .unwrap_or_default()
    })
}

/// The thread with thread id `pid`, if it is live.
pub fn live_thread(pid: u64) -> Option<ThreadId> {
    thread_of(pid)
}

/// Replace the calling process's program (M9b `execve`): a new thread
/// starts at `regs` in `space` with the same pid, parent, handles, session
/// and capture; the calling thread then ends without an exit status. Only
/// returns on failure, before anything changed.
/// `after` runs once the new program owns the record (the Linux `exec`
/// wakes the pipes whose close-on-exec ends it closed: before that, a
/// woken reader would still see them held).
pub fn exec_current(
    space: AddressSpace,
    regs: &UserRegs,
    args: String,
    linux: Box<crate::linux::Task>,
    after: &dyn Fn(),
) -> Result<core::convert::Infallible, SpawnError> {
    let thread = arch::task::spawn_user_regs(&space, regs).map_err(SpawnError::Task)?;
    let me = arch::task::current();
    let app = app_of(&args);
    if let Some(dom) = with_current(|p| p.domain) {
        crate::spec::forget_domain(dom);
    }
    // Move the record to the new thread in one step under the state lock.
    let moved = admit_from(thread, |st| {
        let mut p = st.procs.remove(&me)?;
        p.space = space;
        p.args = args;
        p.app = app;
        p.linux = Some(linux);
        p.heap_next = HEAP_BASE;
        p.progress = 0;
        p.dispatches = 0;
        p.first_dispatch_tick = None;
        Some(p)
    });
    if !moved {
        let _ = kill(thread);
        return Err(SpawnError::Handles);
    }
    after();
    exit_current(ExitReason::Killed)
}

/// The thread of process `pid`, live or exited but not yet collected.
pub fn thread_of_any(pid: u64) -> Option<ThreadId> {
    arch::cpu::without_interrupts(|| {
        with_state(|st| st.procs.iter().find(|(_, p)| p.pid == pid).map(|(&t, _)| t)).flatten()
    })
}

/// What a `wait` found among the caller's children.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waited {
    /// Child `pid` ended this way; its record is gone.
    Reaped(u64, ExitReason),
    /// Matching children exist but none has ended.
    Running,
    /// No child matches.
    NoChild,
}

/// Reap one ended child of the calling process: any child for `pid` -1
/// (or 0, as there are no process groups yet), else child `pid`.
pub fn reap_child(pid: i64) -> Waited {
    let Some(me) = with_current(|p| p.tgid) else {
        return Waited::NoChild;
    };
    let found = arch::cpu::without_interrupts(|| {
        with_state(|st| {
            let mut any = false;
            let mut done = None;
            // Children are thread-group leaders; a group has ended when no
            // thread of it is alive.
            for (&t, p) in &st.procs {
                if p.ppid != me || p.pid != p.tgid || (pid > 0 && p.pid != pid as u64) {
                    continue;
                }
                any = true;
                let live = st
                    .procs
                    .values()
                    .any(|q| q.tgid == p.tgid && q.exit.is_none());
                if let (Some((r, _)), false) = (p.exit, live)
                    && done.is_none()
                {
                    done = Some((t, p.pid, r));
                }
            }
            let rest: Vec<ThreadId> = match done {
                Some((t, gid, _)) => st
                    .procs
                    .iter()
                    .filter(|&(&x, q)| x != t && q.tgid == gid)
                    .map(|(&x, _)| x)
                    .collect(),
                None => Vec::new(),
            };
            (any, done, rest)
        })
        .unwrap_or((false, None, Vec::new()))
    });
    match found {
        (_, Some((t, pid, reason)), rest) => {
            for r in rest {
                collect(r);
            }
            collect(t);
            Waited::Reaped(pid, reason)
        }
        (true, None, _) => Waited::Running,
        (false, None, _) => Waited::NoChild,
    }
}

/// Collect the records of ended processes nobody will wait for: children
/// whose parent has ended (orphans). Their memory is freed.
pub fn reap_orphans() {
    let orphans: Vec<ThreadId> = arch::cpu::without_interrupts(|| {
        with_state(|st| {
            let live: alloc::collections::BTreeSet<u64> = st
                .procs
                .values()
                .filter(|p| p.exit.is_none())
                .map(|p| p.tgid)
                .collect();
            // Orphans, and ended threads that are not a group's leader
            // (their group's leader carries its status).
            st.procs
                .iter()
                .filter(|(_, p)| {
                    p.exit.is_some() && (p.pid != p.tgid || p.ppid != 0 && !live.contains(&p.ppid))
                })
                .map(|(&t, _)| t)
                .collect()
        })
        .unwrap_or_default()
    });
    for t in orphans {
        collect(t);
    }
}

/// Print every process with its state (tests: what is a hung case doing?).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn debug_dump() {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            for (t, p) in &st.procs {
                let state = if p.exit.is_some() {
                    "ended"
                } else if st.blocked.iter().any(|b| b.id == *t) {
                    "blocked"
                } else if st.sleepers.iter().any(|b| b.id == *t) {
                    "sleeping"
                } else {
                    "runnable/running"
                };
                println!(
                    "  pid {} ppid {} thread {} {state} {:?}: {}",
                    p.pid,
                    p.ppid,
                    t.0,
                    p.exit.map(|e| e.0),
                    p.args
                );
                println!("    fds {}", crate::linux::debug_fds(p));
            }
            println!("  wake_pending {:?}", st.wake_pending);
        });
    });
}

/// Run `f` on every process record (live or ended).
pub fn for_each_process(mut f: impl FnMut(&Process)) {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            for p in st.procs.values() {
                f(p);
            }
        });
    });
}

/// Add `process` (whose thread is `thread`) and make it runnable, or park
/// it if the machine is frozen.
fn admit(thread: ThreadId, process: Process) {
    admit_from(thread, |_| Some(process));
}

/// [`admit`] a process that `take` produces under the state lock: `exec`
/// moves a record from one thread to another there, so nobody ever sees
/// the process missing. Returns false if `take` gave nothing.
fn admit_from(thread: ThreadId, take: impl FnOnce(&mut State) -> Option<Process>) -> bool {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let kick = with_state(|st| {
            let process = take(st)?;
            let (dom, class, pin) = (process.domain, process.class, process.pin);
            st.procs.insert(thread, process);
            if st.frozen {
                st.parked.push(Sleeper {
                    deadline: 0,
                    id: thread,
                    class,
                    dom,
                    pin,
                });
                return Some(None);
            }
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
            .map(Some)
            .or(Some(None))
        })
        .flatten();
        match kick {
            Some(Some(k)) => {
                arch::smp::send_resched(k);
                true
            }
            Some(None) => true,
            None => false,
        }
    })
}

/// Append console output to the calling process's capture buffer, or to
/// the one it inherited (the process the kernel started, M9b).
pub fn capture_output(data: &[u8]) {
    let target = with_current(|p| p.capture).unwrap_or(0);
    let append = |p: &mut Process| {
        let room = MAX_CAPTURE.saturating_sub(p.output.len());
        p.output
            .extend_from_slice(data.get(..room.min(data.len())).unwrap_or(&[]));
    };
    if target == 0 {
        with_current(append);
        return;
    }
    let delivered = arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs
                .values_mut()
                .find(|p| p.pid == target)
                .map(append)
                .is_some()
        })
        .unwrap_or(false)
    });
    if !delivered {
        with_current(append);
    }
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

/// One tick of a kernel wait that re-checks its condition every tick (the
/// Linux layer's pty, poll and wait loops, ADR-0046): the thread counts
/// as waiting, not busy ([`user_busy`]), until it returns to user mode.
pub fn poll_wait() {
    with_current(|p| p.polling = true);
    sleep_ticks(1);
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
        with_state(|st| {
            st.blocked.push(Sleeper {
                deadline: 0,
                id,
                class: Class::Background,
                dom: KERNEL_DOMAIN,
                pin: None,
            })
        });
        Ok(id)
    })
}

/// Block the calling thread until [`wake`] or [`wake_as`]. Returns at once
/// if a wake-up arrived since the thread last blocked. Works for kernel
/// threads and for user threads inside a syscall.
pub fn block_current() {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let me = arch::task::current();
        let d = with_state(|st| {
            if let Some(i) = st.wake_pending.iter().position(|&t| t == me) {
                st.wake_pending.swap_remove(i);
                return None;
            }
            let (class, dom, pinned) = st
                .sched
                .current(cpu)
                .map_or((Class::Interactive, KERNEL_DOMAIN, false), |r| {
                    (r.class, r.dom, r.pinned)
                });
            st.blocked.push(Sleeper {
                deadline: 0,
                id: me,
                class,
                dom,
                pin: pinned.then_some(cpu),
            });
            Some(st.dispatch(cpu, false))
        })
        .flatten();
        if let Some(d) = d {
            run(d);
        }
    });
}

/// Make the blocked thread `id` runnable again, in the class and domain it
/// blocked in. If it is not blocked yet, its next [`block_current`]
/// returns at once.
pub fn wake(id: ThreadId) {
    wake_with(id, None);
}

/// Like [`wake`], but run it in `class` and trust domain `dom` (the
/// speculative worker changes domain per batch).
pub fn wake_as(id: ThreadId, class: Class, dom: u32) {
    wake_with(id, Some((class, dom)));
}

fn wake_with(id: ThreadId, how: Option<(Class, u32)>) {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        let kick = with_state(|st| {
            let Some(i) = st.blocked.iter().position(|b| b.id == id) else {
                if !st.wake_pending.contains(&id) {
                    st.wake_pending.push(id);
                }
                return None;
            };
            let b = st.blocked.swap_remove(i);
            let (class, dom) = how.unwrap_or((b.class, b.dom));
            let (q, pinned) = match b.pin {
                Some(p) => (p, true),
                None => (st.idle_cpu(cpu).unwrap_or(cpu), false),
            };
            st.sched.make_runnable(q, id, class, dom, pinned);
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
            st.parked.retain(|s| s.id != id);
            st.wake_pending.retain(|&t| t != id);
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
        arch::cpu::without_interrupts(|| {
            with_state(|st| st.blocked.retain(|b| b.id != id));
        });
        crate::blk::cancel_waiter(id);
        crate::pipe::cancel_waiter(id);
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
    exit_current_then(reason, &|| {})
}

/// [`exit_current`], running `after` once the exit is recorded (and the
/// thread can no longer run), before switching away: the Linux exit wakes
/// its pipes' waiters there, so they see it gone.
pub fn exit_current_then(reason: ExitReason, after: &dyn Fn()) -> ! {
    arch::cpu::disable_interrupts();
    if let Some(dom) = with_current(|p| p.domain) {
        crate::spec::forget_domain(dom);
    }
    let cpu = arch::smp::cpu_index();
    let me = arch::task::current();
    with_state(|st| {
        let ticks = st.ticks;
        if let Some(p) = st.procs.get_mut(&me) {
            p.exit = Some((reason, ticks));
        }
        st.sched.remove(me);
    });
    after();
    // A terminal app whose program this was learns it is gone (U5).
    crate::linux::pty_hangups();
    let d = with_state(|st| st.dispatch(cpu, false));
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
        crate::blk::on_tick();
        crate::input::on_tick();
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
        let busy = match st.procs.get_mut(&me) {
            Some(p) => {
                p.cpu_ticks += 1;
                true
            }
            None => false,
        };
        crate::procfs::account(cpu, busy);
        if cpu == 0 && st.ticks.is_multiple_of(crate::procfs::LOAD_EVERY) {
            let running = st
                .procs
                .iter()
                .filter(|(t, p)| p.exit.is_none() && !p.polling && st.sched.locate(**t).is_some())
                .count();
            crate::procfs::sample_load(running as u64);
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
    if with_current(|p| p.linux.is_some()) == Some(true) {
        let nr = frame.number();
        // `rt_sigreturn` replaces every register, `rax` included.
        if nr == jako_linux::nr::rt_sigreturn {
            crate::linux::rt_sigreturn(frame);
            return;
        }
        let ret = crate::linux::syscall(nr, args, &|| frame.user_regs());
        frame.set_return(ret);
        // A call a signal interrupted runs again after the handler, when
        // the handler asked for it (`SA_RESTART`).
        if ret == (-(jako_linux::errno::EINTR as i64)) as u64
            && crate::linux::restart_after_signal(nr)
        {
            frame.restart(nr);
        }
        return;
    }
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

/// Return-to-user hook: deliver a Linux thread's pending signals (M9c).
/// The thread is no longer in a kernel wait.
fn on_user_return(frame: &mut SyscallFrame<'_>) {
    let linux = with_current(|p| {
        p.polling = false;
        p.linux.is_some()
    });
    if linux == Some(true) {
        crate::linux::on_user_return(frame);
    }
}

/// User-fault hook: the process is terminated.
fn on_user_fault(fault: &UserFault) -> ! {
    println!(
        "jako: process {:?} faulted: {fault:?}",
        arch::task::current()
    );
    exit_current(ExitReason::Faulted(*fault))
}

// ---- Undo (M8): freezing the machine, capture and restore -----------------

/// Why the machine could not be frozen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FreezeError {
    /// It is already frozen, or the caller is a user thread.
    Busy,
    /// A user thread did not leave its CPU in time.
    Timeout,
}

/// While this lives, no user thread runs anywhere ([`freeze`]). Dropping it
/// thaws the machine.
#[derive(Debug)]
pub struct Frozen {
    _private: (),
}

impl Drop for Frozen {
    fn drop(&mut self) {
        thaw();
    }
}

/// Stop every user thread at a safe point and keep them stopped until the
/// returned guard is dropped. Must be called from a kernel thread.
///
/// From the moment the flag is set, the scheduler parks every user thread
/// it picks; CPUs running one get a reschedule IPI. A user thread leaves
/// its CPU only in user mode (an interrupt) or blocked in a syscall, so
/// once none is on a CPU, every user register file sits in the trap frame
/// at the top of its kernel stack (`arch::task::user_regs`). Kernel threads
/// keep running.
pub fn freeze(timeout_ns: u64) -> Result<Frozen, FreezeError> {
    let me = arch::task::current();
    let kick = arch::cpu::without_interrupts(|| {
        with_state(|st| {
            if st.frozen || st.procs.contains_key(&me) {
                return Err(FreezeError::Busy);
            }
            st.frozen = true;
            Ok((0..st.sched.cpu_count())
                .filter(|&c| {
                    st.sched
                        .current(c)
                        .is_some_and(|r| st.procs.contains_key(&r.id))
                })
                .collect::<Vec<_>>())
        })
        .unwrap_or(Err(FreezeError::Busy))
    })?;
    let guard = Frozen { _private: () };
    let here = arch::smp::cpu_index();
    for cpu in kick {
        if cpu != here {
            arch::smp::send_resched(cpu);
        }
    }
    let deadline = arch::timer::now_ns() + timeout_ns;
    loop {
        let quiet = arch::cpu::without_interrupts(|| {
            with_state(|st| {
                let on_cpu = (0..st.sched.cpu_count()).any(|c| {
                    st.sched
                        .current(c)
                        .is_some_and(|r| st.procs.contains_key(&r.id))
                });
                !on_cpu && st.procs.keys().all(|&t| !arch::task::is_on_cpu(t))
            })
            .unwrap_or(true)
        });
        if quiet {
            return Ok(guard);
        }
        if arch::timer::now_ns() > deadline {
            return Err(FreezeError::Timeout); // `guard` thaws
        }
        arch::smp::relax();
    }
}

/// Undo the freeze: every parked user thread becomes runnable again.
fn thaw() {
    arch::cpu::without_interrupts(|| {
        let cpu = arch::smp::cpu_index();
        with_state(|st| {
            st.frozen = false;
            for p in core::mem::take(&mut st.parked) {
                let (q, pinned) = p.pin.map_or((cpu, false), |c| (c, true));
                st.sched.make_runnable(q, p.id, p.class, p.dom, pinned);
            }
        });
        for c in 0..arch::smp::cpu_count() {
            if c != cpu && arch::smp::online(c) {
                arch::smp::send_resched(c);
            }
        }
    });
}

/// What undo copies of a live process (cheap clones; the address space
/// is shared, not snapshotted, here).
#[derive(Debug)]
pub struct Capture {
    /// Its thread now.
    pub thread: ThreadId,
    /// Everything else a restore needs.
    pub image: Image,
}

/// A process as undo restores it: the address space and registers come
/// separately.
#[derive(Debug, Clone)]
pub struct Image {
    /// Stable process id.
    pub pid: u64,
    /// The address space (a COW snapshot once captured).
    pub space: AddressSpace,
    /// Its capabilities.
    pub handles: HandleTable<KernelObject>,
    /// Argument string.
    pub args: String,
    /// `map_anon` cursor.
    pub heap_next: u64,
    /// Trust domain.
    pub domain: u32,
    /// Learner identity.
    pub app: u64,
    /// Scheduling class.
    pub class: Class,
    /// Pinned CPU.
    pub pin: Option<usize>,
    /// Captured console output.
    pub output: Vec<u8>,
    /// `DEBUG_PROGRESS` count.
    pub progress: u64,
    /// Linux personality state (descriptors, memory map, ...).
    pub linux: Option<Box<crate::linux::Task>>,
    /// The session (M10).
    pub session: u32,
    /// The parent's pid (M9b).
    pub ppid: u64,
    /// Where console output is captured (M9b).
    pub capture: u64,
    /// The thread group (M9c).
    pub tgid: u64,
}

/// Every live user process (not exited), for a checkpoint. Call while
/// frozen.
pub fn capture_all() -> Vec<Capture> {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs
                .iter()
                .filter(|(_, p)| p.exit.is_none())
                .map(|(&thread, p)| Capture {
                    thread,
                    image: Image {
                        pid: p.pid,
                        space: p.space.clone(),
                        handles: p.handles.clone(),
                        args: p.args.clone(),
                        heap_next: p.heap_next,
                        domain: p.domain,
                        app: p.app,
                        class: p.class,
                        pin: p.pin,
                        output: p.output.clone(),
                        progress: p.progress,
                        linux: p.linux.clone(),
                        session: p.session,
                        ppid: p.ppid,
                        capture: p.capture,
                        tgid: p.tgid,
                    },
                })
                .collect()
        })
        .unwrap_or_default()
    })
}

/// Every user process, live or exited but not yet collected.
pub fn user_threads() -> Vec<ThreadId> {
    arch::cpu::without_interrupts(|| {
        with_state(|st| st.procs.keys().copied().collect()).unwrap_or_default()
    })
}

/// The live thread of process `pid`, if it has one.
pub fn thread_of(pid: u64) -> Option<ThreadId> {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs
                .iter()
                .find(|(_, p)| p.pid == pid && p.exit.is_none())
                .map(|(&t, _)| t)
        })
        .flatten()
    })
}

/// Start a process from an undo image with exactly `regs`. Called while
/// frozen, so it is parked until the thaw.
pub fn restore_process(image: Image, regs: &UserRegs) -> Result<ThreadId, SpawnError> {
    let thread = arch::task::spawn_user_regs(&image.space, regs).map_err(SpawnError::Task)?;
    let process = Process {
        space: image.space,
        args: image.args,
        progress: image.progress,
        dispatches: 0,
        first_dispatch_tick: None,
        exit: None,
        handles: image.handles,
        output: image.output,
        last_error: None,
        heap_next: image.heap_next,
        domain: image.domain,
        app: image.app,
        pid: image.pid,
        class: image.class,
        pin: image.pin,
        linux: image.linux,
        session: image.session,
        ppid: image.ppid,
        capture: image.capture,
        tgid: image.tgid,
        polling: false,
        cpu_ticks: 0,
    };
    admit(thread, process);
    Ok(thread)
}

/// Whether any user thread is running, runnable or parked (tests: has the
/// desktop gone quiet?). Threads blocked or asleep do not count.
pub fn user_busy() -> bool {
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            !st.parked.is_empty()
                || st
                    .procs
                    .iter()
                    .any(|(&t, p)| p.exit.is_none() && !p.polling && st.sched.locate(t).is_some())
        })
        .unwrap_or(false)
    })
}

/// What [`user_busy`] sees: the busy processes' pids and arguments.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn busy_list() -> String {
    let mut out = String::new();
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            for (&t, p) in &st.procs {
                if p.exit.is_none() && !p.polling && st.sched.locate(t).is_some() {
                    out.push_str(&alloc::format!("{} `{}`; ", p.pid, p.args));
                }
            }
        });
    });
    out
}

/// One live thread as `/proc` shows it (U5).
pub struct ProcInfo {
    /// Thread id.
    pub pid: u64,
    /// Thread group (the process's pid).
    pub tgid: u64,
    /// Parent pid.
    pub ppid: u64,
    /// `path arg...`.
    pub args: String,
    /// `R` running or runnable, `S` sleeping.
    pub state: u8,
    /// The CPU it runs or last ran on.
    pub cpu: usize,
    /// Ticks (ms) on a CPU.
    pub cpu_ticks: u64,
    /// Tick it first ran.
    pub start_tick: u64,
    /// The Linux group state, for a Linux process.
    pub linux: Option<alloc::sync::Arc<arch::sync::IrqSpinLock<crate::linux::Linux>>>,
}

/// Every live thread, by thread id; `tgid` selects one process's threads
/// (`None`: all).
pub fn snapshot(tgid: Option<u64>) -> Vec<ProcInfo> {
    let mut out = Vec::new();
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            for (&t, p) in &st.procs {
                if p.exit.is_some() || tgid.is_some_and(|g| g != p.tgid) {
                    continue;
                }
                let at = st.sched.locate(t);
                out.push(ProcInfo {
                    pid: p.pid,
                    tgid: p.tgid,
                    ppid: p.ppid,
                    args: p.args.clone(),
                    state: if at.is_some() && !p.polling {
                        b'R'
                    } else {
                        b'S'
                    },
                    cpu: at.map_or(0, |(c, _)| c),
                    cpu_ticks: p.cpu_ticks,
                    start_tick: p.first_dispatch_tick.unwrap_or(0),
                    linux: p.linux.as_ref().map(|l| l.group.clone()),
                });
            }
        });
    });
    out.sort_by_key(|i| i.pid);
    out
}

/// The pid of thread `t`'s process.
pub fn pid_of(t: ThreadId) -> Option<u64> {
    with_process(t, |p| p.pid)
}
