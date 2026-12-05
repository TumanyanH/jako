// SPDX-License-Identifier: GPL-2.0-only
//! Owned, physically contiguous, zeroed memory that devices can DMA into,
//! with safe accessors for the kernel.
//!
//! A [`DmaBuf`] owns its frames and frees them on drop. A buffer can also
//! come from the speculative pool ([`DmaBuf::from_pool`]): it is then
//! charged to a trust domain, and [`DmaBuf::promote`] moves it out of the
//! pool (the charge is released and the frame stays) when its contents are
//! committed into a shared cache.
//!
//! Accesses are bounds-checked and go through the HHDM. Ring structures
//! shared with a device use the volatile accessors and [`fence`].

use super::speculative::{self, SpecAllocError};
use super::{PAGE_SIZE, alloc_frames, free_frames, phys_to_virt};
use core::sync::atomic::{Ordering, fence as atomic_fence};
use jako_mm::DomainId;

/// A full memory barrier, for ordering ring updates against a device.
pub fn fence() {
    atomic_fence(Ordering::SeqCst);
}

/// Owned DMA-able memory.
#[derive(Debug)]
pub struct DmaBuf {
    phys: u64,
    pages: u64,
    /// The domain charged in the speculative pool, if it came from there.
    pool: Option<DomainId>,
}

impl DmaBuf {
    /// `pages` zeroed contiguous frames, aligned to `pages` rounded up to a
    /// power of two (so a ring never straddles an alignment boundary).
    pub fn new(pages: u64) -> Option<Self> {
        if pages == 0 {
            return None;
        }
        let phys = alloc_frames(pages, pages.next_power_of_two())?;
        let buf = Self {
            phys,
            pages,
            pool: None,
        };
        buf.zero_all();
        Some(buf)
    }

    /// One zeroed frame from the speculative pool, charged to `domain`.
    pub fn from_pool(domain: DomainId) -> Result<Self, SpecAllocError> {
        let phys = speculative::alloc(domain)?;
        Ok(Self {
            phys,
            pages: 1,
            pool: Some(domain),
        })
    }

    /// Move a pool buffer out of the speculative pool: the domain's charge
    /// is released and the buffer becomes ordinary kernel memory.
    pub fn promote(mut self) -> Self {
        if let Some(domain) = self.pool.take() {
            speculative::uncharge(domain, self.phys);
        }
        self
    }

    /// The domain this buffer is charged to, if it is a pool buffer.
    pub fn domain(&self) -> Option<DomainId> {
        self.pool
    }

    /// Physical address of the first byte.
    pub fn phys(&self) -> u64 {
        self.phys
    }

    /// Length in bytes.
    pub fn len(&self) -> usize {
        (self.pages * PAGE_SIZE) as usize
    }

    /// Always false: a buffer has at least one page.
    pub fn is_empty(&self) -> bool {
        false
    }

    fn ptr(&self, off: usize, n: usize) -> Option<*mut u8> {
        let end = off.checked_add(n)?;
        if end > self.len() {
            return None;
        }
        Some((phys_to_virt(self.phys) as usize + off) as *mut u8)
    }

    fn zero_all(&self) {
        if let Some(p) = self.ptr(0, self.len()) {
            // SAFETY: the range lies inside frames this buffer owns, mapped
            // writable by the HHDM.
            unsafe { core::ptr::write_bytes(p, 0, self.len()) };
        }
    }

    /// Copy `out.len()` bytes at `off` into `out`. False if out of range.
    pub fn read(&self, off: usize, out: &mut [u8]) -> bool {
        match self.ptr(off, out.len()) {
            Some(p) => {
                // SAFETY: in range of owned, mapped frames; `out` is a
                // distinct Rust buffer, so the regions don't overlap.
                unsafe { core::ptr::copy_nonoverlapping(p, out.as_mut_ptr(), out.len()) };
                true
            }
            None => false,
        }
    }

    /// Copy `data` to `off`. False if out of range.
    pub fn write(&mut self, off: usize, data: &[u8]) -> bool {
        match self.ptr(off, data.len()) {
            Some(p) => {
                // SAFETY: as in `read`, in the other direction.
                unsafe { core::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len()) };
                true
            }
            None => false,
        }
    }

    /// Volatile 16-bit load (device-shared rings). 0 if out of range.
    pub fn load16(&self, off: usize) -> u16 {
        match self.ptr(off, 2) {
            // SAFETY: in range; the virtio rings are naturally aligned, and
            // `read_unaligned` would be needed otherwise, so require it.
            Some(p) if off.is_multiple_of(2) => unsafe {
                core::ptr::read_volatile(p as *const u16)
            },
            _ => 0,
        }
    }

    /// Volatile 32-bit load. 0 if out of range or misaligned.
    pub fn load32(&self, off: usize) -> u32 {
        match self.ptr(off, 4) {
            // SAFETY: in range and aligned.
            Some(p) if off.is_multiple_of(4) => unsafe {
                core::ptr::read_volatile(p as *const u32)
            },
            _ => 0,
        }
    }

    /// Volatile 16-bit store. Ignored if out of range or misaligned.
    pub fn store16(&self, off: usize, v: u16) {
        if let Some(p) = self.ptr(off, 2)
            && off.is_multiple_of(2)
        {
            // SAFETY: in range and aligned; the memory is raw frames, not a
            // Rust object, so a store through a shared handle is sound.
            unsafe { core::ptr::write_volatile(p as *mut u16, v) }
        }
    }

    /// Volatile 32-bit store. Ignored if out of range or misaligned.
    pub fn store32(&self, off: usize, v: u32) {
        if let Some(p) = self.ptr(off, 4)
            && off.is_multiple_of(4)
        {
            // SAFETY: as in `store16`.
            unsafe { core::ptr::write_volatile(p as *mut u32, v) }
        }
    }

    /// Volatile 64-bit store. Ignored if out of range or misaligned.
    pub fn store64(&self, off: usize, v: u64) {
        if let Some(p) = self.ptr(off, 8)
            && off.is_multiple_of(8)
        {
            // SAFETY: as in `store16`.
            unsafe { core::ptr::write_volatile(p as *mut u64, v) }
        }
    }

    /// Volatile byte load.
    pub fn load8(&self, off: usize) -> u8 {
        match self.ptr(off, 1) {
            // SAFETY: in range.
            Some(p) => unsafe { core::ptr::read_volatile(p) },
            None => 0,
        }
    }

    /// Volatile byte store.
    pub fn store8(&self, off: usize, v: u8) {
        if let Some(p) = self.ptr(off, 1) {
            // SAFETY: as in `store16`.
            unsafe { core::ptr::write_volatile(p, v) }
        }
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        match self.pool {
            Some(domain) => {
                let _ = speculative::free(domain, self.phys);
            }
            None => {
                let _ = free_frames(self.phys, self.pages);
            }
        }
    }
}
