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

/// Reset the machine (M12: booting a new generation): the PCI reset
/// control register (0xCF9, every chipset since the ICH era), then the
/// keyboard controller's reset line; halts if neither worked.
pub fn reset() -> ! {
    // SAFETY: 0xCF9 is the reset control register; writing 0x02 then
    // 0x06 requests a hard reset. 0x64 is the i8042 command port and
    // 0xFE pulses the CPU reset line. Both only reset the machine, which
    // is what the caller asked for.
    let cf9 = unsafe { crate::port::Port8::new(0xCF9) };
    cf9.write(0x02);
    cf9.write(0x06);
    // SAFETY: as above, the i8042 command port.
    let kbd = unsafe { crate::port::Port8::new(0x64) };
    kbd.write(0xFE);
    halt_forever()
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
    FsBase = 0xC000_0100,
    GsBase = 0xC000_0101,
    KernelGsBase = 0xC000_0102,
    /// `IA32_PRED_CMD` (write-only; only if CPUID reports IBPB).
    PredCmd = 0x49,
    /// `IA32_FLUSH_CMD` (write-only; only if CPUID reports L1D_FLUSH).
    FlushCmd = 0x10B,
}

pub(crate) fn read_msr(msr: Msr) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: the kernel reads only the architectural MSRs (never the
    // write-only command MSRs), which exist on all x86_64 CPUs, so `rdmsr`
    // cannot fault.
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

/// Read x2APIC register MSR `0x800 + reg` (M13a).
pub(crate) fn read_x2apic(reg: u32) -> u64 {
    let (lo, hi): (u32, u32);
    // SAFETY: only called in x2APIC mode (`IA32_APIC_BASE.EXTD` set), where
    // the MSRs 0x800-0x8FF are the APIC's registers; the APIC code reads
    // only registers that exist.
    unsafe {
        asm!("rdmsr", in("ecx") 0x800 + reg, out("eax") lo, out("edx") hi, options(nomem, nostack, preserves_flags))
    }
    (u64::from(hi) << 32) | u64::from(lo)
}

/// Write x2APIC register MSR `0x800 + reg` (M13a).
pub(crate) fn write_x2apic(reg: u32, value: u64) {
    // SAFETY: as in `read_x2apic`; APIC register writes (EOI, TPR, the
    // timer, ICR) change interrupt delivery only.
    unsafe {
        asm!("wrmsr", in("ecx") 0x800 + reg, in("eax") value as u32, in("edx") (value >> 32) as u32, options(nomem, nostack, preserves_flags))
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

/// Domain-switch barriers the CPU supports (ARCHITECTURE §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Barriers {
    /// Indirect branch prediction barrier (CPUID.(7,0):EDX[26], or on AMD
    /// CPUID.(0x80000008):EBX[12]).
    pub ibpb: bool,
    /// L1 data cache flush (CPUID.(7,0):EDX[28]; Intel only, since AMD
    /// is not affected by L1TF).
    pub l1d_flush: bool,
    /// `VERW` clears CPU buffers (MDS mitigation, CPUID.(7,0):EDX[10]).
    pub md_clear: bool,
}

/// Bit 0: known; bit 1: IBPB; bit 2: L1D flush; bit 3: MD_CLEAR.
static BARRIERS: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

/// Which barriers this CPU supports (CPUID, cached; all CPUs are assumed
/// to match the first one asked).
pub fn barrier_support() -> Barriers {
    use core::sync::atomic::Ordering;
    let mut bits = BARRIERS.load(Ordering::Relaxed);
    if bits & 1 == 0 {
        let (max_leaf, ..) = cpuid(0, 0);
        let edx7 = if max_leaf >= 7 { cpuid(7, 0).3 } else { 0 };
        // AMD reports IBPB in CPUID.(0x80000008):EBX[12] instead.
        let (max_ext, ..) = cpuid(0x8000_0000, 0);
        let ebx_ext = if max_ext >= 0x8000_0008 {
            cpuid(0x8000_0008, 0).1
        } else {
            0
        };
        let ibpb = edx7 & (1 << 26) != 0 || ebx_ext & (1 << 12) != 0;
        let l1d = edx7 & (1 << 28) != 0;
        let md_clear = edx7 & (1 << 10) != 0;
        bits = 1 | (u8::from(ibpb) << 1) | (u8::from(l1d) << 2) | (u8::from(md_clear) << 3);
        BARRIERS.store(bits, Ordering::Relaxed);
    }
    Barriers {
        ibpb: bits & 2 != 0,
        l1d_flush: bits & 4 != 0,
        md_clear: bits & 8 != 0,
    }
}

/// Issue the supported barriers before switching between trust domains,
/// so the next domain inherits no branch-predictor or L1D state from the
/// last. Returns what was issued.
pub fn domain_barrier() -> Barriers {
    let b = barrier_support();
    if b.ibpb {
        // SAFETY: CPUID reports IBPB, so IA32_PRED_CMD (Intel) / PRED_CMD
        // (AMD, same index) exists; writing bit 0 only flushes predictor
        // state.
        unsafe { write_msr(Msr::PredCmd, 1) }
    }
    if b.l1d_flush {
        // SAFETY: CPUID reports L1D_FLUSH, so IA32_FLUSH_CMD exists; writing
        // bit 0 only writes back and invalidates the L1 data cache.
        unsafe { write_msr(Msr::FlushCmd, 1) }
    }
    if b.md_clear {
        let selector: u16 = crate::gdt::KERNEL_DS;
        // SAFETY: `verw` with a memory operand only checks the selector's
        // writability and sets ZF; with MD_CLEAR microcode it also clears
        // the CPU's fill and store buffers. It touches no other state.
        unsafe { asm!("verw word ptr [{}]", in(reg) &selector, options(nostack, readonly)) }
    }
    b
}

/// A random number from the CPU's `rdrand`, if it has one and it
/// delivered (it may fail transiently; this retries a few times).
pub fn rdrand() -> Option<u64> {
    let (_, _, ecx, _) = cpuid(1, 0);
    if ecx & (1 << 30) == 0 {
        return None;
    }
    for _ in 0..10 {
        let value: u64;
        let ok: u8;
        // SAFETY: CPUID says `rdrand` exists. It writes only the output
        // register and CF (captured by `setc`).
        unsafe {
            core::arch::asm!("rdrand {v}", "setc {ok}", v = out(reg) value, ok = out(reg_byte) ok, options(nomem, nostack))
        };
        if ok != 0 {
            return Some(value);
        }
    }
    None
}

/// `AT_HWCAP` for Linux programs: CPUID leaf 1 EDX, as Linux reports it.
pub fn hwcap() -> u64 {
    u64::from(cpuid(1, 0).3)
}

/// The CPU's brand string (CPUID 0x8000_0002-4), trimmed (M13a).
pub fn brand() -> alloc::string::String {
    if cpuid(0x8000_0000, 0).0 < 0x8000_0004 {
        return alloc::string::String::from("unknown x86_64 CPU");
    }
    let mut b = alloc::vec::Vec::new();
    for leaf in 0x8000_0002..=0x8000_0004u32 {
        let (a, bx, c, d) = cpuid(leaf, 0);
        for r in [a, bx, c, d] {
            b.extend_from_slice(&r.to_le_bytes());
        }
    }
    let s = alloc::string::String::from_utf8_lossy(&b);
    alloc::string::String::from(s.trim_matches(|c: char| c == '\0' || c.is_whitespace()))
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

/// The hypervisor's 12-byte signature (CPUID leaf 0x4000_0000), if the
/// CPU reports one: `KVMKVMKVM\0\0\0` under KVM, `TCGTCGTCGTCG` under
/// QEMU's emulator.
pub fn hypervisor() -> Option<[u8; 12]> {
    let (_, _, ecx, _) = cpuid(1, 0);
    if ecx & (1 << 31) == 0 {
        return None;
    }
    let (_, b, c, d) = cpuid(0x4000_0000, 0);
    let mut sig = [0u8; 12];
    sig[..4].copy_from_slice(&b.to_le_bytes());
    sig[4..8].copy_from_slice(&c.to_le_bytes());
    sig[8..].copy_from_slice(&d.to_le_bytes());
    Some(sig)
}
