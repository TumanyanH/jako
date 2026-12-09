// SPDX-License-Identifier: GPL-2.0-only
//! x86_64 4-level page tables.
//!
//! The kernel half (PML4 slots 256..512) is shared by every address space.
//! At boot, all 256 kernel-half PML4 slots are populated with (possibly
//! empty) level-3 tables. A new address space copies those entries once, and
//! later kernel mappings show up in every space automatically.
//!
//! All page-table modification goes through one global lock, which is
//! correct on SMP but coarse. Every change that removes or restricts a
//! translation is followed by a TLB shootdown (`smp::flush_*`).

use super::{alloc_zeroed_frame, free_frames, phys_to_virt};
use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};
use jako_mm::PAGE_SIZE;

/// Page-table entry flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flags(pub(crate) u64);

impl Flags {
    pub const PRESENT: Self = Self(1 << 0);
    pub const WRITABLE: Self = Self(1 << 1);
    pub const USER: Self = Self(1 << 2);
    pub const WRITE_THROUGH: Self = Self(1 << 3);
    pub const NO_CACHE: Self = Self(1 << 4);
    pub(crate) const HUGE: Self = Self(1 << 7);
    pub const GLOBAL: Self = Self(1 << 8);
    /// Software bit: the page is shared copy-on-write (and mapped read-only).
    pub(crate) const COW: Self = Self(1 << 9);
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

    /// `self` with the bits of `other` cleared.
    pub(crate) const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

pub(crate) const ADDR_MASK: u64 = 0x000F_FFFF_FFFF_F000;
const EFER_NXE: u64 = 1 << 11;
/// First address of the kernel half.
pub(crate) const KERNEL_HALF: u64 = 0xFFFF_8000_0000_0000;
/// One past the last user-space address.
pub const USER_END: u64 = 0x0000_8000_0000_0000;

/// Errors from mapping operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapError {
    /// The virtual page is already mapped.
    AlreadyMapped,
    /// The virtual page is not mapped.
    NotMapped,
    /// A 2 MiB / 1 GiB page covers this address; 4 KiB operations can't split it.
    HugePage,
    /// No free frame for a page or an intermediate table.
    OutOfFrames,
    /// The address is not 4 KiB aligned, not canonical, or in the wrong half.
    BadAddress,
    /// The page exists but the requested access is not permitted (user check).
    Denied,
}

/// Serializes all page-table modifications.
pub(crate) static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());
/// Physical address of the kernel's own PML4 (the one Limine built).
static KERNEL_ROOT: AtomicU64 = AtomicU64::new(0);
/// Page-table frames allocated for kernel-half mappings. They are shared
/// by every space and never freed.
static KERNEL_TABLE_FRAMES: AtomicU64 = AtomicU64::new(0);

/// Frames used by kernel-half page tables allocated since boot (they are
/// kept for good, so frame-accounting tests subtract them).
pub fn kernel_table_frames() -> u64 {
    KERNEL_TABLE_FRAMES.load(Ordering::Relaxed)
}

/// Enable no-execute support (EFER.NXE) and remember the kernel root.
pub(crate) fn init() {
    let efer = crate::cpu::read_msr(crate::cpu::Msr::Efer);
    if efer & EFER_NXE == 0 {
        // SAFETY: setting NXE only makes the NX bit meaningful. Limine's
        // tables never set it unless NXE is supported.
        unsafe { crate::cpu::write_msr(crate::cpu::Msr::Efer, efer | EFER_NXE) };
    }
    KERNEL_ROOT.store(crate::cpu::read_cr3() & ADDR_MASK, Ordering::Relaxed);
    crate::smp::publish_root(kernel_root());
}

/// Enable NXE on the calling AP and switch it to the kernel page tables.
pub(crate) fn init_cpu() {
    let efer = crate::cpu::read_msr(crate::cpu::Msr::Efer);
    if efer & EFER_NXE == 0 {
        // SAFETY: as in `init`: setting NXE only makes the NX bit meaningful.
        unsafe { crate::cpu::write_msr(crate::cpu::Msr::Efer, efer | EFER_NXE) };
    }
    crate::smp::publish_root(kernel_root());
    // SAFETY: the kernel root maps the whole kernel half, including this
    // code and the AP's stack (Limine maps it in the HHDM / kernel image).
    unsafe { crate::cpu::write_cr3(kernel_root()) };
}

/// Physical address of the kernel PML4.
pub(crate) fn kernel_root() -> u64 {
    KERNEL_ROOT.load(Ordering::Relaxed)
}

/// Give every kernel-half PML4 slot a level-3 table so the slots can be
/// shared by copying. Needs the frame allocator.
pub(crate) fn prepopulate_kernel_half() -> Result<(), MapError> {
    let _guard = LOCK.lock();
    let root = kernel_root();
    for index in 256..512 {
        let e = entry(root, index);
        // SAFETY: `root` is the live kernel PML4, mapped by the HHDM;
        // `index < 512`; `LOCK` is held.
        if unsafe { e.read_volatile() } & Flags::PRESENT.0 == 0 {
            let table = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
            // SAFETY: as above; installs a freshly zeroed table.
            unsafe { e.write_volatile(table | Flags::PRESENT.with(Flags::WRITABLE).0) };
        }
    }
    Ok(())
}

