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
mod spec;
mod syscall;
#[cfg(feature = "test-boot")]
mod tests;
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
mod user;
mod vfs;

arch::entry_point!(kernel_main);

/// Frequency of the periodic scheduler tick.
#[cfg_attr(feature = "test-boot", allow(dead_code))]
const TICK_HZ: u32 = proc::TICK_HZ;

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
        "jako: memory: {} MiB usable, {} MiB free, {} KiB frame metadata",
        info.memory.usable_bytes >> 20,
        (info.memory.free_frames * 4096) >> 20,
        info.memory.meta_bytes >> 10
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
    match vfs::init() {
        Ok(nodes) => println!("jako: initramfs mounted ({nodes} inodes)"),
        Err(e) => println!("jako: no initramfs: {e:?}"),
    }
    let spec_on = spec_enabled(arch::boot::cmdline());
    let budget = spec_budget(arch::boot::cmdline());
    if let Err(e) = spec::init(spec_on, budget) {
        panic!("speculation init failed: {e:?}");
    }
    println!(
        "jako: speculation {}, budget {budget}",
        if spec_on { "on" } else { "off" }
    );
    let cpus = proc::start_cpus();
    print!("jako: {cpus} CPU(s) online");
    for cpu in 0..cpus {
        if let Some(s) = arch::smp::sibling(cpu)
            && cpu < s
        {
            print!(", SMT {cpu}+{s}");
        }
    }
    println!();

    #[cfg(feature = "test-boot")]
    tests::run();

    #[cfg(not(feature = "test-boot"))]
    {
        arch::timer::start_periodic(TICK_HZ);
        arch::cpu::enable_interrupts();
        println!("jako: scheduler running at {TICK_HZ} Hz");
        let (cmd, reason) = run_first_program();
        print_spec_stats();
        if cmd.exit {
            let ok = reason == Some(proc::ExitReason::Exited(0));
            arch::qemu::exit(if ok {
                arch::qemu::ExitCode::Success
            } else {
                arch::qemu::ExitCode::Failure
            });
        }
        println!("jako: idle (no input yet); Ctrl-A X quits QEMU");
        loop {
            proc::sleep_ticks(u64::from(TICK_HZ) * 3600);
        }
    }
}

/// Whether the command line leaves speculation on: `spec=off` before `--`
/// turns it off.
fn spec_enabled(line: &str) -> bool {
    !line
        .split_whitespace()
        .take_while(|w| *w != "--")
        .any(|w| w == "spec=off")
}

/// One line of speculation counters, after the program ran.
#[cfg(not(feature = "test-boot"))]
fn print_spec_stats() {
    if !spec::enabled() {
        return;
    }
    let s = spec::stats();
    println!(
        "jako: speculation: {} traced, {} admitted, {} speculated, {} served, {} fell back ({} stale), {} aborted",
        s.traced,
        s.engine.admitted,
        s.speculated,
        s.served,
        s.fell_back,
        s.fell_back_stale,
        s.engine.aborted
    );
}

/// The governor budget per period: `spec_budget=N` before `--` (default
/// 1000).
fn spec_budget(line: &str) -> u32 {
    line.split_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix("spec_budget=")?.parse().ok())
        .unwrap_or(1_000)
}

/// The first program when the command line names none.
#[cfg(not(feature = "test-boot"))]
const DEFAULT_PROGRAM: &str = "/bin/hello.wasm";

/// The kernel command line:
/// `[jako.exit] [spec=on|off] [spec_budget=N] [--] [PROGRAM ARGS...]`.
///
/// - `PROGRAM` is a path in the initramfs. A `.wasm` module runs under
///   `/sbin/wasmrt`; anything else is loaded as a native ELF.
/// - `jako.exit` powers QEMU off when the program ends, with a success
///   status only if it exited with 0 (for scripts; `cargo xtask run --exit`).
#[cfg(not(feature = "test-boot"))]
struct Cmdline<'a> {
    exit: bool,
    program: &'a str,
    args: &'a str,
}

#[cfg(not(feature = "test-boot"))]
fn parse_cmdline(line: &str) -> Cmdline<'_> {
    let mut rest = line.trim();
    let mut exit = false;
    loop {
        let (word, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        match word {
            "jako.exit" => exit = true,
            "spec=on" | "spec=off" => {}
            w if w.starts_with("spec_budget=") => {}
            "--" => {
                rest = tail.trim_start();
                break;
            }
            _ => break,
        }
        rest = tail.trim_start();
    }
    let (program, args) = rest.split_once(' ').unwrap_or((rest, ""));
    Cmdline {
        exit,
        program: if program.is_empty() {
            DEFAULT_PROGRAM
        } else {
            program
        },
        args: args.trim(),
    }
}

/// Run the program the command line names (default `/bin/hello.wasm`) to
/// completion. This is a stand-in for a real init process. Returns the
/// command line and the exit reason, if the program ran.
#[cfg(not(feature = "test-boot"))]
fn run_first_program() -> (Cmdline<'static>, Option<proc::ExitReason>) {
    let cmd = parse_cmdline(arch::boot::cmdline());
    let (image_path, args) = if cmd.program.ends_with(".wasm") {
        let args = if cmd.args.is_empty() {
            alloc::string::String::from(cmd.program)
        } else {
            alloc::format!("{} {}", cmd.program, cmd.args)
        };
        ("/sbin/wasmrt", args)
    } else {
        (cmd.program, alloc::string::String::from(cmd.args))
    };
    println!("jako: running {} {}", image_path, args);
    let Some(image) = vfs::read_file(image_path) else {
        println!("jako: no {image_path} in the initramfs");
        return (cmd, None);
    };
    let id = match proc::spawn_elf(image, &args, jako_core::sched::Class::Normal) {
        Ok(id) => id,
        Err(e) => {
            println!("jako: starting {image_path} failed: {e:?}");
            return (cmd, None);
        }
    };
    loop {
        if let Some((reason, _)) = proc::with_process(id, |p| p.exit).flatten() {
            println!("jako: {image_path} {args}: {reason:?}");
            let _ = proc::collect(id);
            return (cmd, Some(reason));
        }
        proc::sleep_ticks(10);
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
