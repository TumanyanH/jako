// SPDX-License-Identifier: GPL-2.0-only
//! ACPI tables and the I/O APIC (U2).
//!
//! Tables are copied out of physical memory through a one-page window in
//! the kernel's MMIO region, and parsed by the portable `jako-acpi`. The
//! MADT says where each I/O APIC is and how ISA interrupts are wired;
//! [`route_isa`] programs a redirection entry so an ISA interrupt (the PS/2
//! keyboard's IRQ 1, the mouse's IRQ 12) arrives as a device vector on CPU
//! 0.

use crate::mm::paging::{Flags, map_4k, unmap_4k};
use crate::sync::{IrqSpinLock, Once};
use alloc::vec;
use alloc::vec::Vec;
use jako_acpi::Madt;

/// The scratch page for reading physical memory (MMIO region, after the
/// LAPIC).
const WINDOW: u64 = 0xFFFF_FE00_0001_0000;
/// Where I/O APIC `i` is mapped.
const IOAPIC_VIRT: u64 = 0xFFFF_FE00_0000_1000;
/// I/O APICs mapped at most.
const MAX_IOAPICS: usize = 8;
/// Largest table read (DSDTs of real machines reach a few hundred KiB).
const MAX_TABLE: usize = 4 << 20;
const PAGE: u64 = 4096;

static WINDOW_LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
static MADT: Once<Option<Madt>> = Once::new();
/// Physical address of each mapped I/O APIC, by slot.
static MAPPED: IrqSpinLock<[u64; MAX_IOAPICS]> = IrqSpinLock::new([0; MAX_IOAPICS]);

/// Copy `out.len()` bytes of physical memory from `phys`. False if a page
/// could not be mapped.
pub fn read_phys(phys: u64, out: &mut [u8]) -> bool {
    let _g = WINDOW_LOCK.lock();
    let mut done = 0usize;
    while done < out.len() {
        let at = phys + done as u64;
        let page = at & !(PAGE - 1);
        let off = (at - page) as usize;
        let n = (PAGE as usize - off).min(out.len() - done);
        if map_4k(WINDOW, page, Flags::KERNEL_MMIO).is_err() {
            return false;
        }
        if let Some(dst) = out.get_mut(done..done + n) {
            for (i, b) in dst.iter_mut().enumerate() {
                // SAFETY: WINDOW maps one page and `off + i < PAGE`; the
                // read is volatile because the page may be device memory.
                *b = unsafe { core::ptr::read_volatile((WINDOW as usize + off + i) as *const u8) };
            }
        }
        let _ = unmap_4k(WINDOW);
        done += n;
    }
    true
}

/// Write `data` to physical memory at `phys` (a device register the
/// firmware named). False if a page could not be mapped.
pub fn write_phys(phys: u64, data: &mut [u8]) -> bool {
    let _g = WINDOW_LOCK.lock();
    for (i, b) in data.iter().enumerate() {
        let at = phys + i as u64;
        let page = at & !(PAGE - 1);
        if map_4k(WINDOW, page, Flags::KERNEL_MMIO).is_err() {
            return false;
        }
        // SAFETY: WINDOW maps the page holding `at`; the write is volatile
        // because it is device memory.
        unsafe { core::ptr::write_volatile((WINDOW + (at - page)) as *mut u8, *b) };
        let _ = unmap_4k(WINDOW);
    }
    true
}

/// A whole table at `phys`, if its header and checksum are valid.
fn read_table(phys: u64) -> Option<Vec<u8>> {
    let mut h = [0u8; jako_acpi::HEADER];
    if !read_phys(phys, &mut h) {
        return None;
    }
    let len = jako_acpi::header(&h)?.length as usize;
    if !(jako_acpi::HEADER..=MAX_TABLE).contains(&len) {
        return None;
    }
    let mut t = vec![0u8; len];
    if !read_phys(phys, &mut t) {
        return None;
    }
    jako_acpi::table(&t)?;
    Some(t)
}

/// The table at physical address `phys` (the DSDT, which the FADT
/// points at and the root table does not list).
pub fn table_at(phys: u64) -> Option<Vec<u8>> {
    read_table(phys)
}

/// Every table with `signature` (there can be many SSDTs).
pub fn find_all(signature: &[u8; 4]) -> Vec<Vec<u8>> {
    let Some((root, xsdt)) = root() else {
        return Vec::new();
    };
    jako_acpi::root_entries(&root, xsdt)
        .into_iter()
        .filter_map(|p| {
            let t = read_table(p)?;
            (t.get(..4)? == signature).then_some(t)
        })
        .collect()
}

