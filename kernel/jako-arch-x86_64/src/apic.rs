// SPDX-License-Identifier: GPL-2.0-only
//! Local APIC: xAPIC (memory-mapped) or x2APIC (MSRs, M13a).
//!
//! The boot loader is asked to turn x2APIC on where the CPU has it
//! (Limine's MP flag); every CPU then runs in the mode `IA32_APIC_BASE`
//! says. In x2APIC mode a register at offset `o` is MSR `0x800 + o / 16`,
//! the ICR is one 64-bit MSR with the full 32-bit destination, and the
//! APIC id register holds the whole x2APIC id.

use crate::cpu::{Msr, read_msr};
use crate::mm::paging::{Flags, MapError, map_4k};
use crate::trap::SPURIOUS_VECTOR;
use core::sync::atomic::{AtomicBool, Ordering};

/// Fixed virtual address of the LAPIC registers (PML4 slot 508, the MMIO region).
const LAPIC_VIRT: u64 = 0xFFFF_FE00_0000_0000;
const APIC_BASE_ENABLE: u64 = 1 << 11;
const APIC_BASE_X2: u64 = 1 << 10;

pub(crate) const REG_EOI: u64 = 0x0B0;
const REG_SPURIOUS: u64 = 0x0F0;
const REG_TPR: u64 = 0x080;
const REG_ICR_LOW: u64 = 0x300;
const REG_ICR_HIGH: u64 = 0x310;
const ICR_DELIVERY_PENDING: u32 = 1 << 12;
pub(crate) const REG_LVT_TIMER: u64 = 0x320;
pub(crate) const REG_TIMER_INITIAL: u64 = 0x380;
pub(crate) const REG_TIMER_CURRENT: u64 = 0x390;
pub(crate) const REG_TIMER_DIVIDE: u64 = 0x3E0;

static READY: AtomicBool = AtomicBool::new(false);
/// The bootstrap CPU's APIC runs in x2APIC mode (all CPUs then do).
static X2: AtomicBool = AtomicBool::new(false);

/// Whether the APIC is in x2APIC mode.
pub fn x2apic() -> bool {
    X2.load(Ordering::Relaxed)
}

/// Map the LAPIC and enable the bootstrap CPU's with all interrupts accepted.
pub(crate) fn init() -> Result<(), MapError> {
    let base = enable_global();
    X2.store(base & APIC_BASE_X2 != 0, Ordering::Relaxed);
    if !x2apic() {
        map_4k(LAPIC_VIRT, base & 0x000F_FFFF_FFFF_F000, Flags::KERNEL_MMIO)?;
    }
    READY.store(true, Ordering::Release);
    enable_local();
    Ok(())
}

/// Enable the calling AP's LAPIC. Every LAPIC sits at the same physical
/// address, so the mapping made by [`init`] serves all CPUs.
pub(crate) fn init_cpu() {
    enable_global();
    enable_local();
}

fn enable_global() -> u64 {
    let base = read_msr(Msr::ApicBase);
    if base & APIC_BASE_ENABLE == 0 {
        // SAFETY: setting the global enable bit keeps the APIC at its current
        // physical base, which is where `LAPIC_VIRT` maps it.
        unsafe { crate::cpu::write_msr(Msr::ApicBase, base | APIC_BASE_ENABLE) };
    }
    base
}

fn enable_local() {
    write(REG_TPR, 0); // accept all priorities
    write(REG_SPURIOUS, 0x100 | u32::from(SPURIOUS_VECTOR)); // software enable
}

/// Send fixed-delivery interrupt `vector` to the CPU with APIC id `lapic_id`.
pub(crate) fn send_ipi(lapic_id: u32, vector: u8) {
    if x2apic() {
        // One write, no delivery-status bit to wait for.
        crate::cpu::write_x2apic(
            (REG_ICR_LOW >> 4) as u32,
            (u64::from(lapic_id) << 32) | u64::from(vector) | (1 << 14),
        );
        return;
    }
    crate::cpu::without_interrupts(|| {
        while read(REG_ICR_LOW) & ICR_DELIVERY_PENDING != 0 {
            core::hint::spin_loop();
        }
        write(REG_ICR_HIGH, lapic_id << 24);
        // Fixed delivery, physical destination, edge, assert.
        write(REG_ICR_LOW, u32::from(vector) | (1 << 14));
    });
}

fn reg(offset: u64) -> *mut u32 {
    (LAPIC_VIRT + offset) as *mut u32
}

/// This CPU's APIC id.
pub(crate) fn id() -> u32 {
    if x2apic() {
        crate::cpu::read_x2apic(0x02) as u32
    } else {
        read(0x20) >> 24
    }
}

pub(crate) fn read(offset: u64) -> u32 {
    if x2apic() {
        return crate::cpu::read_x2apic((offset >> 4) as u32) as u32;
    }
    // SAFETY: the LAPIC page is mapped uncached at LAPIC_VIRT (see `init`,
    // which runs before any caller) and `offset` is a register offset.
    unsafe { reg(offset).read_volatile() }
}

pub(crate) fn write(offset: u64, value: u32) {
    if x2apic() {
        crate::cpu::write_x2apic((offset >> 4) as u32, u64::from(value));
        return;
    }
    // SAFETY: as in `read`.
    unsafe { reg(offset).write_volatile(value) }
}

/// Signal end of interrupt. Does nothing before the APIC is set up.
pub(crate) fn end_of_interrupt() {
    if READY.load(Ordering::Acquire) {
        write(REG_EOI, 0);
    }
}
