// SPDX-License-Identifier: GPL-2.0-only
//! User address spaces with copy-on-write snapshots.
//!
//! An [`AddressSpace`] owns the user half (PML4 slots 0..256) of its own
//! page tables and shares the kernel half with every other space.
//!
//! [`AddressSpace::snapshot`] shares all user frames copy-on-write. Writable
//! pages become read-only with the software COW bit set, and every frame's
//! refcount goes up. The first write in either space breaks the sharing:
//! - if the frame is still shared, the writer gets a private copy;
//! - if it is the last reference, the page simply becomes writable again.

use super::paging::{
    ADDR_MASK, Flags, LOCK, MapError, USER_END, entry, kernel_root, read, translate_in, walk_in,
    write,
};
use super::{
    alloc_frames, alloc_zeroed_frame, free_frames, phys_to_virt, ref_dec, ref_inc, refcount,
};
use alloc::sync::Arc;
use jako_mm::PAGE_SIZE;

/// Access rights for a user page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserPerms {
    /// Writable from user mode.
    pub write: bool,
    /// Executable from user mode.
    pub exec: bool,
}

impl UserPerms {
    /// Read-only data.
    pub const READ: Self = Self {
        write: false,
        exec: false,
    };
    /// Read/write data.
    pub const READ_WRITE: Self = Self {
        write: true,
        exec: false,
    };
    /// Read-only code.
    pub const READ_EXEC: Self = Self {
        write: false,
        exec: true,
    };

    fn flags(self) -> Flags {
        let mut f = Flags::PRESENT.with(Flags::USER);
        if self.write {
            f = f.with(Flags::WRITABLE);
        }
        if !self.exec {
            f = f.with(Flags::NO_EXECUTE);
        }
        f
    }
}

/// How `copy_pages` may touch memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    KernelRead,
    KernelWrite,
    UserRead,
    UserWrite,
}

impl Access {
    fn is_user(self) -> bool {
        matches!(self, Access::UserRead | Access::UserWrite)
    }
    fn is_write(self) -> bool {
        matches!(self, Access::KernelWrite | Access::UserWrite)
    }
}

#[derive(Debug)]
struct Inner {
    /// Physical address of this space's PML4.
    root: u64,
}

/// A user address space. Cloning shares the same space (it is
/// reference-counted); [`AddressSpace::snapshot`] makes a COW copy.
#[derive(Debug, Clone)]
pub struct AddressSpace {
    inner: Arc<Inner>,
}

fn check_user_page(virt: u64) -> Result<(), MapError> {
    if !virt.is_multiple_of(PAGE_SIZE) || virt >= USER_END {
        return Err(MapError::BadAddress);
    }
    Ok(())
}

fn active_root() -> u64 {
    crate::cpu::read_cr3() & ADDR_MASK
}

/// Visit every present user leaf entry under `root`. The callback gets the
/// virtual address and a pointer to the level-1 entry. Callers hold `LOCK`.
fn for_each_user_leaf(
    root: u64,
    mut f: impl FnMut(u64, *mut u64) -> Result<(), MapError>,
) -> Result<(), MapError> {
    for i4 in 0..256 {
        let e4 = read(entry(root, i4));
        if e4 & Flags::PRESENT.0 == 0 {
            continue;
        }
        for i3 in 0..512 {
            let e3 = read(entry(e4 & ADDR_MASK, i3));
            if e3 & Flags::PRESENT.0 == 0 || Flags(e3).contains(Flags::HUGE) {
                continue;
            }
            for i2 in 0..512 {
                let e2 = read(entry(e3 & ADDR_MASK, i2));
                if e2 & Flags::PRESENT.0 == 0 || Flags(e2).contains(Flags::HUGE) {
                    continue;
                }
                for i1 in 0..512 {
                    let e1 = entry(e2 & ADDR_MASK, i1);
                    if read(e1) & Flags::PRESENT.0 != 0 {
                        let virt = ((i4 as u64) << 39)
                            | ((i3 as u64) << 30)
                            | ((i2 as u64) << 21)
                            | ((i1 as u64) << 12);
                        f(virt, e1)?;
                    }
                }
            }
        }
    }
    Ok(())
}

