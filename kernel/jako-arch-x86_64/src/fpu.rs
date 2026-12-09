// SPDX-License-Identifier: GPL-2.0-only
//! User FPU/SSE state and the FS base (M9a, ADR-0034).
//!
//! The kernel is built soft-float and never touches x87, MMX or SSE
//! registers. User programs may (every Linux x86_64 program does), so each
//! user thread owns:
//! - a 512-byte `FXSAVE` area: x87, MMX, `XMM0..15` and `MXCSR`;
//! - its FS base, the thread pointer that `arch_prctl(ARCH_SET_FS)` sets.
//!
//! Both are switched eagerly in `task::switch_to`: saved when a user thread
//! leaves a CPU and loaded when one arrives. `XSAVE` is never enabled
//! (CR4.OSXSAVE stays clear), so AVX and wider state can't exist: the
//! `FXSAVE` area is the whole register file, and no state leaks between
//! threads through registers the kernel does not switch.

use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::task::MAX_THREADS;

/// Size of an `FXSAVE` area.
pub const FX_SIZE: usize = 512;
/// Offset of `MXCSR` in the area.
const MXCSR_AT: usize = 24;
/// Default x87 control word: all exceptions masked, 64-bit precision.
const DEFAULT_FCW: u16 = 0x037F;
/// Default `MXCSR`: all SIMD exceptions masked, round to nearest.
const DEFAULT_MXCSR: u32 = 0x1F80;

/// A thread's saved FPU/SSE registers, in `FXSAVE` layout.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FxState(pub [u8; FX_SIZE]);

impl core::fmt::Debug for FxState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "FxState {{ mxcsr: {:#x}, .. }}", self.mxcsr())
    }
}

impl Default for FxState {
    /// The state a new program starts with (as after `FNINIT` and with the
    /// default `MXCSR`).
    fn default() -> Self {
        let mut a = [0u8; FX_SIZE];
        a[..2].copy_from_slice(&DEFAULT_FCW.to_le_bytes());
        a[MXCSR_AT..MXCSR_AT + 4].copy_from_slice(&DEFAULT_MXCSR.to_le_bytes());
        Self(a)
    }
}

impl FxState {
    /// The `MXCSR` value.
    pub fn mxcsr(&self) -> u32 {
        let mut b = [0u8; 4];
        b.copy_from_slice(&self.0[MXCSR_AT..MXCSR_AT + 4]);
        u32::from_le_bytes(b)
    }

    /// Clear `MXCSR` bits the CPU doesn't support, so `FXRSTOR` can't fault.
    fn sanitized(mut self) -> Self {
        let mxcsr = self.mxcsr() & MXCSR_MASK.load(Ordering::Relaxed);
        self.0[MXCSR_AT..MXCSR_AT + 4].copy_from_slice(&mxcsr.to_le_bytes());
        self
    }
}

#[repr(C, align(16))]
struct Area([u8; FX_SIZE]);

/// One thread slot's area.
struct Slot(UnsafeCell<Area>);

// SAFETY: a slot is only accessed for its own thread, and only by whoever
// owns that thread's state at the time:
// - the CPU that holds the thread's `ON_CPU` claim (in `switch_to`), or
// - a caller holding the thread-table lock while the thread is off every
//   CPU and can't be switched to (a new slot in `install`, or a parked
//   thread in `user_regs` while the machine is frozen).
// These never overlap, so no two CPUs touch one slot at once.
unsafe impl Sync for Slot {}

static AREAS: [Slot; MAX_THREADS] =
    [const { Slot(UnsafeCell::new(Area([0; FX_SIZE]))) }; MAX_THREADS];
static FS_BASE: [AtomicU64; MAX_THREADS] = [const { AtomicU64::new(0) }; MAX_THREADS];
/// `MXCSR` bits this CPU supports (from `FXSAVE`'s `MXCSR_MASK`).
static MXCSR_MASK: AtomicU32 = AtomicU32::new(0xFFBF);

