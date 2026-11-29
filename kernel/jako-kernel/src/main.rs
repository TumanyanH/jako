// SPDX-License-Identifier: GPL-2.0-only
//! Jako kernel entry crate: wires the safe-Rust kernel services together on top of the HAL.
#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

#[cfg(target_arch = "x86_64")]
use jako_arch_x86_64 as arch;

#[macro_use]
mod console;
// Until M3 boots a first user program, only the boot tests spawn processes.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
mod proc;
#[cfg(feature = "test-boot")]
mod tests;
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
mod user;

arch::entry_point!(kernel_main);

/// Frequency of the periodic scheduler tick.
#[cfg_attr(feature = "test-boot", allow(dead_code))]
const TICK_HZ: u32 = 1000;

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
    println!(
        "jako: memory: {} MiB usable, {} MiB free",
        info.memory.usable_bytes >> 20,
        (info.memory.free_frames * 4096) >> 20
    );
    println!(
        "jako: tsc {}.{:03} MHz, lapic timer {} kHz",
        info.tsc_hz / 1_000_000,
        info.tsc_hz / 1_000 % 1_000,
        arch::timer::lapic_timer_hz() / 1_000
    );

    if let Err(e) = proc::init() {
        panic!("process layer init failed: {e:?}");
    }

    #[cfg(feature = "test-boot")]
    tests::run();

    #[cfg(not(feature = "test-boot"))]
    {
        arch::timer::start_periodic(TICK_HZ);
        arch::cpu::enable_interrupts();
        println!("jako: scheduler running at {TICK_HZ} Hz; boot thread sleeping");
        loop {
            proc::sleep_ticks(u64::from(TICK_HZ) * 3600);
        }
    }
}

/// Stop the kernel. Test builds report `code` to QEMU so xtask can see it;
/// normal builds just halt.
fn finish(code: arch::qemu::ExitCode) -> ! {
    if cfg!(feature = "test-boot") {
        arch::qemu::exit(code)
    } else {
        println!("jako: halting");
        arch::cpu::halt_forever()
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    println!("jako: PANIC: {info}");
    finish(arch::qemu::ExitCode::Failure)
}