/// Make the page behind `e` (page `virt` of the space rooted at `root`)
/// privately writable if it is COW, and flush the old translation on every
/// CPU that has the space loaded. Callers hold `LOCK`.
fn break_cow(root: u64, e: *mut u64, virt: u64) -> Result<(), MapError> {
    let value = read(e);
    if !Flags(value).contains(Flags::COW) {
        return Ok(());
    }
    let phys = value & ADDR_MASK;
    let flags = Flags(value & !ADDR_MASK)
        .with(Flags::WRITABLE)
        .without(Flags::COW);
    if refcount(phys).unwrap_or(0) <= 1 {
        // Last reference: take ownership in place.
        write(e, phys | flags.0);
    } else {
        let copy = alloc_frames(1, 1).ok_or(MapError::OutOfFrames)?;
        // SAFETY: `copy` was just allocated and `phys` is a live user frame.
        // Both are distinct 4 KiB frames mapped by the HHDM, so the ranges
        // don't overlap.
        unsafe {
            core::ptr::copy_nonoverlapping(
                phys_to_virt(phys) as *const u8,
                phys_to_virt(copy) as *mut u8,
                PAGE_SIZE as usize,
            )
        };
        let _ = ref_inc(copy);
        write(e, copy | flags.0);
        let _ = ref_dec(phys); // was > 1, so it can't reach 0 here
    }
    crate::smp::flush_user_page(root, virt);
    Ok(())
}

/// Called by the page-fault handler for a user write to a present,
/// read-only page. Returns `true` if it was a COW page and the fault has
/// been resolved.
pub(crate) fn handle_cow_fault(addr: u64) -> bool {
    if addr >= USER_END {
        return false;
    }
    let page = addr & !(PAGE_SIZE - 1);
    let _guard = LOCK.lock();
    match walk_in(active_root(), page, false, true) {
        Ok(e) if Flags(read(e)).contains(Flags::COW) => break_cow(active_root(), e, page).is_ok(),
        _ => false,
    }
}

impl AddressSpace {
    /// An empty user space sharing the kernel half.
    pub fn new() -> Result<Self, MapError> {
        let root = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
        {
            let _guard = LOCK.lock();
            let kernel = kernel_root();
            for index in 256..512 {
                write(entry(root, index), read(entry(kernel, index)));
            }
        }
        Ok(Self {
            inner: Arc::new(Inner { root }),
        })
    }

    /// Physical address of the PML4 (for CR3).
    pub(crate) fn root(&self) -> u64 {
        self.inner.root
    }

    /// Whether this space is loaded in CR3 right now.
    pub fn is_active(&self) -> bool {
        active_root() == self.inner.root
    }

    /// Map a fresh zeroed frame at user address `virt`.
    pub fn map_zeroed(&self, virt: u64, perms: UserPerms) -> Result<(), MapError> {
        check_user_page(virt)?;
        let _guard = LOCK.lock();
        let e = walk_in(self.inner.root, virt, true, true)?;
        if read(e) & Flags::PRESENT.0 != 0 {
            return Err(MapError::AlreadyMapped);
        }
        let frame = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
        let _ = ref_inc(frame);
        write(e, frame | perms.flags().0);
        if self.is_active() {
            crate::cpu::invlpg(virt);
        }
        Ok(())
    }

    /// Copy `len` bytes at `virt` page by page under the page-table lock,
    /// enforcing `access`. `f(frame_ptr, done, n)` copies `n` bytes between
    /// the buffer at offset `done` and `frame_ptr`.
    fn copy_pages(
        &self,
        virt: u64,
        len: usize,
        access: Access,
        mut f: impl FnMut(*mut u8, usize, usize),
    ) -> Result<(), MapError> {
        let end = virt.checked_add(len as u64).ok_or(MapError::BadAddress)?;
        if end > USER_END {
            return Err(MapError::BadAddress);
        }
        let mut done = 0;
        while done < len {
            let addr = virt + done as u64;
            let page = addr & !(PAGE_SIZE - 1);
            let offset = (addr - page) as usize;
            let n = (PAGE_SIZE as usize - offset).min(len - done);
            let _guard = LOCK.lock();
            let e = walk_in(self.inner.root, page, false, true)?;
            let flags = Flags(read(e));
            if !flags.contains(Flags::PRESENT) {
                return Err(MapError::NotMapped);
            }
            if access.is_user() && !flags.contains(Flags::USER) {
                return Err(MapError::Denied);
            }
            if access == Access::UserWrite
                && !flags.contains(Flags::WRITABLE)
                && !flags.contains(Flags::COW)
            {
                return Err(MapError::Denied);
            }
            if access.is_write() {
                break_cow(self.inner.root, e, page)?;
            }
            let phys = read(e) & ADDR_MASK;
            f(
                (phys_to_virt(phys) as *mut u8).wrapping_add(offset),
                done,
                n,
            );
            done += n;
        }
        Ok(())
    }

    fn copy_in(&self, virt: u64, data: &[u8], access: Access) -> Result<(), MapError> {
        self.copy_pages(virt, data.len(), access, |dst, done, n| {
            if let Some(src) = data.get(done..done + n) {
                // SAFETY: `dst` points `offset` bytes into a frame mapped in
                // this space and made private by `break_cow`. It is reached
                // through the HHDM with `offset + n <= 4096`, while the
                // page-table lock is held, so the frame can't be freed or
                // remapped during the copy.
                unsafe { core::ptr::copy_nonoverlapping(src.as_ptr(), dst, n) };
            }
        })
    }

