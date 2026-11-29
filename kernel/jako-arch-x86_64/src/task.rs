// SPDX-License-Identifier: GPL-2.0-only
//! Threads and context switching (mechanism only; policy is in the kernel).
//!
//! Every thread has its own kernel stack. A switch saves the callee-saved
//! registers and the stack pointer of the current thread, loads the next
//! thread's address space, TSS.RSP0 and stack, and returns into it.
//!
//! - A new user thread starts at `jako_trap_return`, with a prepared
//!   interrupt frame that `iretq`s to ring 3.
//! - A new kernel thread starts at `jako_kthread_entry`, which enables
//!   interrupts and calls its function.
//!
//! # SMP
//! The current thread is per-CPU. Every thread has an `ON_CPU` flag:
//! - a CPU claims it, with an atomic swap, before switching to the thread;
//! - the CPU that switches away clears it, in the switch assembly, right
//!   after saving the thread's stack pointer.
//!
//! So a thread that was requeued by one CPU and picked by another is never
//! resumed before its registers are saved. Dead threads are reaped only
//! once they are off every CPU. Every operation runs with interrupts
//! disabled on the calling CPU.

use crate::cpu::without_interrupts;
use crate::gdt::{USER_CS, USER_DS};
use crate::mm::paging::{ADDR_MASK, kernel_root};
use crate::mm::space::AddressSpace;
use crate::mm::stack::KernelStack;
use crate::sync::IrqSpinLock;
use crate::trap::TrapFrame;
use alloc::vec::Vec;
use core::arch::global_asm;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Maximum number of threads alive at once.
pub const MAX_THREADS: usize = 64;
/// Kernel stack size per thread, in pages.
const KSTACK_PAGES: u64 = 8;
const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_RESERVED: u64 = 1 << 1;

/// Identifies a thread. `ThreadId(0)` is the boot thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ThreadId(pub u32);

/// Errors from thread operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskError {
    /// All `MAX_THREADS` slots are in use.
    NoSlot,
    /// Kernel stack allocation failed.
    OutOfMemory,
    /// No live thread with that id.
    NoSuchThread,
    /// The operation is not allowed on the running thread.
    IsCurrent,
}

#[derive(Debug)]
struct Thread {
    /// Keeps the page tables alive while the thread may run on them.
    _space: Option<AddressSpace>,
    _kstack: Option<KernelStack>,
    cr3: u64,
    kstack_top: u64,
    dead: bool,
}

static THREADS: IrqSpinLock<[Option<Thread>; MAX_THREADS]> =
    IrqSpinLock::new([const { None }; MAX_THREADS]);
static SAVED_RSP: [AtomicU64; MAX_THREADS] = [const { AtomicU64::new(0) }; MAX_THREADS];
/// Whether the thread is running on (or still switching away from) a CPU.
static ON_CPU: [AtomicBool; MAX_THREADS] = [const { AtomicBool::new(false) }; MAX_THREADS];

global_asm!(
    r#"
    .section .text.jako_task, "ax"
    .global jako_switch_context
    .global jako_kthread_entry
    // rdi: where to save the old stack pointer; rsi: the new stack pointer;
    // rdx: the old thread's ON_CPU flag, cleared once its state is saved.
    jako_switch_context:
        push rbp
        push rbx
        push r12
        push r13
        push r14
        push r15
        mov [rdi], rsp
        mov rsp, rsi
        mov byte ptr [rdx], 0
        pop r15
        pop r14
        pop r13
        pop r12
        pop rbx
        pop rbp
        ret
    // First return target of a new kernel thread; its function is in r12.
    jako_kthread_entry:
        sti
        call r12
        ud2
    .text
    "#
);

unsafe extern "C" {
    fn jako_switch_context(save: *mut u64, next: u64, prev_on_cpu: *mut bool);
    static jako_kthread_entry: u8;
    static jako_trap_return: u8;
}

/// Register the boot thread (the one running `kernel_main`) as thread 0.
pub(crate) fn init() {
    THREADS.lock()[0] = Some(Thread {
        _space: None,
        _kstack: None,
        cr3: kernel_root(),
        kstack_top: 0,
        dead: false,
    });
    ON_CPU[0].store(true, Ordering::Release);
    crate::percpu::this().current.store(0, Ordering::Relaxed);
}

