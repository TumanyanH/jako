// SPDX-License-Identifier: GPL-2.0-only
//! CPU control primitives.

use core::arch::asm;

/// Disable interrupts and halt this CPU forever.
pub fn halt_forever() -> ! {
    loop {
        // SAFETY: `cli; hlt` only stops this CPU. It does not touch memory,
        // and halting is always a valid terminal state for the kernel.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}
