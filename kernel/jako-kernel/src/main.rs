// SPDX-License-Identifier: GPL-2.0-only
//! Jako kernel entry crate: wires the safe-Rust kernel services together on top of the HAL.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

#[cfg(target_arch = "x86_64")]
use jako_arch_x86_64 as arch;

#[macro_use]
mod console;

arch::entry_point!(kernel_main);

fn kernel_main(info: arch::BootInfo) -> ! {
    // `cargo xtask test-boot` checks for this exact line on the serial console.
    println!("Jako");
    println!("jako: version {}", env!("CARGO_PKG_VERSION"));
    if let Some((name, version)) = info.bootloader {
        println!(
            "jako: booted by {name} {version}, firmware {:?}",
            info.firmware
        );
    }
    if let Some(revision) = info.base_revision {
        println!("jako: limine base revision {revision}");
    }

    finish(arch::qemu::ExitCode::Success)
}

/// Stop the kernel. Test builds report `code` to QEMU so xtask can see it;
/// normal builds just halt.
fn finish(code: arch::qemu::ExitCode) -> ! {
    if cfg!(feature = "test-boot") {
        arch::qemu::exit(code)
    } else {
        println!("jako: nothing more to do yet; halting");
        arch::cpu::halt_forever()
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("jako: PANIC: {info}");
    finish(arch::qemu::ExitCode::Failure)
}
