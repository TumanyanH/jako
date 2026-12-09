// SPDX-License-Identifier: GPL-2.0-only
//! x86_64 frame layer: the only crate where unsafe code is permitted (boot handoff, paging, IDT/GDT, APIC, context switch).
//!
//! Every `unsafe` block in this crate must carry a `// SAFETY:` comment and be
//! wrapped in a safe API before leaving the crate. See CONTRIBUTING.md.
#![no_std]

extern crate alloc;

pub mod acpi;
mod apic;
pub mod boot;
pub mod cpu;
pub mod fb;
pub mod fpu;
mod gdt;
pub mod irq;
pub mod mm;
pub mod pci;
mod percpu;
mod pic;
mod port;
pub mod power;
pub mod ps2;
pub mod qemu;
pub mod rtc;
pub mod serial;
pub mod smp;
pub mod sync;
mod syscall;
pub mod task;
pub mod timer;
pub mod trap;

pub use boot::{BootInfo, BootModule, Firmware};
pub use percpu::MAX_CPUS;

/// Defines the kernel entry point.
///
/// The kernel crate forbids `unsafe`, but exporting the `_start` symbol
/// requires `#[unsafe(no_mangle)]`. This macro keeps that attribute (and the
/// boot handoff) inside the frame layer. The kernel only supplies a safe
/// `fn(BootInfo) -> !`.
#[macro_export]
macro_rules! entry_point {
    ($main:path) => {
        #[unsafe(no_mangle)]
        extern "C" fn _start() -> ! {
            let main: fn($crate::BootInfo) -> ! = $main;
            main($crate::boot::init())
        }
    };
}
