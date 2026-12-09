// SPDX-License-Identifier: GPL-2.0-only
//! Physical memory: the global frame allocator and the higher-half direct map (HHDM).
//!
//! The allocation algorithm is portable safe code in `jako-mm`. This module
//! only provides its backing memory and turns physical addresses into usable
//! pointers.

pub mod dma;
pub mod heap;
pub mod paging;
pub(crate) mod probe;
pub mod space;
pub mod speculative;
pub mod stack;

pub use probe::{Fault, probe_read_u8};

use crate::sync::IrqSpinLock;
use core::sync::atomic::{AtomicU64, Ordering};
use jako_mm::{BuddyFrameAllocator, FrameMeta, META_BYTES, Owner, PAGE_SIZE, Pfn, RefcountError};
use limine::memory_map::{Entry, EntryType};

/// Frames below 1 MiB are never handed out. They are kept for real-mode
/// trampolines (SMP bring-up) and firmware quirks.
const LOW_MEMORY_END: u64 = 0x10_0000;

static HHDM_OFFSET: AtomicU64 = AtomicU64::new(0);
/// The buddy allocator (ADR-0023). Its per-frame metadata also holds the COW
/// reference counts. Lock order: page-table `LOCK` -> `FRAMES`.
static FRAMES: IrqSpinLock<Option<BuddyFrameAllocator<'static>>> = IrqSpinLock::new(None);

/// Summary of physical memory after boot.
#[derive(Debug, Clone, Copy)]
pub struct MemoryInfo {
    /// Bytes of RAM the firmware reported as usable.
    pub usable_bytes: u64,
    /// Frames free for allocation after boot-time reservations.
    pub free_frames: u64,
    /// Highest physical frame tracked + 1.
    pub tracked_frames: u64,
    /// Bytes of per-frame metadata.
    pub meta_bytes: u64,
}

/// Errors during memory bring-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MmInitError {
    /// No usable region is large enough for the frame metadata table.
    NoRoomForMetadata,
    /// The allocator rejected the memory map (overlapping or out-of-range entries).
    BadMemoryMap(jako_mm::FrameError),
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
    let meta_bytes = (tracked_frames * META_BYTES as u64).next_multiple_of(PAGE_SIZE);

    // Put the table at the start of the first usable region above 1 MiB that fits.
    let meta_base = usable()
        .map(|e| {
            let base = e.base.max(LOW_MEMORY_END).next_multiple_of(PAGE_SIZE);
            (base, (e.base + e.length).saturating_sub(base))
        })
        .find(|&(_, len)| len >= meta_bytes)
        .map(|(base, _)| base)
        .ok_or(MmInitError::NoRoomForMetadata)?;

    // SAFETY: `meta_base..+meta_bytes` is usable RAM (from the memory map)
    // that nothing else references. It is mapped by the HHDM and page-aligned,
    // which satisfies `FrameMeta`'s alignment. `FrameMeta` holds only
    // integers, so any bytes are a valid value, and `BuddyFrameAllocator::new`
    // overwrites every entry anyway. The range is reserved in the allocator
    // below, so it is never handed out, and the slice lives for the rest of
    // the kernel's life.
    let meta: &'static mut [FrameMeta] = unsafe {
        core::slice::from_raw_parts_mut(
            phys_to_virt(meta_base) as *mut FrameMeta,
            tracked_frames as usize,
        )
    };

    let mut frames =
        BuddyFrameAllocator::new(meta, tracked_frames).map_err(MmInitError::BadMemoryMap)?;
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
        .reserve_range(Pfn::containing(meta_base), meta_bytes / PAGE_SIZE)
        .map_err(MmInitError::BadMemoryMap)?;
    let free_frames = frames.free_frames();
    *FRAMES.lock() = Some(frames);

    Ok(MemoryInfo {
        usable_bytes,
        free_frames,
        tracked_frames,
        meta_bytes,
    })
}

fn with_frames<R>(
    f: impl FnOnce(&mut BuddyFrameAllocator<'static>) -> Result<R, RefcountError>,
) -> Result<R, RefcountError> {
    match FRAMES.lock().as_mut() {
        Some(frames) => f(frames),
        None => Err(RefcountError::OutOfRange),
    }
}

/// Increment the refcount of the allocated frame at `phys`; returns the new count.
pub(crate) fn ref_inc(phys: u64) -> Result<u16, RefcountError> {
    with_frames(|a| a.ref_inc(Pfn::containing(phys)))
}

/// Decrement the refcount of the frame at `phys`; returns the new count.
pub(crate) fn ref_dec(phys: u64) -> Result<u16, RefcountError> {
    with_frames(|a| a.ref_dec(Pfn::containing(phys)))
}

/// Refcount of the frame at `phys`.
pub fn refcount(phys: u64) -> Result<u16, RefcountError> {
    with_frames(|a| a.refcount(Pfn::containing(phys)))
}

/// Tag the allocated frame at `phys` with `owner`.
pub(crate) fn set_owner(phys: u64, owner: Owner) -> Result<(), RefcountError> {
    with_frames(|a| a.set_owner(Pfn::containing(phys), owner))
}

/// Owner of the allocated frame at `phys`.
pub fn owner(phys: u64) -> Option<Owner> {
    FRAMES.lock().as_ref()?.owner(Pfn::containing(phys))
}

/// Number of frames currently referenced by some address space.
pub fn referenced_frames() -> usize {
    FRAMES
        .lock()
        .as_ref()
        .map_or(0, |a| a.referenced_frames() as usize)
}

/// Allocate `count` contiguous frames aligned to `align` frames. Returns the
/// physical address of the first one. The contents are not zeroed.
pub fn alloc_frames(count: u64, align: u64) -> Option<u64> {
    FRAMES.lock().as_mut()?.alloc(count, align).map(Pfn::addr)
}

/// Return frames obtained from [`alloc_frames`]. Fails without changing
/// anything if a frame is not allocated or is still referenced.
pub fn free_frames(phys: u64, count: u64) -> Result<(), jako_mm::FrameError> {
    match FRAMES.lock().as_mut() {
        Some(frames) => frames.free(Pfn::containing(phys), count),
        None => Err(jako_mm::FrameError::OutOfRange),
    }
}

/// Number of frames the allocator manages.
pub fn total_frame_count() -> u64 {
    FRAMES
        .lock()
        .as_ref()
        .map_or(0, BuddyFrameAllocator::total_frames)
}

/// Number of free frames right now.
pub fn free_frame_count() -> u64 {
    FRAMES
        .lock()
        .as_ref()
        .map_or(0, BuddyFrameAllocator::free_frames)
}

/// Check every allocator invariant (O(frames); for tests).
pub fn check_frames() -> Result<(), &'static str> {
    FRAMES.lock().as_ref().ok_or("not initialized")?.check()
}

/// Allocate one zeroed frame.
pub(crate) fn alloc_zeroed_frame() -> Option<u64> {
    let phys = alloc_frames(1, 1)?;
    // SAFETY: the frame was just allocated, so nothing else references it,
    // and the HHDM maps it writable.
    unsafe { core::ptr::write_bytes(phys_to_virt(phys) as *mut u8, 0, PAGE_SIZE as usize) };
    Some(phys)
}
