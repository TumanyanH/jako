// SPDX-License-Identifier: GPL-2.0-only
//! Kernel heap: a size-class slab allocator backing `alloc`.
//!
//! Requests up to 2 KiB come from per-class free lists carved out of 4 KiB
//! frames. Larger requests take contiguous frames directly. Memory is reached
//! through the HHDM, so the heap needs no extra page-table work. Slab pages
//! are not yet returned to the frame allocator.

use super::{alloc_frames, free_frames, phys_to_virt, virt_to_phys_direct};
use crate::sync::IrqSpinLock;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::null_mut;
use jako_mm::PAGE_SIZE;

const CLASSES: [usize; 8] = [16, 32, 64, 128, 256, 512, 1024, 2048];
const MAX_SMALL: usize = 2048;

/// Live heap statistics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeapStats {
    /// Bytes handed out (rounded up to the size class or to whole pages).
    pub bytes_in_use: usize,
    /// Allocations not yet freed.
    pub live_allocations: usize,
    /// Frames turned into slabs so far.
    pub slab_frames: usize,
    /// Allocation requests that failed.
    pub failed_allocations: usize,
}

struct State {
    /// Head of each class's free list (virtual address, 0 = empty). Each free
    /// block stores the address of the next free block in its first 8 bytes.
    free: [usize; CLASSES.len()],
    stats: HeapStats,
}

/// The kernel's global allocator.
pub struct KernelHeap {
    state: IrqSpinLock<State>,
}

impl core::fmt::Debug for KernelHeap {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KernelHeap").finish_non_exhaustive()
    }
}

#[cfg(target_os = "none")]
#[global_allocator]
static HEAP: KernelHeap = KernelHeap::new();

/// Current heap statistics.
pub fn stats() -> HeapStats {
    #[cfg(target_os = "none")]
    return HEAP.state.lock().stats;
    #[cfg(not(target_os = "none"))]
    return HeapStats::default();
}

/// Size class index for a small request, or `None` for the page path.
fn class_of(layout: Layout) -> Option<usize> {
    let size = layout.size().max(layout.align());
    if size > MAX_SMALL {
        return None;
    }
    CLASSES.iter().position(|&c| c >= size)
}

fn pages_of(layout: Layout) -> u64 {
    (layout.size() as u64).div_ceil(PAGE_SIZE).max(1)
}

impl KernelHeap {
    const fn new() -> Self {
        Self {
            state: IrqSpinLock::new(State {
                free: [0; CLASSES.len()],
                stats: HeapStats {
                    bytes_in_use: 0,
                    live_allocations: 0,
                    slab_frames: 0,
                    failed_allocations: 0,
                },
            }),
        }
    }
}

impl State {
    /// Carve a fresh frame into blocks of class `class`. Returns `false` when
    /// no frame is available.
    fn refill(&mut self, class: usize) -> bool {
        let (Some(&size), Some(head)) = (CLASSES.get(class), self.free.get(class).copied()) else {
            return false;
        };
        let Some(phys) = alloc_frames(1, 1) else {
            return false;
        };
        let base = phys_to_virt(phys) as usize;
        let mut next = head;
        // Link the blocks back to front so allocation walks the page forward.
        for offset in (0..PAGE_SIZE as usize).step_by(size).rev() {
            let block = base + offset;
            // SAFETY: `block` lies inside the frame we just allocated, which
            // nothing else references. Blocks are at least 16 bytes and
            // 16-aligned, so storing a usize there is in bounds and aligned.
            unsafe { (block as *mut usize).write(next) };
            next = block;
        }
        if let Some(slot) = self.free.get_mut(class) {
            *slot = next;
        }
        self.stats.slab_frames += 1;
        true
    }
}

// SAFETY: `alloc` returns blocks that are at least `layout.size()` bytes and
// aligned to `layout.align()`. Small blocks: the class size is a power of two
// >= size and >= align, carved from page-aligned frames. Large blocks: whole
// frames aligned to max(align, 4096). A block is handed out at most once until
// `dealloc` returns it, because the lock serializes all list operations.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let mut state = self.state.lock();
        let ptr = match class_of(layout) {
            Some(class) => {
                if state.free.get(class) == Some(&0) && !state.refill(class) {
                    null_mut()
                } else {
                    let block = state.free.get(class).copied().unwrap_or(0);
                    // SAFETY: `block` is the head of a free list we built in
                    // `refill` or `dealloc`, so its first word holds the next link.
                    let next = unsafe { (block as *const usize).read() };
                    if let Some(slot) = state.free.get_mut(class) {
                        *slot = next;
                    }
                    state.stats.bytes_in_use += CLASSES.get(class).copied().unwrap_or(0);
                    block as *mut u8
                }
            }
            None => {
                let align = (layout.align() as u64 / PAGE_SIZE).max(1);
                match alloc_frames(pages_of(layout), align) {
                    Some(phys) => {
                        state.stats.bytes_in_use += (pages_of(layout) * PAGE_SIZE) as usize;
                        phys_to_virt(phys) as *mut u8
                    }
                    None => null_mut(),
                }
            }
        };
        if ptr.is_null() {
            state.stats.failed_allocations += 1;
        } else {
            state.stats.live_allocations += 1;
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        let mut state = self.state.lock();
        match class_of(layout) {
            Some(class) => {
                let head = state.free.get(class).copied().unwrap_or(0);
                // SAFETY: the caller returns a block we allocated with this
                // layout, so it belongs to class `class` and is no longer used.
                unsafe { (ptr as *mut usize).write(head) };
                if let Some(slot) = state.free.get_mut(class) {
                    *slot = ptr as usize;
                }
                state.stats.bytes_in_use -= CLASSES.get(class).copied().unwrap_or(0);
            }
            None => {
                let phys = virt_to_phys_direct(ptr as u64);
                // A failure here means heap corruption; there is no safe way to continue.
                if let Err(e) = free_frames(phys, pages_of(layout)) {
                    panic!("heap: freeing {ptr:p} ({layout:?}) failed: {e:?}");
                }
                state.stats.bytes_in_use -= (pages_of(layout) * PAGE_SIZE) as usize;
            }
        }
        state.stats.live_allocations -= 1;
    }
}
