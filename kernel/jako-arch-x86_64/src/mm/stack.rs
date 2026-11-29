// SPDX-License-Identifier: GPL-2.0-only
//! Kernel stacks with unmapped guard pages.
//!
//! Each stack gets its own slot in a dedicated virtual region. Only the top
//! `pages` pages of a slot are mapped, so overflowing the stack hits an
//! unmapped guard page instead of silently corrupting memory.

use super::alloc_zeroed_frame;
use super::paging::{Flags, MapError, map_4k};
use core::arch::asm;
use core::sync::atomic::{AtomicU64, Ordering};
use jako_mm::PAGE_SIZE;

/// Start of the kernel-stack region (PML4 slot 506).
const STACK_REGION: u64 = 0xFFFF_FD00_0000_0000;
/// Virtual size of one slot: up to 63 usable pages plus at least one guard page.
const SLOT_SIZE: u64 = 64 * PAGE_SIZE;
const MAX_PAGES: u64 = SLOT_SIZE / PAGE_SIZE - 1;

static NEXT_SLOT: AtomicU64 = AtomicU64::new(0);

/// A mapped kernel stack. Stacks are currently never freed.
#[derive(Debug)]
pub struct KernelStack {
    top: u64,
    bottom: u64,
}

impl KernelStack {
    /// Allocate and map a stack of `pages` pages (1..=63).
    pub fn new(pages: u64) -> Result<Self, MapError> {
        if pages == 0 || pages > MAX_PAGES {
            return Err(MapError::BadAddress);
        }
        let slot = NEXT_SLOT.fetch_add(1, Ordering::Relaxed);
        let top = STACK_REGION + (slot + 1) * SLOT_SIZE;
        let bottom = top - pages * PAGE_SIZE;
        for page in 0..pages {
            let frame = alloc_zeroed_frame().ok_or(MapError::OutOfFrames)?;
            map_4k(bottom + page * PAGE_SIZE, frame, Flags::KERNEL_DATA)?;
        }
        Ok(Self { top, bottom })
    }

    /// Address one past the highest byte of the stack.
    pub fn top(&self) -> u64 {
        self.top
    }

    /// Lowest mapped address. The page below it is the guard page.
    pub fn bottom(&self) -> u64 {
        self.bottom
    }

    /// Switch to this stack and run `f`, which never returns. The current
    /// stack is abandoned.
    pub fn run_on(&self, f: fn() -> !) -> ! {
        // SAFETY: `top` is the 16-byte-aligned end of a mapped, writable
        // stack that nothing else uses. `f` never returns, so abandoning the
        // old stack can't leave a dangling frame that is resumed later.
        unsafe {
            asm!(
                "mov rsp, {top}",
                "call {f}",
                "ud2",
                top = in(reg) self.top,
                f = in(reg) f,
                options(noreturn),
            )
        }
    }
}
