// SPDX-License-Identifier: GPL-2.0-only
//! Device interrupt vectors (MSI/MSI-X): a small table of handlers that
//! drivers register, dispatched from the trap path in interrupt context.

use core::sync::atomic::{AtomicUsize, Ordering};

/// First device vector.
pub const FIRST: u8 = 0x40;
const COUNT: usize = 16;

static HANDLERS: [AtomicUsize; COUNT] = [const { AtomicUsize::new(0) }; COUNT];

/// Register `handler` on a free device vector and return the vector. The
/// handler runs in interrupt context with interrupts disabled; the EOI is
/// sent after it returns.
pub fn register(handler: fn()) -> Option<u8> {
    for (i, slot) in HANDLERS.iter().enumerate() {
        if slot
            .compare_exchange(0, handler as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(FIRST + i as u8);
        }
    }
    None
}

/// Whether `vector` is a device vector.
pub(crate) fn is_device(vector: u64) -> bool {
    (u64::from(FIRST)..u64::from(FIRST) + COUNT as u64).contains(&vector)
}

/// Run the handler of a device vector, if one is registered.
pub(crate) fn dispatch(vector: u64) {
    let Some(slot) = vector
        .checked_sub(u64::from(FIRST))
        .and_then(|i| HANDLERS.get(i as usize))
    else {
        return;
    };
    let raw = slot.load(Ordering::Acquire);
    if raw != 0 {
        // SAFETY: only `register` stores into the table, and it stores the
        // address of a `fn()`.
        let handler: fn() = unsafe { core::mem::transmute::<usize, fn()>(raw) };
        handler();
    }
}
