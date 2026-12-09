// SPDX-License-Identifier: GPL-2.0-only
//! Per-CPU data, reached through the GS base (ADR-0023).
//!
//! Every CPU has one [`PerCpu`] in a static array. The CPU's `IA32_GS_BASE`
//! points at it while the CPU runs kernel code. The trap and `syscall` entry
//! stubs `swapgs` on every entry from and return to user mode, so user code
//! never sees the kernel GS base, and a user-loaded GS never reaches the
//! kernel.
//!
//! The first three words are read by the entry assembly at fixed offsets
//! (checked at compile time below):
//! - `gs:0`: the struct's own address;
//! - `gs:8`: the `syscall` kernel stack;
//! - `gs:16`: the user stack-pointer scratch slot.
//!
//! The descriptor tables and the double-fault stack are written only by
//! their own CPU, and only during that CPU's bring-up.

use crate::gdt::{CpuTables, IST_STACK_SIZE};
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Most CPUs the kernel brings up. Extra CPUs stay parked.
pub const MAX_CPUS: usize = 16;

/// Per-CPU state.
#[repr(C, align(64))]
pub(crate) struct PerCpu {
    /// `gs:0`: the address of this struct.
    self_addr: AtomicU64,
    /// `gs:8`: kernel stack top for `syscall` (the current thread's).
    pub(crate) syscall_kernel_rsp: AtomicU64,
    /// `gs:16`: user stack pointer saved by the `syscall` entry stub.
    pub(crate) syscall_user_rsp: AtomicU64,
    /// Index of this CPU (0 = the bootstrap CPU).
    pub(crate) index: AtomicU32,
    /// Its local APIC id.
    pub(crate) lapic_id: AtomicU32,
    /// The thread running on this CPU.
    pub(crate) current: AtomicU32,
    /// Set once the CPU has finished bring-up.
    pub(crate) online: AtomicBool,
    /// Page-table root loaded in CR3 (an over-approximation, for TLB
    /// shootdown targeting: it is updated after each CR3 write).
    pub(crate) active_root: AtomicU64,
    /// GDT, TSS and double-fault stack (written by this CPU at bring-up only).
    pub(crate) tables: UnsafeCell<CpuTables>,
}

// SAFETY: every field except `tables` is atomic. `tables` is written only
// by its own CPU during bring-up, before anything else can observe it.
// Afterwards only the CPU itself touches it (TSS.RSP0 updates in
// `gdt::set_kernel_stack`, with interrupts disabled), and the hardware reads
// it.
unsafe impl Sync for PerCpu {}

const _: () = {
    assert!(core::mem::offset_of!(PerCpu, self_addr) == 0);
    assert!(core::mem::offset_of!(PerCpu, syscall_kernel_rsp) == 8);
    assert!(core::mem::offset_of!(PerCpu, syscall_user_rsp) == 16);
};

/// Offset of the `syscall` kernel stack slot (for the entry stub).
pub(crate) const SYSCALL_KERNEL_RSP: usize = 8;
/// Offset of the user stack scratch slot (for the entry stub).
pub(crate) const SYSCALL_USER_RSP: usize = 16;

impl PerCpu {
    const fn new() -> Self {
        Self {
            self_addr: AtomicU64::new(0),
            syscall_kernel_rsp: AtomicU64::new(0),
            syscall_user_rsp: AtomicU64::new(0),
            index: AtomicU32::new(0),
            lapic_id: AtomicU32::new(0),
            current: AtomicU32::new(0),
            online: AtomicBool::new(false),
            active_root: AtomicU64::new(0),
            tables: UnsafeCell::new(CpuTables::new()),
        }
    }

    /// The double-fault IST stack, as `[bottom, top)`.
    pub(crate) fn df_stack(&self) -> (u64, u64) {
        let bottom = self.tables.get() as u64 + core::mem::offset_of!(CpuTables, df_stack) as u64;
        (bottom, bottom + IST_STACK_SIZE as u64)
    }
}

static CPUS: [PerCpu; MAX_CPUS] = [const { PerCpu::new() }; MAX_CPUS];
/// Set once the bootstrap CPU's GS base points at `CPUS[0]`.
static READY: AtomicBool = AtomicBool::new(false);

/// The per-CPU data of CPU `index`.
pub(crate) fn of(index: usize) -> Option<&'static PerCpu> {
    CPUS.get(index)
}

/// The calling CPU's data.
pub(crate) fn this() -> &'static PerCpu {
    if !READY.load(Ordering::Acquire) {
        // Early boot: only the bootstrap CPU runs.
        return &CPUS[0];
    }
    let addr: u64;
    // SAFETY: after `init` the GS base of every running CPU points at its
    // `PerCpu` while in kernel mode (the entry stubs `swapgs` on every
    // transition), and `gs:0` holds that struct's address.
    unsafe { asm!("mov {}, gs:[0]", out(reg) addr, options(nostack, readonly, preserves_flags)) };
    // SAFETY: `addr` is the address of an element of the static `CPUS` array
    // (written by `init`), so it is valid for 'static and properly aligned.
    unsafe { &*(addr as *const PerCpu) }
}

/// Index of the calling CPU.
pub fn cpu_index() -> usize {
    this().index.load(Ordering::Relaxed) as usize
}

/// Set up CPU `index` on the calling CPU: its GDT and TSS, and its GS base.
/// Runs once per CPU, on that CPU, with interrupts disabled.
pub(crate) fn init(index: usize, lapic_id: u32) {
    let Some(cpu) = CPUS.get(index) else {
        return;
    };
    cpu.index.store(index as u32, Ordering::Relaxed);
    cpu.lapic_id.store(lapic_id, Ordering::Relaxed);
    cpu.self_addr
        .store(cpu as *const PerCpu as u64, Ordering::Relaxed);
    // Loading the GDT reloads GS with the null selector, which may clear the
    // GS base, so the base is written afterwards.
    crate::gdt::init_cpu(cpu);
    // SAFETY: GS_BASE now points at this CPU's `PerCpu` (a static).
    unsafe { crate::cpu::write_msr(crate::cpu::Msr::GsBase, cpu as *const PerCpu as u64) };
    // SAFETY: KERNEL_GS_BASE is the value user mode gets after `swapgs`: 0.
    unsafe { crate::cpu::write_msr(crate::cpu::Msr::KernelGsBase, 0) };
    if index == 0 {
        READY.store(true, Ordering::Release);
    }
}
