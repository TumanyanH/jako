// SPDX-License-Identifier: GPL-2.0-only
//! QEMU `isa-debug-exit` device, used by `cargo xtask test-boot`.
//!
//! QEMU must be started with `-device isa-debug-exit,iobase=0xf4,iosize=0x04`.
//! Writing `v` makes QEMU exit with status `(v << 1) | 1`.

use crate::port::Port32;

const DEBUG_EXIT_PORT: u16 = 0xF4;

/// Exit codes understood by xtask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum ExitCode {
    /// QEMU exits with status 33.
    Success = 0x10,
    /// QEMU exits with status 35.
    Failure = 0x11,
    /// A power cut the kernel injects to test crash safety (M12): QEMU
    /// exits with status 37, and xtask boots the disk again.
    PowerCut = 0x12,
    /// The kernel asks to be booted again (M12 upgrades in test runs):
    /// status 39.
    Reboot = 0x13,
}

/// Ask QEMU to exit. On real hardware (no debug-exit device) this falls
/// through to halting the CPU.
pub fn exit(code: ExitCode) -> ! {
    signal(code);
    crate::cpu::halt_forever()
}

/// Ask QEMU to exit, and return if it didn't (real hardware), so the
/// caller can do what hardware needs instead (M12: reset to reboot).
pub fn signal(code: ExitCode) {
    // SAFETY: 0xF4 is the isa-debug-exit port configured by xtask. On
    // hardware without the device the write is ignored by the chipset.
    let port = unsafe { Port32::new(DEBUG_EXIT_PORT) };
    port.write(code as u32);
}