/// Register the calling AP's boot context (Limine's stack) as a thread and
/// make it the CPU's current thread. Returns its id.
pub(crate) fn adopt_boot_thread() -> ThreadId {
    let thread = Thread {
        _space: None,
        _kstack: None,
        cr3: kernel_root(),
        kstack_top: 0,
        dead: false,
    };
    let mut threads = THREADS.lock();
    let Some(index) = threads.iter().position(Option::is_none) else {
        drop(threads);
        crate::cpu::halt_forever();
    };
    threads[index] = Some(thread);
    ON_CPU[index].store(true, Ordering::Release);
    crate::percpu::this()
        .current
        .store(index as u32, Ordering::Relaxed);
    ThreadId(index as u32)
}

/// The thread running on the calling CPU.
pub fn current() -> ThreadId {
    ThreadId(crate::percpu::this().current.load(Ordering::Relaxed))
}

/// Write `words` to the top of `stack` and return the resulting stack pointer.
fn push_initial(stack: &KernelStack, words: &[u64]) -> u64 {
    let rsp = stack.top() - (words.len() as u64) * 8;
    for (i, &w) in words.iter().enumerate() {
        // SAFETY: the stack is freshly mapped and writable, and no thread runs
        // on it yet. `rsp + 8*i` stays within its top `8 * words.len()` bytes,
        // which is far below its size (8 pages).
        unsafe { ((rsp + 8 * i as u64) as *mut u64).write(w) };
    }
    rsp
}

fn install(thread: Thread, rsp: u64) -> Result<ThreadId, TaskError> {
    let mut threads = THREADS.lock();
    let index = threads
        .iter()
        .position(Option::is_none)
        .ok_or(TaskError::NoSlot)?;
    SAVED_RSP[index].store(rsp, Ordering::Relaxed);
    ON_CPU[index].store(false, Ordering::Release);
    threads[index] = Some(thread);
    Ok(ThreadId(index as u32))
}

/// Create a user thread in `space` that starts at `entry` with stack pointer
/// `user_stack` and `args` in `rdi`, `rsi`, `rdx`. It does not run until switched to.
pub fn spawn_user(
    space: &AddressSpace,
    entry: u64,
    user_stack: u64,
    args: [u64; 3],
) -> Result<ThreadId, TaskError> {
    let stack = KernelStack::new(KSTACK_PAGES).map_err(|_| TaskError::OutOfMemory)?;
    let frame = TrapFrame {
        rax: 0,
        rbx: 0,
        rcx: 0,
        rdx: args[2],
        rsi: args[1],
        rdi: args[0],
        rbp: 0,
        r8: 0,
        r9: 0,
        r10: 0,
        r11: 0,
        r12: 0,
        r13: 0,
        r14: 0,
        r15: 0,
        vector: 0,
        error_code: 0,
        rip: entry,
        cs: u64::from(USER_CS),
        rflags: RFLAGS_IF | RFLAGS_RESERVED,
        rsp: user_stack,
        ss: u64::from(USER_DS),
    };
    // Switch frame (r15, r14, r13, r12, rbx, rbp, return address), then the trap frame.
    let ret = (&raw const jako_trap_return) as u64;
    let f = frame;
    let words = [
        0,
        0,
        0,
        0,
        0,
        0,
        ret,
        f.rax,
        f.rbx,
        f.rcx,
        f.rdx,
        f.rsi,
        f.rdi,
        f.rbp,
        f.r8,
        f.r9,
        f.r10,
        f.r11,
        f.r12,
        f.r13,
        f.r14,
        f.r15,
        f.vector,
        f.error_code,
        f.rip,
        f.cs,
        f.rflags,
        f.rsp,
        f.ss,
    ];
    let rsp = push_initial(&stack, &words);
    let top = stack.top();
    install(
        Thread {
            cr3: space.root(),
            kstack_top: top,
            _space: Some(space.clone()),
            _kstack: Some(stack),
            dead: false,
        },
        rsp,
    )
}

/// Create a kernel thread running `f` with interrupts enabled.
pub fn spawn_kernel(f: fn() -> !) -> Result<ThreadId, TaskError> {
    let stack = KernelStack::new(KSTACK_PAGES).map_err(|_| TaskError::OutOfMemory)?;
    let entry = (&raw const jako_kthread_entry) as u64;
    // r15, r14, r13, r12 = f, rbx, rbp, return address.
    let rsp = push_initial(&stack, &[0, 0, 0, f as usize as u64, 0, 0, entry]);
    let top = stack.top();
    install(
        Thread {
            cr3: kernel_root(),
            kstack_top: top,
            _space: None,
            _kstack: Some(stack),
            dead: false,
        },
        rsp,
    )
}

