// SPDX-License-Identifier: GPL-2.0-only
//! Raw x86 I/O-port access. Crate-private: only typed drivers built on top of it are exported.

use core::arch::asm;

/// An 8-bit I/O port.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Port8(u16);

impl Port8 {
    /// # Safety
    /// `port` must be an I/O port that is safe to read and write as a byte
    /// device. Accessing the wrong port can reconfigure arbitrary hardware.
    pub(crate) const unsafe fn new(port: u16) -> Self {
        Self(port)
    }

    pub(crate) fn write(self, value: u8) {
        // SAFETY: `Port8::new`'s contract guarantees this port accepts byte
        // writes; `out` touches no memory and preserves flags.
        unsafe {
            asm!("out dx, al", in("dx") self.0, in("al") value, options(nomem, nostack, preserves_flags))
        }
    }

    pub(crate) fn read(self) -> u8 {
        let value: u8;
        // SAFETY: as in `write`; `in` touches no memory and preserves flags.
        unsafe {
            asm!("in al, dx", out("al") value, in("dx") self.0, options(nomem, nostack, preserves_flags))
        }
        value
    }
}

/// A 16-bit I/O port.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Port16(u16);

impl Port16 {
    /// # Safety
    /// Same contract as [`Port8::new`], for 16-bit accesses.
    pub(crate) const unsafe fn new(port: u16) -> Self {
        Self(port)
    }

    pub(crate) fn write(self, value: u16) {
        // SAFETY: `Port16::new`'s contract guarantees this port accepts word
        // writes; `out` touches no memory and preserves flags.
        unsafe {
            asm!("out dx, ax", in("dx") self.0, in("ax") value, options(nomem, nostack, preserves_flags))
        }
    }

    pub(crate) fn read(self) -> u16 {
        let value: u16;
        // SAFETY: as in `write`; `in` touches no memory and preserves flags.
        unsafe {
            asm!("in ax, dx", out("ax") value, in("dx") self.0, options(nomem, nostack, preserves_flags))
        }
        value
    }
}

/// A 32-bit I/O port.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Port32(u16);

impl Port32 {
    /// # Safety
    /// Same contract as [`Port8::new`], for 32-bit accesses.
    pub(crate) const unsafe fn new(port: u16) -> Self {
        Self(port)
    }

    pub(crate) fn write(self, value: u32) {
        // SAFETY: `Port32::new`'s contract guarantees this port accepts dword
        // writes; `out` touches no memory and preserves flags.
        unsafe {
            asm!("out dx, eax", in("dx") self.0, in("eax") value, options(nomem, nostack, preserves_flags))
        }
    }

    pub(crate) fn read(self) -> u32 {
        let value: u32;
        // SAFETY: as in `write`; `in` touches no memory and preserves flags.
        unsafe {
            asm!("in eax, dx", out("eax") value, in("dx") self.0, options(nomem, nostack, preserves_flags))
        }
        value
    }
}
