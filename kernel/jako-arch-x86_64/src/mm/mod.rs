// SPDX-License-Identifier: GPL-2.0-only
//! Physical memory: the global frame allocator and the higher-half direct map (HHDM).
//!
//! The allocation algorithm is portable safe code in `jako-mm`. This module
//! only provides its backing memory and turns physical addresses into usable
//! pointers.

pub mod heap;
pub mod paging;
pub(crate) mod probe;
pub mod space;
pub mod speculative;
pub mod stack;

pub use probe::{Fault, probe_read_u8};

use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};
use jako_mm::frame::words_for;
use jako_mm::{BitmapFrameAllocator, FrameRefcounts, PAGE_SIZE, Pfn, RefcountError};
use limine::memory_map::{Entry, EntryType};

/// Frames below 1 MiB are never handed out. They are kept for real-mode
/// trampolines (SMP bring-up) and firmware quirks.
const LOW_MEMORY_END: u64 = 0x10_0000;

static HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);
static FRAMES: IrqSpinLock<Option<BitmapFrameAllocator<'static>>> = IrqSpinLock::new(None);
/// COW reference counts, one per tracked frame. Lock order: page-table
/// `LOCK` -> `REFCOUNTS` -> `FRAMES`.
static REFCOUNTS: IrqSpinLock<Option<FrameRefcounts<'static>>> = IrqSpinLock::new(None);

/// Summary of physical memory after boot.
#[derive(Debug, Clone, Copy)]
pub struct MemoryInfo {
    /// Bytes of RAM the firmware reported as usable.
    pub usable_bytes: u64,
    /// Frames free for allocation after boot-time reservations.
    pub free_frames: u64,
    /// Highest physical frame tracked + 1.
    pub tracked_frames: u64,
}

/// Errors during memory bring-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmInitError {
    /// No usable region is large enough for the frame bitmap.
    NoRoomForBitmap,
    /// The allocator rejected the memory map (overlapping or out-of-range entries).
    BadMemoryMap(jako_mm::FrameError),
    /// No contiguous memory for the refcount table.
    NoRoomForRefcounts,
}

/// Virtual address of physical address `phys` in the direct map.
pub fn phys_to_virt(phys: u64) -> u64 {
    HHDM_OFFSET.load(Ordering::Relaxed) + phys
}

/// Physical address behind a direct-map virtual address.
pub(crate) fn virt_to_phys_direct(virt: u64) -> u64 {
    virt - HHDM_OFFSET.load(Ordering::Relaxed)
}