/// Switch to thread `next`. Returns when some other thread switches back to
/// the caller. Switching to the current thread is a no-op.
pub fn switch_to(next: ThreadId) -> Result<(), TaskError> {
    without_interrupts(|| {
        let cur = current();
        if next == cur {
            return Ok(());
        }
        let (cr3, top) = {
            let threads = THREADS.lock();
            match threads.get(next.0 as usize) {
                Some(Some(t)) if !t.dead => (t.cr3, t.kstack_top),
                _ => return Err(TaskError::NoSuchThread),
            }
        };
        let save = SAVED_RSP
            .get(cur.0 as usize)
            .ok_or(TaskError::NoSuchThread)?
            .as_ptr();
        let prev_on_cpu = ON_CPU
            .get(cur.0 as usize)
            .ok_or(TaskError::NoSuchThread)?
            .as_ptr();
        let claim = ON_CPU.get(next.0 as usize).ok_or(TaskError::NoSuchThread)?;
        // Wait until the CPU that last ran `next` has saved its state.
        while claim
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            crate::smp::relax();
        }
        let new_rsp = SAVED_RSP
            .get(next.0 as usize)
            .ok_or(TaskError::NoSuchThread)?
            .load(Ordering::Relaxed);
        crate::percpu::this()
            .current
            .store(next.0, Ordering::Relaxed);
        if top != 0 {
            crate::gdt::set_kernel_stack(top);
            crate::syscall::set_kernel_stack(top);
        }
        if crate::cpu::read_cr3() & ADDR_MASK != cr3 {
            crate::smp::publish_root(cr3);
            // SAFETY: `cr3` is the root of a live thread's space (kept alive
            // by its `Thread` entry) or the kernel root; all of them share the
            // kernel half, so this code and stack stay mapped.
            unsafe { crate::cpu::write_cr3(cr3) };
        }
        // SAFETY: `save` and `prev_on_cpu` point at the current thread's
        // slots. `new_rsp` was saved by a previous switch away from `next`
        // (or prepared by `spawn_*`), and the claim above guarantees that
        // switch has completed. `next` is alive, so its kernel stack is still
        // mapped. Interrupts are disabled, so nothing else runs on this CPU
        // during the switch.
        unsafe { jako_switch_context(save, new_rsp, prev_on_cpu) };
        Ok(())
    })
}

/// End the current thread and switch to `next`. The thread's resources are
/// released by a later [`reap`] from another thread.
pub fn exit_current(next: ThreadId) -> ! {
    crate::cpu::disable_interrupts();
    let cur = current();
    if let Some(Some(t)) = THREADS.lock().get_mut(cur.0 as usize) {
        t.dead = true;
    }
    // Mark-then-switch: `switch_to` refuses dead targets, but the current
    // thread is only the source here.
    let _ = switch_to(next);
    panic!("exit_current: switch to {next:?} failed");
}

/// Mark a thread other than the caller as dead. It is never switched to
/// again. If it is running on another CPU, it keeps running until that CPU
/// switches away from it (the kernel then reschedules that CPU).
pub fn kill(id: ThreadId) -> Result<(), TaskError> {
    if id == current() {
        return Err(TaskError::IsCurrent);
    }
    match THREADS.lock().get_mut(id.0 as usize) {
        Some(Some(t)) => {
            t.dead = true;
            Ok(())
        }
        _ => Err(TaskError::NoSuchThread),
    }
}

/// Release dead threads (their kernel stacks and address-space references).
/// Returns how many were released.
pub fn reap() -> usize {
    let cur = current().0 as usize;
    let dead: Vec<Thread> = {
        let mut threads = THREADS.lock();
        threads
            .iter_mut()
            .enumerate()
            .filter(|(i, t)| {
                *i != cur
                    && t.as_ref().is_some_and(|t| t.dead)
                    && !ON_CPU.get(*i).is_some_and(|f| f.load(Ordering::Acquire))
            })
            .filter_map(|(_, t)| t.take())
            .collect()
    };
    // Dropping outside the lock: freeing stacks and tables takes other locks.
    dead.len()
}

/// Whether thread `id` still has a slot (it has not been reaped).
pub fn exists(id: ThreadId) -> bool {
    THREADS
        .lock()
        .get(id.0 as usize)
        .is_some_and(Option::is_some)
}

/// Number of live (not dead) threads.
pub fn live_threads() -> usize {
    THREADS.lock().iter().flatten().filter(|t| !t.dead).count()
}
