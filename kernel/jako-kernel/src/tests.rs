// SPDX-License-Identifier: GPL-2.0-only
//! In-kernel boot tests, run by `cargo xtask test-boot` (feature `test-boot`).
//!
//! Output format: `test <name> ... ok` / `... FAILED: <reason>`. The run ends
//! by exiting QEMU through isa-debug-exit: success only if every test passed.

use crate::arch;
use crate::arch::qemu::ExitCode;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

type TestResult = Result<(), String>;

macro_rules! ensure {
    ($cond:expr, $($fmt:tt)*) => {
        if !$cond {
            return Err(alloc::format!($($fmt)*));
        }
    };
}

const TESTS: &[(&str, fn() -> TestResult)] = &[
    (
        "heap_alloc_free_returns_to_baseline",
        heap_alloc_free_returns_to_baseline,
    ),
    (
        "frame_alloc_aligned_roundtrip",
        frame_alloc_aligned_roundtrip,
    ),
    (
        "breakpoint_is_caught_and_resumes",
        breakpoint_is_caught_and_resumes,
    ),
    ("page_fault_reports_cr2", page_fault_reports_cr2),
    ("timer_ticks_at_1khz", timer_ticks_at_1khz),
];

/// Run all tests, then the stack-overflow test, which ends the boot.
pub fn run() -> ! {
    let mut failed = 0;
    for (name, test) in TESTS {
        print!("test {name} ... ");
        match test() {
            Ok(()) => println!("ok"),
            Err(reason) => {
                println!("FAILED: {reason}");
                failed += 1;
            }
        }
    }
    if failed > 0 {
        println!("jako: {failed} of {} tests FAILED", TESTS.len() + 1);
        arch::qemu::exit(ExitCode::Failure);
    }

    // Must run last: a double fault cannot be resumed.
    print!("test stack_overflow_hits_double_fault_ist ... ");
    arch::trap::set_double_fault_hook(on_double_fault);
    match arch::mm::stack::KernelStack::new(4) {
        Ok(stack) => stack.run_on(overflow),
        Err(e) => {
            println!("FAILED: could not create a guarded stack: {e:?}");
            arch::qemu::exit(ExitCode::Failure);
        }
    }
}

fn heap_alloc_free_returns_to_baseline() -> TestResult {
    let before = arch::mm::heap::stats();
    {
        let small: Vec<u64> = (0..1000).collect();
        let boxed = Box::new([7u8; 100]);
        let mut text = String::new();
        let _ = write!(text, "jako {}", 42);
        let large: Vec<u8> = alloc::vec![0xAB; 64 * 1024]; // page path
        let during = arch::mm::heap::stats();
        ensure!(
            during.live_allocations >= before.live_allocations + 4,
            "allocations not counted: {during:?}"
        );
        ensure!(
            small.iter().sum::<u64>() == 499_500,
            "Vec contents corrupted"
        );
        ensure!(boxed.iter().all(|&b| b == 7), "Box contents corrupted");
        ensure!(text == "jako 42", "String contents corrupted: {text:?}");
        ensure!(
            large.iter().all(|&b| b == 0xAB),
            "large Vec contents corrupted"
        );
    }
    let after = arch::mm::heap::stats();
    ensure!(
        after.bytes_in_use == before.bytes_in_use
            && after.live_allocations == before.live_allocations,
        "heap not back at baseline: before {before:?}, after {after:?}"
    );
    Ok(())
}

fn frame_alloc_aligned_roundtrip() -> TestResult {
    let free_before = arch::mm::free_frame_count();
    let phys = arch::mm::alloc_frames(8, 8).ok_or("out of frames")?;
    ensure!(
        phys % (8 * 4096) == 0,
        "frames at {phys:#x} not 32 KiB aligned"
    );
    ensure!(
        arch::mm::free_frame_count() == free_before - 8,
        "free count not reduced by 8"
    );
    arch::mm::free_frames(phys, 8).map_err(|e| alloc::format!("free failed: {e:?}"))?;
    ensure!(
        arch::mm::free_frames(phys, 8).is_err(),
        "double free was not detected"
    );
    ensure!(
        arch::mm::free_frame_count() == free_before,
        "free count not restored"
    );
    Ok(())
}

fn breakpoint_is_caught_and_resumes() -> TestResult {
    let before = arch::trap::breakpoint_count();
    arch::cpu::breakpoint();
    arch::cpu::breakpoint();
    let after = arch::trap::breakpoint_count();
    ensure!(
        after == before + 2,
        "expected 2 breakpoints, handler saw {}",
        after - before
    );
    Ok(())
}

fn page_fault_reports_cr2() -> TestResult {
    // A canonical lower-half address that nothing maps in the kernel's tables.
    let addr: u64 = 0x0000_4000_0000_1234;
    ensure!(
        arch::mm::paging::translate(addr).is_none(),
        "test address {addr:#x} is unexpectedly mapped"
    );
    match arch::mm::probe_read_u8(addr) {
        Ok(v) => Err(alloc::format!("read of unmapped {addr:#x} returned {v:#x}")),
        Err(fault) => {
            ensure!(
                fault.addr == addr,
                "CR2 was {:#x}, expected {addr:#x}",
                fault.addr
            );
            // And a mapped address still reads fine through the same path.
            static MARKER: u8 = 0x5A;
            let ok = arch::mm::probe_read_u8(&raw const MARKER as u64);
            ensure!(ok == Ok(0x5A), "probe of a mapped byte returned {ok:?}");
            Ok(())
        }
    }
}

fn timer_ticks_at_1khz() -> TestResult {
    arch::timer::start_periodic(1000);
    arch::cpu::enable_interrupts();
    let start = arch::timer::ticks();
    arch::timer::busy_wait_ns(1_000_000_000);
    let ticks = arch::timer::ticks() - start;
    arch::cpu::disable_interrupts();
    arch::timer::stop();
    print!("({ticks} ticks in 1 s) ");
    ensure!(
        (950..=1050).contains(&ticks),
        "expected 1000 ± 5%, got {ticks}"
    );
    Ok(())
}

fn overflow() -> ! {
    let depth = recurse(0);
    println!("FAILED: recursion returned ({depth})");
    arch::qemu::exit(ExitCode::Failure)
}

#[allow(unconditional_recursion)]
fn recurse(depth: u64) -> u64 {
    let frame = [depth; 32];
    core::hint::black_box(&frame);
    recurse(depth + 1) + frame[0]
}

fn on_double_fault(info: &arch::trap::ExceptionInfo) -> ! {
    if arch::trap::on_double_fault_stack(info.handler_rsp) {
        println!("ok");
        println!("jako: all {} tests passed", TESTS.len() + 1);
        arch::qemu::exit(ExitCode::Success)
    } else {
        println!(
            "FAILED: double fault handler ran on {:#x}, not the IST stack",
            info.handler_rsp
        );
        arch::qemu::exit(ExitCode::Failure)
    }
}