pub(crate) fn is_canonical(virt: u64) -> bool {
    let upper = virt >> 47;
    upper == 0 || upper == 0x1_FFFF
}

pub(crate) fn indices(virt: u64) -> [usize; 4] {
    [39, 30, 21, 12].map(|shift| ((virt >> shift) & 0x1FF) as usize)
}

/// Pointer to entry `index` of the table at physical address `table`.
pub(crate) fn entry(table: u64, index: usize) -> *mut u64 {
    (phys_to_virt(table) as *mut u64).wrapping_add(index)
}

/// Read a page-table entry.
///
/// Callers must hold [`LOCK`] and pass a pointer from [`entry`] or [`walk_in`].
pub(crate) fn read(e: *mut u64) -> u64 {
    // SAFETY: by contract `e` points into a live page table mapped by the
    // HHDM (frames come from the allocator), and `LOCK` serializes access.
    unsafe { e.read_volatile() }
}

/// Write a page-table entry. Same contract as [`read`]. Callers must also
/// flush the TLB for any translation the write changes.
pub(crate) fn write(e: *mut u64, value: u64) {
    // SAFETY: as in `read`.
    unsafe { e.write_volatile(value) }
}

/// Walk from `root` to the level-1 entry for `virt`. If `create` is set,
/// missing tables are allocated, with the USER bit when `user` is set.
pub(crate) fn walk_in(
    root: u64,
    virt: u64,
    create: bool,
    user: bool,
) -> Result<*mut u64, MapError> {
    let [l4, l3, l2, l1] = indices(virt);
    let mut table = root;
    for index in [l4, l3, l2] {
        let e = entry(table, index);
        let value = read(e);
        if value & Flags::PRESENT.0 == 0 {
            if !create {
                return Err(MapError::NotMapped);
            }
            let new = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
            if virt >= KERNEL_HALF {
                KERNEL_TABLE_FRAMES.fetch_add(1, Ordering::Relaxed);
            }
            // Intermediate entries are permissive; leaf entries restrict access.
            let mut flags = Flags::PRESENT.with(Flags::WRITABLE);
            if user {
                flags = flags.with(Flags::USER);
            }
            write(e, new | flags.0);
            table = new;
        } else if Flags(value).contains(Flags::HUGE) {
            return Err(MapError::HugePage);
        } else {
            table = value & ADDR_MASK;
        }
    }
    Ok(entry(table, l1))
}

fn check_kernel_page(virt: u64) -> Result<(), MapError> {
    if !virt.is_multiple_of(PAGE_SIZE) || virt < KERNEL_HALF {
        return Err(MapError::BadAddress);
    }
    Ok(())
}

/// Map the kernel page at `virt` to the frame at `phys` (visible in every
/// address space).
pub fn map_4k(virt: u64, phys: u64, flags: Flags) -> Result<(), MapError> {
    check_kernel_page(virt)?;
    if !phys.is_multiple_of(PAGE_SIZE) {
        return Err(MapError::BadAddress);
    }
    let _guard = LOCK.lock();
    let e = walk_in(kernel_root(), virt, true, false)?;
    if read(e) & Flags::PRESENT.0 != 0 {
        return Err(MapError::AlreadyMapped);
    }
    write(e, phys | flags.with(Flags::PRESENT).without(Flags::USER).0);
    crate::cpu::invlpg(virt);
    Ok(())
}

/// Unmap the kernel page at `virt` and return the frame it mapped.
pub fn unmap_4k(virt: u64) -> Result<u64, MapError> {
    check_kernel_page(virt)?;
    let _guard = LOCK.lock();
    let e = walk_in(kernel_root(), virt, false, false)?;
    let old = read(e);
    if old & Flags::PRESENT.0 == 0 {
        return Err(MapError::NotMapped);
    }
    write(e, 0);
    crate::smp::flush_kernel_page(virt);
    Ok(old & ADDR_MASK)
}

/// Unmap a kernel page and free its frame.
pub(crate) fn unmap_and_free(virt: u64) -> Result<(), MapError> {
    let phys = unmap_4k(virt)?;
    free_frames(phys, 1).map_err(|_| MapError::NotMapped)
}

/// Translate a virtual address through the current page tables.
pub fn translate(virt: u64) -> Option<u64> {
    let _guard = LOCK.lock();
    translate_in(crate::cpu::read_cr3() & ADDR_MASK, virt)
}

/// Translate through the tables at `root`. Callers hold [`LOCK`].
pub(crate) fn translate_in(root: u64, virt: u64) -> Option<u64> {
    if !is_canonical(virt) {
        return None;
    }
    let [l4, l3, l2, l1] = indices(virt);
    let mut table = root;
    for (level, index) in [l4, l3, l2, l1].into_iter().enumerate() {
        let value = read(entry(table, index));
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
