// SPDX-License-Identifier: GPL-2.0-only
//! Processes and scheduling: connects the portable scheduler policy
//! (`jako_core::sched`) to the frame layer's threads and timer.
//!
//! One process = one address space + one thread (for now). All state sits
//! behind one interrupt-safe lock. Every path that switches threads
//! computes the next thread under the lock, releases it, then switches.
//! Interrupts stay disabled from the decision until the switch.

use crate::arch;
use crate::arch::mm::paging::MapError;
use crate::arch::mm::space::{AddressSpace, UserPerms};
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::{TaskError, ThreadId};
use crate::arch::trap::{SyscallFrame, UserFault};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use jako_abi::{Errno, Rights, sys};
use jako_core::cap::HandleTable;
use jako_core::sched::{Class, Scheduler, Stats};

/// Where user code is loaded.
pub const CODE_BASE: u64 = 0x40_0000;
/// Top of the user stack (one page below it is mapped).
pub const STACK_TOP: u64 = 0x8000_0000;
/// Ticks a task may run before others of its class get a turn (10 ms at 1 kHz).
const QUANTUM_TICKS: u32 = 10;
/// Handle-table size per process.
const MAX_HANDLES: usize = 64;

/// Kernel objects reachable through handles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelObject {
    /// The debug console / progress channel.
    DebugConsole,
}

/// Why a process stopped.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)] // payloads are for diagnostics (Debug output) and future waiters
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
#[allow(dead_code)] // `space`, `class` and `handles` are read by M3 syscalls
pub struct Process {
    /// The user address space.
    pub space: AddressSpace,
    /// Scheduling class.
    pub class: Class,
    /// Number of `DEBUG_PROGRESS` calls.
    pub progress: u64,
    /// Times the scheduler dispatched this process.
    pub dispatches: u64,
    /// Tick of the first dispatch.
    pub first_dispatch_tick: Option<u64>,
    /// Why and when it stopped.
    pub exit: Option<(ExitReason, u64)>,
    /// Capabilities held by the process. Syscalls start checking them in M3.
    pub handles: HandleTable<KernelObject>,
}

struct State {
    sched: Scheduler<ThreadId>,
    procs: BTreeMap<ThreadId, Process>,
    /// (wake-up tick, thread, class)
    sleepers: Vec<(u64, ThreadId, Class)>,
    ticks: u64,
}

impl State {
    /// Run the scheduler and account the dispatch.
    fn dispatch(&mut self, keep_current: bool) -> ThreadId {
        let d = self.sched.schedule(keep_current);
        let ticks = self.ticks;
        if let Some(p) = self.procs.get_mut(&d.id) {
            p.dispatches += 1;
            p.first_dispatch_tick.get_or_insert(ticks);
        }
        d.id
    }
}

static STATE: IrqSpinLock<Option<State>> = IrqSpinLock::new(None);

fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.lock().as_mut().map(f)
}

/// Errors from process creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnError {
    /// Mapping user memory failed.
    Map(MapError),
    /// Creating the thread failed.
    Task(TaskError),
    /// The program does not fit in one page.
    TooLarge,
    /// The handle table could not be set up.
    Handles,
}

/// Start the process layer: the idle thread, the scheduler and the hooks.
/// The calling (boot) thread becomes an `Interactive` task.
pub fn init() -> Result<(), TaskError> {
    let idle = arch::task::spawn_kernel(arch::cpu::idle_forever)?;
    let mut sched = Scheduler::new(idle, QUANTUM_TICKS);
    sched.set_current(arch::task::current(), Class::Interactive);
    *STATE.lock() = Some(State {
        sched,
        procs: BTreeMap::new(),
        sleepers: Vec::new(),
        ticks: 0,
    });
    arch::trap::set_hooks(arch::trap::Hooks {
        timer_tick: on_tick,
        syscall: on_syscall,
        user_fault: on_user_fault,
    });
    Ok(())
}

/// Load `program` into a fresh address space and start it in `class`.
pub fn spawn(program: &[u8], arg: u64, class: Class) -> Result<ThreadId, SpawnError> {
    let space = AddressSpace::new().map_err(SpawnError::Map)?;
    load(&space, program)?;
    spawn_in(space, arg, class)
}

/// Map `program` at [`CODE_BASE`] and one stack page below [`STACK_TOP`].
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

