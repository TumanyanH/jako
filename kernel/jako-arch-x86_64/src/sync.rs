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
            // Answers cross-CPU calls (TLB shootdowns) while spinning with
            // interrupts disabled; see `smp`.
            crate::smp::relax();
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
            crate::smp::relax();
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

/// A value set at most once, then read lock-free from any CPU.
pub struct Once<T> {
    state: core::sync::atomic::AtomicU8,
    value: UnsafeCell<core::mem::MaybeUninit<T>>,
}

const ONCE_EMPTY: u8 = 0;
const ONCE_WRITING: u8 = 1;
const ONCE_SET: u8 = 2;

// SAFETY: the value is written exactly once, by the caller that wins the
// EMPTY -> WRITING transition, and published with a Release store of SET.
// Readers only access it after an Acquire load observes SET, and never
// mutably.
unsafe impl<T: Send + Sync> Sync for Once<T> {}

impl<T> Once<T> {
    /// An empty cell.
    pub const fn new() -> Self {
        Self {
            state: core::sync::atomic::AtomicU8::new(ONCE_EMPTY),
            value: UnsafeCell::new(core::mem::MaybeUninit::uninit()),
        }
    }

    /// Store `value` if the cell is empty. Returns whether it was stored.
    pub fn set(&self, value: T) -> bool {
        if self
            .state
            .compare_exchange(
                ONCE_EMPTY,
                ONCE_WRITING,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return false;
        }
        // SAFETY: winning the EMPTY -> WRITING transition makes this the only
        // writer, and no reader accesses the value before it sees SET.
        unsafe { (*self.value.get()).write(value) };
        self.state.store(ONCE_SET, Ordering::Release);
        true
    }

    /// The value, if it has been set.
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) != ONCE_SET {
            return None;
        }
        // SAFETY: SET is stored only after the value was fully written
        // (Release/Acquire), and it is never written again, so a shared
        // reference to the cell is valid for as long as `self` is.
        let cell = unsafe { &*self.value.get() };
        // SAFETY: as above, the value is initialized.
        Some(unsafe { cell.assume_init_ref() })
    }
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> core::fmt::Debug for Once<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Once")
            .field("set", &(self.state.load(Ordering::Relaxed) == ONCE_SET))
            .finish()
    }
}
