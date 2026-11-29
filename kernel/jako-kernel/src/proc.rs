// SPDX-License-Identifier: GPL-2.0-only
//! Processes and scheduling: connects the portable scheduler policy
//! (`jako_core::sched`) to the frame layer's threads and timer.
//!
//! One process = one address space + one thread (for now). All state sits
//! behind one interrupt-safe lock. Every path that switches threads
//! computes the next thread under the lock, releases it, then switches.
//! Interrupts stay disabled from the decision until the switch.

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
use jako_core::sched::{Class, Scheduler, Stats};
use jako_fs::Ino;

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
/// Handle-table size per process.
const MAX_HANDLES: usize = 64;
/// Captured console output per process (for tests and diagnostics).
const MAX_CAPTURE: usize = 64 * 1024;

/// Kernel objects reachable through handles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KernelObject {
    /// The console (write-only).
    Console,
    /// A directory of the initramfs; grants lookups beneath it.
    Dir(Ino),
    /// An open regular file and its read offset.
    File {
        /// The file.
        ino: Ino,
        /// Next byte to read.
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

/// Load raw `program` bytes into a fresh address space and start it in
/// `class` with `arg` in `rdi` (M2 test programs).
pub fn spawn(program: &[u8], arg: u64, class: Class) -> Result<ThreadId, SpawnError> {
    spawn_regs(program, [arg, 0, 0], class)
}

/// Like [`spawn`], with `rdi`, `rsi`, `rdx` set from `regs`.
pub fn spawn_regs(program: &[u8], regs: [u64; 3], class: Class) -> Result<ThreadId, SpawnError> {
    let space = AddressSpace::new().map_err(SpawnError::Map)?;
    load(&space, program)?;
    start(space, CODE_BASE, STACK_TOP, regs, String::new(), class)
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
    start(space, elf.entry, rsp, [0, 0, 0], String::from(args), class)
}

fn start(
    space: AddressSpace,
    entry: u64,
    rsp: u64,
    regs: [u64; 3],
    args: String,
    class: Class,
) -> Result<ThreadId, SpawnError> {
    let mut table = HandleTable::new(MAX_HANDLES);
    let console = table
        .insert(KernelObject::Console, Rights::WRITE)
        .map_err(|_| SpawnError::Handles)?;
    let root = table
        .insert(KernelObject::Dir(Ino::ROOT), Rights::READ)
        .map_err(|_| SpawnError::Handles)?;
    if (console, root) != (handles::CONSOLE, handles::ROOT) {
        return Err(SpawnError::Handles);
    }
    let thread = arch::task::spawn_user(&space, entry, rsp, regs).map_err(SpawnError::Task)?;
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
    };
    arch::cpu::without_interrupts(|| {
        with_state(|st| {
            st.procs.insert(thread, process);
            st.sched.make_runnable(thread, class);
        })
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

/// Give up the CPU to other runnable tasks of the same or higher class.
pub fn yield_now() {
    arch::cpu::without_interrupts(|| {
        if let Some(next) = with_state(|st| st.dispatch(true)) {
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
pub fn exit_current(reason: ExitReason) -> ! {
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
