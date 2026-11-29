// SPDX-License-Identifier: GPL-2.0-only
//! x86_64 4-level page tables.
//!
//! M1 extends the tables Limine built (kernel image + HHDM) in place. Separate
//! per-process address spaces and COW arrive in M2.

use super::{alloc_zeroed_frame, phys_to_virt};
use crate::sync::IrqSpinLock;
use jako_mm::PAGE_SIZE;

/// Page-table entry flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags(u64);

impl Flags {
    pub const PRESENT: Self = Self(1 << 0);
    pub const WRITABLE: Self = Self(1 << 1);
    pub const USER: Self = Self(1 << 2);
    pub const WRITE_THROUGH: Self = Self(1 << 3);
    pub const NO_CACHE: Self = Self(1 << 4);
    const HUGE: Self = Self(1 << 7);
    pub const GLOBAL: Self = Self(1 << 8);
    pub const NO_EXECUTE: Self = Self(1 << 63);

    /// Kernel read/write data, never executable.
    pub const KERNEL_DATA: Self = Self(Self::PRESENT.0 | Self::WRITABLE.0 | Self::NO_EXECUTE.0);
    /// Uncached device registers (MMIO).
    pub const KERNEL_MMIO: Self =
        Self(Self::KERNEL_DATA.0 | Self::NO_CACHE.0 | Self::WRITE_THROUGH.0);

    /// Union of two flag sets.
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const EFER_NXE: u64 = 1 << 11;

/// Errors from mapping operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// The virtual page is already mapped.
    AlreadyMapped,
    /// The virtual page is not mapped.
    NotMapped,
    /// A 2 MiB / 1 GiB page covers this address; 4 KiB operations can't split it.
    HugePage,
    /// No free frame for an intermediate table.
    OutOfFrames,
    /// The address is not 4 KiB aligned or not canonical.
    BadAddress,
}

/// Serializes all page-table modifications.
static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

/// Enable no-execute support (EFER.NXE), needed for [`Flags::NO_EXECUTE`].
pub(crate) fn init() {
    let efer = crate::cpu::read_msr(crate::cpu::Msr::Efer);
    if efer & EFER_NXE == 0 {
        // SAFETY: setting NXE only makes the NX bit meaningful. Limine's
        // tables never set it unless NXE is supported.
        unsafe { crate::cpu::write_msr(crate::cpu::Msr::Efer, efer | EFER_NXE) };
    }
}

fn is_canonical(virt: u64) -> bool {
    let upper = virt >> 47;
    upper == 0 || upper == 0x1_FFFF
}

fn indices(virt: u64) -> [usize; 4] {
    [39, 30, 21, 12].map(|shift| ((virt >> shift) & 0x1FF) as usize)
}

/// Pointer to entry `index` of the table at physical address `table`.
fn entry(table: u64, index: usize) -> *mut u64 {
    (phys_to_virt(table) as *mut u64).wrapping_add(index)
}

/// Walk to the level-1 entry for `virt`. Missing tables are created when `create` is set.
fn walk(virt: u64, create: bool) -> Result<*mut u64, MapError> {
    let [l4, l3, l2, l1] = indices(virt);
    let mut table = crate::cpu::read_cr3() & ADDR_MASK;
    for index in [l4, l3, l2] {
        let e = entry(table, index);
        // SAFETY: `table` is a live page table reached from CR3 and mapped by
        // the HHDM; `index < 512`. Callers hold `LOCK`, so no one else
        // modifies the tables concurrently.
        let value = unsafe { e.read_volatile() };
        if value & Flags::PRESENT.0 == 0 {
            if !create {
                return Err(MapError::NotMapped);
            }
            let new = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
            // Intermediate entries are permissive; leaf entries restrict access.
            let flags = Flags::PRESENT.with(Flags::WRITABLE).with(Flags::USER).0;
            // SAFETY: as above; installs a freshly zeroed table.
            unsafe { e.write_volatile(new | flags) };
            table = new;
        } else if Flags(value).contains(Flags::HUGE) {
            return Err(MapError::HugePage);
        } else {
            table = value & ADDR_MASK;
        }
    }
    Ok(entry(table, l1))
}

/// Map the 4 KiB page at `virt` to the frame at `phys`.
pub fn map_4k(virt: u64, phys: u64, flags: Flags) -> Result<(), MapError> {
    if !virt.is_multiple_of(PAGE_SIZE) || !phys.is_multiple_of(PAGE_SIZE) || !is_canonical(virt) {
        return Err(MapError::BadAddress);
    }
    let _guard = LOCK.lock();
    let e = walk(virt, true)?;
    // SAFETY: `e` points at a level-1 entry (see `walk`); `LOCK` is held.
    let old = unsafe { e.read_volatile() };
    if old & Flags::PRESENT.0 != 0 {
        return Err(MapError::AlreadyMapped);
    }
    // SAFETY: as above. The new mapping covers a page that was unmapped, so
    // no existing reference is invalidated.
    unsafe { e.write_volatile(phys | flags.with(Flags::PRESENT).0) };
    crate::cpu::invlpg(virt);
    Ok(())
}

/// Translate a virtual address through the current page tables.
pub fn translate(virt: u64) -> Option<u64> {
    if !is_canonical(virt) {
        return None;
    }
    let _guard = LOCK.lock();
    let [l4, l3, l2, l1] = indices(virt);
    let mut table = crate::cpu::read_cr3() & ADDR_MASK;
    for (level, index) in [l4, l3, l2, l1].into_iter().enumerate() {
        // SAFETY: as in `walk`.
        let value = unsafe { entry(table, index).read_volatile() };
        if value & Flags::PRESENT.0 == 0 {
            return None;
        }
        let page_shift = match level {
            1 if Flags(value).contains(Flags::HUGE) => 30,
            2 if Flags(value).contains(Flags::HUGE) => 21,
            3 => 12,
            _ => {
                table = value & ADDR_MASK;
                continue;
            }
        };
        let offset = virt & ((1 << page_shift) - 1);
        return Some((value & ADDR_MASK & !((1 << page_shift) - 1)) + offset);
    }
    None
}