    fn copy_out(&self, virt: u64, buf: &mut [u8], access: Access) -> Result<(), MapError> {
        self.copy_pages(virt, buf.len(), access, |src, done, n| {
            if let Some(dst) = buf.get_mut(done..done + n) {
                // SAFETY: as in `copy_in`; reading a mapped user frame.
                unsafe { core::ptr::copy_nonoverlapping(src.cast_const(), dst.as_mut_ptr(), n) };
            }
        })
    }

    /// Kernel-side write into this space, regardless of user write
    /// permission (e.g. loading code). COW pages are copied first, so other
    /// spaces never see it.
    pub fn write_bytes(&self, virt: u64, data: &[u8]) -> Result<(), MapError> {
        self.copy_in(virt, data, Access::KernelWrite)
    }

    /// Kernel-side read from this space.
    pub fn read_bytes(&self, virt: u64, buf: &mut [u8]) -> Result<(), MapError> {
        self.copy_out(virt, buf, Access::KernelRead)
    }

    /// Copy from user memory *with the user's own permissions*: every page
    /// must be user-accessible. Use this for syscall arguments.
    pub fn copy_from_user(&self, virt: u64, buf: &mut [u8]) -> Result<(), MapError> {
        self.copy_out(virt, buf, Access::UserRead)
    }

    /// Copy into user memory with the user's own permissions: every page must
    /// be user-writable (or COW, which is then broken). Use this for syscall results.
    pub fn copy_to_user(&self, virt: u64, data: &[u8]) -> Result<(), MapError> {
        self.copy_in(virt, data, Access::UserWrite)
    }

    /// Map `pages` fresh zeroed pages starting at `virt`. If one fails, the
    /// pages mapped so far stay mapped (they are freed with the space).
    pub fn map_zeroed_range(
        &self,
        virt: u64,
        pages: u64,
        perms: UserPerms,
    ) -> Result<(), MapError> {
        for i in 0..pages {
            self.map_zeroed(virt + i * PAGE_SIZE, perms)?;
        }
        Ok(())
    }

    /// Physical frame behind user address `virt`.
    pub fn translate(&self, virt: u64) -> Option<u64> {
        let _guard = LOCK.lock();
        translate_in(self.inner.root, virt)
    }

    /// A copy-on-write snapshot of every user mapping.
    ///
    /// If this fails partway, both spaces stay valid. Pages already marked
    /// COW just become privately writable again on their next write.
    pub fn snapshot(&self) -> Result<AddressSpace, MapError> {
        let child = AddressSpace::new()?;
        {
            let _guard = LOCK.lock();
            let child_root = child.inner.root;
            for_each_user_leaf(self.inner.root, |virt, e| {
                let value = read(e);
                let shared = if Flags(value).contains(Flags::WRITABLE)
                    || Flags(value).contains(Flags::COW)
                {
                    Flags(value).without(Flags::WRITABLE).with(Flags::COW).0
                } else {
                    value // read-only pages are shared as they are
                };
                let ce = walk_in(child_root, virt, true, true)?;
                write(e, shared);
                write(ce, shared);
                let _ = ref_inc(value & ADDR_MASK);
                Ok(())
            })?;
        }
        // Parent mappings lost write permission: flush them on every CPU
        // that has this space loaded.
        crate::smp::flush_user_all(self.inner.root);
        Ok(child)
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if active_root() == self.root {
            // Never free tables that the CPU is using.
            // SAFETY: the kernel root maps the whole kernel half, so the
            // running code and stack stay mapped.
            unsafe { crate::cpu::write_cr3(kernel_root()) };
        }
        let _guard = LOCK.lock();
        let _ = for_each_user_leaf(self.root, |_, e| {
            let phys = read(e) & ADDR_MASK;
            if ref_dec(phys) == Ok(0) {
                let _ = free_frames(phys, 1);
            }
            write(e, 0);
            Ok(())
        });
        // Free the user-half tables, then the root. The kernel half is shared.
        for i4 in 0..256 {
            let e4 = read(entry(self.root, i4));
            if e4 & Flags::PRESENT.0 == 0 {
                continue;
            }
            let l3 = e4 & ADDR_MASK;
            for i3 in 0..512 {
                let e3 = read(entry(l3, i3));
                if e3 & Flags::PRESENT.0 == 0 || Flags(e3).contains(Flags::HUGE) {
                    continue;
                }
                let l2 = e3 & ADDR_MASK;
                for i2 in 0..512 {
                    let e2 = read(entry(l2, i2));
                    if e2 & Flags::PRESENT.0 != 0 && !Flags(e2).contains(Flags::HUGE) {
                        let _ = free_frames(e2 & ADDR_MASK, 1);
                    }
                }
                let _ = free_frames(l2, 1);
            }
            let _ = free_frames(l3, 1);
        }
        let _ = free_frames(self.root, 1);
    }
}