/// Set up the frame allocator from the Limine memory map.
pub(crate) fn init(entries: &[&Entry], hhdm: u64) -> Result<MemoryInfo, MmInitError> {
    HHDM_OFFSET.store(hhdm, Ordering::Relaxed);

    let usable = || entries.iter().filter(|e| e.entry_type == EntryType::USABLE);
    let end = usable().map(|e| e.base + e.length).max().unwrap_or(0);
    let tracked_frames = end / PAGE_SIZE;
    let words = words_for(tracked_frames);
    let bitmap_bytes = (words as u64 * 8).next_multiple_of(PAGE_SIZE);

    // Put the bitmap at the start of the first usable region above 1 MiB that fits.
    let bitmap_base = usable()
        .map(|e| {
            let base = e.base.max(LOW_MEMORY_END).next_multiple_of(PAGE_SIZE);
            (base, (e.base + e.length).saturating_sub(base))
        })
        .find(|&(_, len)| len >= bitmap_bytes)
        .map(|(base, _)| base)
        .ok_or(MmInitError::NoRoomForBitmap)?;

    // SAFETY: `bitmap_base..+bitmap_bytes` is usable RAM (from the memory map)
    // that nothing else references. It is mapped by the HHDM and suitably
    // aligned for u64. It is reserved in the allocator below, so it is never
    // handed out, and the slice lives for the rest of the kernel's life.
    let bitmap: &'static mut [u64] =
        unsafe { core::slice::from_raw_parts_mut(phys_to_virt(bitmap_base) as *mut u64, words) };

    let mut frames =
        BitmapFrameAllocator::new(bitmap, tracked_frames).map_err(MmInitError::BadMemoryMap)?;
    let mut usable_bytes = 0;
    for e in usable() {
        usable_bytes += e.length;
        let start = e.base.max(LOW_MEMORY_END).next_multiple_of(PAGE_SIZE);
        let end = (e.base + e.length) / PAGE_SIZE * PAGE_SIZE;
        if end > start {
            frames
                .add_free_range(Pfn::containing(start), (end - start) / PAGE_SIZE)
                .map_err(MmInitError::BadMemoryMap)?;
        }
    }
    frames
        .reserve_range(Pfn::containing(bitmap_base), bitmap_bytes / PAGE_SIZE)
        .map_err(MmInitError::BadMemoryMap)?;

    *FRAMES.lock() = Some(frames);

    // Refcount table: 2 bytes per tracked frame, from contiguous frames.
    let rc_frames = (tracked_frames * 2).div_ceil(PAGE_SIZE).max(1);
    let rc_base = alloc_frames(rc_frames, 1).ok_or(MmInitError::NoRoomForRefcounts)?;
    // SAFETY: the frames were just allocated (so nothing else references them),
    // are mapped by the HHDM, are 2-byte aligned, and are never freed. The
    // slice therefore stays valid for the rest of the kernel's life.
    let counts: &'static mut [u16] = unsafe {
        core::slice::from_raw_parts_mut(phys_to_virt(rc_base) as *mut u16, tracked_frames as usize)
    };
    *REFCOUNTS.lock() = Some(FrameRefcounts::new(counts));

    Ok(MemoryInfo {
        usable_bytes,
        free_frames: free_frame_count(),
        tracked_frames,
    })
}

fn with_refcounts<R>(
    f: impl FnOnce(&mut FrameRefcounts<'static>) -> Result<R, RefcountError>,
) -> Result<R, RefcountError> {
    match REFCOUNTS.lock().as_mut() {
        Some(rc) => f(rc),
        None => Err(RefcountError::OutOfRange),
    }
}

/// Increment the refcount of the frame at `phys`; returns the new count.
pub(crate) fn ref_inc(phys: u64) -> Result<u16, RefcountError> {
    with_refcounts(|rc| rc.inc(Pfn::containing(phys)))
}

/// Decrement the refcount of the frame at `phys`; returns the new count.
pub(crate) fn ref_dec(phys: u64) -> Result<u16, RefcountError> {
    with_refcounts(|rc| rc.dec(Pfn::containing(phys)))
}

/// Refcount of the frame at `phys`.
pub fn refcount(phys: u64) -> Result<u16, RefcountError> {
    with_refcounts(|rc| rc.get(Pfn::containing(phys)))
}

/// Number of frames currently referenced by some address space.
pub fn referenced_frames() -> usize {
    REFCOUNTS
        .lock()
        .as_ref()
        .map_or(0, FrameRefcounts::referenced_frames)
}

/// Allocate `count` contiguous frames aligned to `align` frames. Returns the
/// physical address of the first one. The contents are not zeroed.
pub fn alloc_frames(count: u64, align: u64) -> Option<u64> {
    FRAMES.lock().as_mut()?.alloc(count, align).map(Pfn::addr)
}

/// Return frames obtained from [`alloc_frames`].
pub fn free_frames(phys: u64, count: u64) -> Result<(), jako_mm::FrameError> {
    match FRAMES.lock().as_mut() {
        Some(frames) => frames.free(Pfn::containing(phys), count),
        None => Err(jako_mm::FrameError::OutOfRange),
    }
}

/// Number of free frames right now.
pub fn free_frame_count() -> u64 {
    FRAMES
        .lock()
        .as_ref()
        .map_or(0, BitmapFrameAllocator::free_frames)
}

/// Allocate one zeroed frame.
pub(crate) fn alloc_zeroed_frame() -> Option<u64> {
    let phys = alloc_frames(1, 1)?;
    // SAFETY: the frame was just allocated, so nothing else references it,
    // and the HHDM maps it writable.
    unsafe { core::ptr::write_bytes(phys_to_virt(phys) as *mut u8, 0, PAGE_SIZE as usize) };
    Some(phys)
}