fn root() -> Option<(Vec<u8>, bool)> {
    let rsdp_phys = crate::boot::rsdp()?;
    let mut r = [0u8; 36];
    if !read_phys(rsdp_phys, &mut r) {
        return None;
    }
    let rsdp = jako_acpi::rsdp(&r)?;
    if rsdp.xsdt != 0 {
        Some((read_table(rsdp.xsdt)?, true))
    } else {
        Some((read_table(u64::from(rsdp.rsdt))?, false))
    }
}

/// The FADT, read once.
pub fn fadt() -> Option<&'static jako_acpi::Fadt> {
    static FADT: Once<Option<jako_acpi::Fadt>> = Once::new();
    if FADT.get().is_none() {
        FADT.set(find(b"FACP").and_then(|t| jako_acpi::fadt(&t)));
    }
    FADT.get()?.as_ref()
}

/// The table with `signature`, found through the RSDP.
pub fn find(signature: &[u8; 4]) -> Option<Vec<u8>> {
    let rsdp_phys = crate::boot::rsdp()?;
    let mut r = [0u8; 36];
    if !read_phys(rsdp_phys, &mut r) {
        return None;
    }
    let rsdp = jako_acpi::rsdp(&r)?;
    let (root, xsdt) = if rsdp.xsdt != 0 {
        (read_table(rsdp.xsdt)?, true)
    } else {
        (read_table(u64::from(rsdp.rsdt))?, false)
    };
    jako_acpi::root_entries(&root, xsdt)
        .into_iter()
        .find_map(|p| {
            let t = read_table(p)?;
            (t.get(..4)? == signature).then_some(t)
        })
}

/// The MADT, read once.
pub fn madt() -> Option<&'static Madt> {
    if MADT.get().is_none() {
        let m = find(b"APIC").and_then(|t| jako_acpi::madt(&t));
        MADT.set(m);
    }
    MADT.get()?.as_ref()
}

fn ioapic_regs(phys: u64) -> Option<u64> {
    let mut m = MAPPED.lock();
    if let Some(i) = m.iter().position(|&p| p == phys) {
        return Some(IOAPIC_VIRT + i as u64 * PAGE);
    }
    let i = m.iter().position(|&p| p == 0)?;
    let virt = IOAPIC_VIRT + i as u64 * PAGE;
    map_4k(virt, phys & !(PAGE - 1), Flags::KERNEL_MMIO).ok()?;
    *m.get_mut(i)? = phys;
    Some(virt + (phys & (PAGE - 1)))
}

fn ioapic_write(base: u64, reg: u32, value: u32) {
    // SAFETY: `base` maps an I/O APIC's register page; IOREGSEL is the
    // 32-bit register at +0, and selecting a register has no other effect.
    unsafe { core::ptr::write_volatile(base as *mut u32, reg) };
    // SAFETY: IOWIN is the 32-bit register at +0x10 of the same page; the
    // write goes to the register just selected.
    unsafe { core::ptr::write_volatile((base + 0x10) as *mut u32, value) };
}

/// Why an interrupt could not be routed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteError {
    /// No MADT (no ACPI, or a broken table).
    NoMadt,
    /// No I/O APIC handles the interrupt.
    NoIoApic,
}

/// Deliver ISA interrupt `irq` as `vector` to CPU 0, with the polarity and
/// trigger mode the MADT gives it.
pub fn route_isa(irq: u8, vector: u8) -> Result<(), RouteError> {
    let m = madt().ok_or(RouteError::NoMadt)?;
    let (gsi, active_low, level) = m.isa(irq);
    let (io, pin) = m.ioapic_for(gsi).ok_or(RouteError::NoIoApic)?;
    let base = ioapic_regs(u64::from(io.address)).ok_or(RouteError::NoIoApic)?;
    let dest = crate::percpu::of(0).map_or(0, |c| {
        c.lapic_id.load(core::sync::atomic::Ordering::Relaxed)
    });
    let low = u32::from(vector) | (u32::from(active_low) << 13) | (u32::from(level) << 15);
    ioapic_write(base, 0x11 + 2 * pin, dest << 24);
    ioapic_write(base, 0x10 + 2 * pin, low);
    Ok(())
}