/// Start a thread at [`CODE_BASE`] in an already loaded `space`.
pub fn spawn_in(space: AddressSpace, arg: u64, class: Class) -> Result<ThreadId, SpawnError> {
    let mut handles = HandleTable::new(MAX_HANDLES);
    handles
        .insert(KernelObject::DebugConsole, Rights::WRITE)
        .map_err(|_| SpawnError::Handles)?;
    let thread =
        arch::task::spawn_user(&space, CODE_BASE, STACK_TOP, arg).map_err(SpawnError::Task)?;
    let process = Process {
        space,
        class,
        progress: 0,
        dispatches: 0,
        first_dispatch_tick: None,
        exit: None,
        handles,
    };
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs.insert(thread, process);
            st.sched.make_runnable(thread, class);
        })
    });
    Ok(thread)
}

/// Scheduler tick count (1 kHz while the timer runs).
pub fn ticks() -> u64 {
    with_state(|st| st.ticks).unwrap_or(0)
}

/// Scheduler statistics.
pub fn sched_stats() -> Stats {
    with_state(|st| st.sched.stats()).unwrap_or_default()
}

/// Inspect a process.
pub fn with_process<R>(id: ThreadId, f: impl FnOnce(&Process) -> R) -> Option<R> {
    STATE
        .lock()
        .as_ref()
        .and_then(|st| st.procs.get(&id).map(f))
}

/// Block the calling thread for `n` timer ticks.
pub fn sleep_ticks(n: u64) {
    arch::cpu::without_interrupts(|| {
        let next = with_state(|st| {
            let me = arch::task::current();
            let class = st.sched.current().map_or(Class::Interactive, |(_, c)| c);
            st.sleepers.push((st.ticks + n, me, class));
            st.dispatch(false)
        });
        if let Some(next) = next {
            let _ = arch::task::switch_to(next);
        }
    });
}

/// Stop a process that is not the caller. Its record stays until [`collect`].
pub fn kill(id: ThreadId) -> Result<(), TaskError> {
    arch::cpu::without_interrupts(|| {
        arch::task::kill(id)?;
        with_state(|st| {
            st.sched.remove(id);
            st.sleepers.retain(|&(_, t, _)| t != id);
            let ticks = st.ticks;
            if let Some(p) = st.procs.get_mut(&id) {
                p.exit.get_or_insert((ExitReason::Killed, ticks));
            }
        });
        Ok(())
    })
}

/// Remove a stopped process and release its resources. Returns its final record.
pub fn collect(id: ThreadId) -> Option<Process> {
    arch::task::reap();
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
fn exit_current(reason: ExitReason) -> ! {
    arch::cpu::disable_interrupts();
    let me = arch::task::current();
    let next = with_state(|st| {
        let ticks = st.ticks;
        if let Some(p) = st.procs.get_mut(&me) {
            p.exit = Some((reason, ticks));
        }
        st.sched.remove(me);
        st.dispatch(false)
    });
    match next {
        Some(next) => arch::task::exit_current(next),
        None => panic!("process exit before proc::init"),
    }
}

/// Timer hook (interrupt context, IF=0).
fn on_tick() {
    let next = with_state(|st| {
        st.ticks += 1;
        let now = st.ticks;
        let mut i = 0;
        while let Some(&(deadline, id, class)) = st.sleepers.get(i) {
            if deadline <= now {
                st.sleepers.swap_remove(i);
                st.sched.make_runnable(id, class);
            } else {
                i += 1;
            }
        }
        if st.sched.tick() {
            Some(st.dispatch(true))
        } else {
            None
        }
    })
    .flatten();
    if let Some(next) = next {
        let _ = arch::task::switch_to(next);
    }
}

/// Syscall hook (IF=0).
fn on_syscall(frame: &mut SyscallFrame<'_>) {
    let [a0, ..] = frame.args();
    match frame.number() {
        sys::EXIT => exit_current(ExitReason::Exited(a0)),
        sys::DEBUG_PROGRESS => {
            let me = arch::task::current();
            with_state(|st| {
                if let Some(p) = st.procs.get_mut(&me) {
                    p.progress += 1;
                }
            });
            frame.set_return(0);
        }
        sys::YIELD => {
            frame.set_return(0);
            if let Some(next) = with_state(|st| st.dispatch(true)) {
                let _ = arch::task::switch_to(next);
            }
        }
        _ => frame.set_return(Errno::NoSys.to_return()),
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
