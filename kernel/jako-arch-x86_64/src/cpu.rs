// SPDX-License-Identifier: GPL-2.0-only
//! CPU control primitives: interrupt flag, halting, control registers, MSRs.

use core::arch::asm;

const RFLAGS_IF: u64 = 1 << 9;

/// Disable interrupts and halt this CPU forever.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only stops this CPU. It does not touch memory,
        // and halting is always a valid terminal state for the kernel.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

/// Enable interrupts and sleep between them forever (the idle loop).
pub fn idle_forever() -> ! {
    loop {
        // SAFETY: `sti; hlt` enables interrupts and waits for the next one.
        // `sti` delays interrupt delivery by one instruction, so no wakeup is
        // lost between the two.
        unsafe { asm!("sti", "hlt", options(nomem, nostack)) }
    }
}

/// Whether interrupts are enabled on this CPU.
pub fn interrupts_enabled() -> bool {
    let rflags: u64;
    // SAFETY: `pushfq; pop` reads RFLAGS through the stack and has no other effect.
    unsafe { asm!("pushfq", "pop {}", out(reg) rflags, options(nomem, preserves_flags)) }
    rflags & RFLAGS_IF != 0
}

/// Enable interrupts on this CPU.
pub fn enable_interrupts() {
    // SAFETY: the IDT is installed before anything can call this (see
    // `boot::init`), so every interrupt that arrives has a handler.
    unsafe { asm!("sti", options(nomem, nostack)) }
}

/// Disable interrupts on this CPU.
pub fn disable_interrupts() {
    // SAFETY: masking interrupts cannot violate memory safety.
    unsafe { asm!("cli", options(nomem, nostack)) }
}

/// Execute a breakpoint instruction (`int3`). The kernel's handler counts it
/// and resumes; see [`crate::trap::breakpoint_count`].
pub fn breakpoint() {
    // SAFETY: `int3` raises #BP, which the IDT handles and returns from.
    unsafe { asm!("int3", options(nomem, nostack)) }
}

/// Read the time-stamp counter.
pub fn rdtsc() -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: `rdtsc` only reads the TSC into edx:eax.
    unsafe { asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags)) }
    (u64::from(hi) << 32) | u64::from(lo)
}

pub(crate) fn read_cr2() -> u64 {
    let value: u64;
    // SAFETY: reading CR2 (the faulting address) has no side effects.
    unsafe { asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

pub(crate) fn read_cr3() -> u64 {
    let value: u64;
    // SAFETY: reading CR3 has no side effects.
    unsafe { asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

pub(crate) fn invlpg(virt: u64) {
    // SAFETY: invalidating a TLB entry only drops a cached translation.
    unsafe { asm!("invlpg [{}]", in(reg) virt, options(nostack, preserves_flags)) }
}

/// Model-specific registers used by the kernel.
#[derive(Debug, Clone, Copy)]
#[repr(u32)]
pub(crate) enum Msr {
    ApicBase = 0x1B,
    Efer = 0xC000_0080,
    Star = 0xC000_0081,
    Lstar = 0xC000_0082,
    Fmask = 0xC000_0084,
    GsBase = 0xC000_0101,
    KernelGsBase = 0xC000_0102,
}

pub(crate) fn read_msr(msr: Msr) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: every `Msr` variant names an architectural MSR present on all
    // x86_64 CPUs, so `rdmsr` cannot fault.
    unsafe {
        asm!("rdmsr", in("ecx") msr as u32, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

/// # Safety
/// The new value must keep the CPU in a state the kernel supports (e.g. never
/// clear EFER.LME or relocate the APIC under a live mapping).
pub(crate) unsafe fn write_msr(msr: Msr, value: u64) {
    // SAFETY: the MSR exists (see `read_msr`); the caller vouches for the value.
    unsafe {
        asm!("wrmsr", in("ecx") msr as u32, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags))
    }
}

/// Load a new page-table root.
///
/// # Safety
/// `root` must be the physical address of a valid PML4 whose kernel half
/// matches the kernel's (as every `AddressSpace` root does), so the code and
/// stack currently running stay mapped.
pub(crate) unsafe fn write_cr3(root: u64) {
    // SAFETY: the caller guarantees the new tables map the running kernel.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) }
}

/// Flush all non-global TLB entries by reloading CR3.
pub(crate) fn reload_cr3() {
    let root = read_cr3();
    // SAFETY: reloading the current root keeps every mapping as it is.
    unsafe { write_cr3(root) }
}

/// Run `f` with interrupts disabled, restoring the previous state afterwards.
pub fn without_interrupts<R>(f: impl FnOnce() -> R) -> R {
    let were_enabled = interrupts_enabled();
    disable_interrupts();
    let result = f();
    if were_enabled {
        enable_interrupts();
    }
    result
}

/// `cpuid` with `leaf` and `subleaf`: (eax, ebx, ecx, edx).
pub(crate) fn cpuid(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    let r = core::arch::x86_64::__cpuid_count(leaf, subleaf);
    (r.eax, r.ebx, r.ecx, r.edx)
}

/// Number of low APIC-id bits that select the SMT thread within a core
/// (CPUID leaf 0xB), or 0 if the CPU does not report SMT.
pub(crate) fn smt_shift() -> u32 {
    let (max_leaf, ..) = cpuid(0, 0);
    if max_leaf < 0xB {
        return 0;
    }
    let (eax, ebx, ecx, _) = cpuid(0xB, 0);
    // Level type 1 is SMT; EBX = 0 means the leaf is not implemented.
    if ebx & 0xFFFF == 0 || (ecx >> 8) & 0xFF != 1 {
        return 0;
    }
    eax & 0x1F
}
