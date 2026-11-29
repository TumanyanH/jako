// SPDX-License-Identifier: MIT OR Apache-2.0
//! The process heap: a first-fit allocator over memory from `map_anon`.
//!
//! The heap starts empty. When an allocation doesn't fit, more memory is
//! mapped directly after the current top: `map_anon` returns adjacent ranges.
//! Programs are single-threaded, so the lock never spins in practice.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, Ordering};
use linked_list_allocator::Heap;

/// Minimum growth step.
const GROW_MIN: usize = 1024 * 1024;

struct Locked {
    busy: AtomicBool,
    heap: UnsafeCell<Heap>,
}

// SAFETY: access to `heap` is serialized by `busy`.
unsafe impl Sync for Locked {}

#[cfg(target_os = "none")]
#[global_allocator]
static ALLOCATOR: Locked = Locked {
    busy: AtomicBool::new(false),
    heap: UnsafeCell::new(Heap::empty()),
};

impl Locked {
    fn with<R>(&self, f: impl FnOnce(&mut Heap) -> R) -> R {
        while self
            .busy
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        // SAFETY: `busy` gives us exclusive access until released below.
        let r = f(unsafe { &mut *self.heap.get() });
        self.busy.store(false, Ordering::Release);
        r
    }
}

/// Add at least `need` bytes to the heap. Returns false if the kernel refused.
fn grow(heap: &mut Heap, need: usize) -> bool {
    let size = need.saturating_add(64).max(GROW_MIN).next_multiple_of(4096);
    let Ok(addr) = crate::sys::map_anon(size as u64) else {
        return false;
    };
    if heap.size() == 0 {
        // SAFETY: `addr..addr + size` was just mapped read/write for this
        // process and nothing else uses it.
        unsafe { heap.init(addr as *mut u8, size) };
        true
    } else if addr as usize == heap.top() as usize {
        // SAFETY: the new range starts exactly at the current top and is
        // ours alone, so extending the heap over it is valid.
        unsafe { heap.extend(size) };
        true
    } else {
        false // not adjacent: someone else used map_anon; leave the memory unused
    }
}

// SAFETY: blocks come from `linked_list_allocator`, which honours size and
// alignment, and every call holds the lock.
unsafe impl GlobalAlloc for Locked {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.with(|heap| {
            if let Ok(p) = heap.allocate_first_fit(layout) {
                return p.as_ptr();
            }
            if grow(heap, layout.size().saturating_add(layout.align())) {
                heap.allocate_first_fit(layout)
                    .map_or(null_mut(), NonNull::as_ptr)
            } else {
                null_mut()
            }
        })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if let Some(p) = NonNull::new(ptr) {
            // SAFETY: the caller returns a block from `alloc` with the same layout.
            self.with(|heap| unsafe { heap.deallocate(p, layout) });
        }
    }
}
