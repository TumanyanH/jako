// SPDX-License-Identifier: GPL-2.0-only
//! Local APIC (xAPIC, memory-mapped).

use crate::cpu::{Msr, read_msr};
use crate::mm::paging::{Flags, MapError, map_4k};
use crate::trap::SPURIOUS_VECTOR;
use core::sync::atomic::{AtomicBool, Ordering};

/// Fixed virtual address of the LAPIC registers (PML4 slot 508, the MMIO region).
const LAPIC_VIRT: u64 = 0xFFFF_FE00_0000_0000;
const APIC_BASE_ENABLE: u64 = 1 << 11;

pub(crate) const REG_EOI: u64 = 0x0B0;
const REG_SPURIOUS: u64 = 0x0F0;
const REG_TPR: u64 = 0x080;
pub(crate) const REG_LVT_TIMER: u64 = 0x320;
pub(crate) const REG_TIMER_INITIAL: u64 = 0x380;
pub(crate) const REG_TIMER_CURRENT: u64 = 0x390;
pub(crate) const REG_TIMER_DIVIDE: u64 = 0x3E0;

static READY: AtomicBool = AtomicBool::new(false);

/// Map the LAPIC and enable it with all interrupts accepted.
pub(crate) fn init() -> Result<(), MapError> {
    let base = read_msr(Msr::ApicBase);
    if base & APIC_BASE_ENABLE == 0 {
        // SAFETY: setting the global enable bit keeps the APIC at its current
        // physical base; nothing is mapped at it yet.
        unsafe { crate::cpu::write_msr(Msr::ApicBase, base | APIC_BASE_ENABLE) };
    }
    map_4k(LAPIC_VIRT, base & 0x000F_FFFF_FFFF_F000, Flags::KERNEL_MMIO)?;
    READY.store(true, Ordering::Release);
    write(REG_TPR, 0); // accept all priorities
    write(REG_SPURIOUS, 0x100 | u32::from(SPURIOUS_VECTOR)); // software enable
    Ok(())
}

fn reg(offset: u64) -> *mut u32 {
    (LAPIC_VIRT + offset) as *mut u32
}

pub(crate) fn read(offset: u64) -> u32 {
    // SAFETY: the LAPIC page is mapped uncached at LAPIC_VIRT (see `init`,
    // which runs before any caller) and `offset` is a register offset.
    unsafe { reg(offset).read_volatile() }
}

pub(crate) fn write(offset: u64, value: u32) {
    // SAFETY: as in `read`.
    unsafe { reg(offset).write_volatile(value) }
}

/// Signal end of interrupt. Does nothing before the APIC is set up.
pub(crate) fn end_of_interrupt() {
    if READY.load(Ordering::Acquire) {
        write(REG_EOI, 0);
    }
}
