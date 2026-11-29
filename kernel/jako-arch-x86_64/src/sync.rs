// SPDX-License-Identifier: GPL-2.0-only
//! Interrupt-safe spinlock.
//!
//! Taking the lock disables interrupts on this CPU and restores the previous
//! state on unlock, so an interrupt handler can never spin on a lock that the
//! code it interrupted holds.

use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

/// A spinlock that disables local interrupts while held.
pub struct IrqSpinLock<T> {
    locked: AtomicBool,
    value: UnsafeCell<T>,
}

// SAFETY: access to `value` is serialized by `locked`, so sharing the lock
// between CPUs is sound whenever `T` itself may be sent between them.
unsafe impl<T: Send> Sync for IrqSpinLock<T> {}

impl<T> IrqSpinLock<T> {
    /// Create an unlocked lock.
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            value: UnsafeCell::new(value),
        }
    }

    /// Acquire the lock, spinning until it is free.
    pub fn lock(&self) -> IrqSpinLockGuard<'_, T> {
        let were_enabled = crate::cpu::interrupts_enabled();
        crate::cpu::disable_interrupts();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        IrqSpinLockGuard {
            lock: self,
            were_enabled,
        }
    }

    /// Try to acquire the lock, giving up after `spins` attempts.
    pub fn try_lock_for(&self, spins: usize) -> Option<IrqSpinLockGuard<'_, T>> {
        let were_enabled = crate::cpu::interrupts_enabled();
        crate::cpu::disable_interrupts();
        for _ in 0..spins {
            if self
                .locked
                .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_ok()
            {
                return Some(IrqSpinLockGuard {
                    lock: self,
                    were_enabled,
                });
            }
            core::hint::spin_loop();
        }
        if were_enabled {
            crate::cpu::enable_interrupts();
        }
        None
    }
}

impl<T> core::fmt::Debug for IrqSpinLock<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("IrqSpinLock")
            .field("locked", &self.locked.load(Ordering::Relaxed))
            .finish()
    }
}

/// Guard returned by [`IrqSpinLock::lock`]; unlocks on drop.
#[derive(Debug)]
pub struct IrqSpinLockGuard<'a, T> {
    lock: &'a IrqSpinLock<T>,
    were_enabled: bool,
}

impl<T> Deref for IrqSpinLockGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: holding the guard means we own the lock, so no other
        // reference to the value exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T> DerefMut for IrqSpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: as in `deref`; `&mut self` makes this access unique.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T> Drop for IrqSpinLockGuard<'_, T> {
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
        if self.were_enabled {
            crate::cpu::enable_interrupts();
        }
    }
}

/// A cell written once during single-threaded early boot, then only read.
pub(crate) struct BootCell<T>(UnsafeCell<T>);

// SAFETY: every writer through `as_ptr` is in single-threaded early boot
// (before interrupts or other CPUs run); afterwards the value is only read.
unsafe impl<T: Send> Sync for BootCell<T> {}

impl<T> BootCell<T> {
    pub(crate) const fn new(value: T) -> Self {
        Self(UnsafeCell::new(value))
    }

    pub(crate) fn as_ptr(&self) -> *mut T {
        self.0.get()
    }
}