/// Enable SSE for user code on the calling CPU: CR0.EM = 0, CR0.MP = 1,
/// CR0.TS = 0, CR4.OSFXSR = 1, CR4.OSXMMEXCPT = 1.
pub(crate) fn init_cpu() {
    let mut cr0: u64;
    let mut cr4: u64;
    // SAFETY: reading control registers has no side effects.
    unsafe { asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack, preserves_flags)) };
    // SAFETY: as above.
    unsafe { asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags)) };
    cr0 = (cr0 & !(1 << 2) & !(1 << 3)) | (1 << 1);
    cr4 |= (1 << 9) | (1 << 10);
    // SAFETY: these bits only make SSE instructions legal and route SIMD
    // exceptions to #XM. The kernel itself is soft-float, so nothing it
    // runs changes behaviour.
    unsafe { asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack, preserves_flags)) };
    // SAFETY: as above.
    unsafe { asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack, preserves_flags)) };
    // Learn which MXCSR bits are writable (bit 6, DAZ, is missing on some CPUs).
    let mut probe = Area([0; FX_SIZE]);
    // SAFETY: `probe` is a 16-byte-aligned 512-byte buffer on our stack,
    // and CR4.OSFXSR is now set, so `fxsave` writes exactly that buffer.
    unsafe { asm!("fxsave64 [{}]", in(reg) &raw mut probe, options(nostack, preserves_flags)) };
    let mut m = [0u8; 4];
    m.copy_from_slice(&probe.0[28..32]);
    let mask = u32::from_le_bytes(m);
    MXCSR_MASK.store(if mask == 0 { 0xFFBF } else { mask }, Ordering::Relaxed);
}

/// Save the calling CPU's FPU/SSE registers into thread `index`'s area.
///
/// The caller owns the slot (see `Slot`).
pub(crate) fn save(index: usize) {
    if let Some(slot) = AREAS.get(index) {
        // SAFETY: the area is 16-byte aligned and 512 bytes; the caller owns
        // the slot, so nothing else accesses it during the write.
        unsafe { asm!("fxsave64 [{}]", in(reg) slot.0.get(), options(nostack, preserves_flags)) };
    }
}

/// Load thread `index`'s FPU/SSE registers and FS base onto the calling CPU.
///
/// The caller owns the slot (see `Slot`).
pub(crate) fn load(index: usize) {
    if let Some(slot) = AREAS.get(index) {
        // SAFETY: the area holds a valid FXSAVE image: written by `fxsave`
        // or by `set` from a sanitized state (no reserved MXCSR bits), so
        // `fxrstor` can't fault. The caller owns the slot.
        unsafe {
            asm!("fxrstor64 [{}]", in(reg) slot.0.get(), options(nostack, readonly, preserves_flags))
        };
    }
    if let Some(fs) = FS_BASE.get(index) {
        // SAFETY: FS_BASE only holds canonical user addresses (checked by
        // `set_fs_base` and `set`), so `wrmsr` can't fault; the kernel never
        // uses FS.
        unsafe { crate::cpu::write_msr(crate::cpu::Msr::FsBase, fs.load(Ordering::Relaxed)) };
    }
}

/// Thread `index`'s saved state. The caller owns the slot.
pub(crate) fn get(index: usize) -> (FxState, u64) {
    let fx = AREAS.get(index).map_or_else(FxState::default, |slot| {
        // SAFETY: the caller owns the slot, so nothing writes it meanwhile.
        FxState(unsafe { (*slot.0.get()).0 })
    });
    let fs = FS_BASE.get(index).map_or(0, |f| f.load(Ordering::Relaxed));
    (fx, fs)
}

/// Set thread `index`'s saved state. The caller owns the slot.
pub(crate) fn set(index: usize, fx: &FxState, fs_base: u64) {
    if let Some(slot) = AREAS.get(index) {
        // SAFETY: the caller owns the slot, so nothing reads or writes it
        // meanwhile.
        unsafe { (*slot.0.get()).0 = fx.sanitized().0 };
    }
    if let Some(f) = FS_BASE.get(index) {
        f.store(
            if is_user_canonical(fs_base) {
                fs_base
            } else {
                0
            },
            Ordering::Relaxed,
        );
    }
}

fn is_user_canonical(addr: u64) -> bool {
    addr < crate::mm::paging::USER_END
}

/// `addr` is not a canonical user address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotUserAddress;

/// Set the calling user thread's FS base (`arch_prctl(ARCH_SET_FS)`).
/// Fails if `addr` is not a user address.
pub fn set_fs_base(addr: u64) -> Result<(), NotUserAddress> {
    if !is_user_canonical(addr) {
        return Err(NotUserAddress);
    }
    let index = crate::task::current().0 as usize;
    crate::cpu::without_interrupts(|| {
        if let Some(f) = FS_BASE.get(index) {
            f.store(addr, Ordering::Relaxed);
        }
        // SAFETY: `addr` is canonical (checked), and the kernel never uses FS.
        unsafe { crate::cpu::write_msr(crate::cpu::Msr::FsBase, addr) };
    });
    Ok(())
}

/// The calling thread's FS base.
pub fn fs_base() -> u64 {
    let index = crate::task::current().0 as usize;
    FS_BASE.get(index).map_or(0, |f| f.load(Ordering::Relaxed))
}
