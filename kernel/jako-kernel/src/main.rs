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
mod blk;
mod bootdisk;
mod clock;
mod data;
mod demo;
mod desktop;
mod display;
mod docs;
mod hw;
mod input;
mod install;
mod linux;
mod namespace;
mod pipe;
// Until M3 boots a first user program, only the boot tests spawn processes.
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
mod proc;
mod procfs;
mod rng;
mod spec;
mod storage;
mod syscall;
#[cfg(feature = "test-boot")]
mod tests;
mod undo;
mod upgrade;
mod usb;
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
    hw::set_boot(&info);
    match clock::init() {
        Some(t) => println!("jako: RTC: {t} s since the epoch"),
        None => println!("jako: RTC unreadable: wall-clock time counts from boot"),
    }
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
    match blk::init(blk::Model::from_cmdline(arch::boot::cmdline())) {
        Ok(infos) => {
            hw::set_disks(infos.iter().map(|i| (i.kind, i.bytes)).collect());
            for (disk, info) in infos.iter().enumerate() {
                match info.model {
                    Some(m) => println!(
                        "jako: {} disk {disk}: {} KiB, slow-media model {} MB/s, {} us",
                        info.kind,
                        info.bytes >> 10,
                        m.bytes_per_s / 1_000_000,
                        m.latency_ns / 1_000
                    ),
                    None => println!("jako: {} disk {disk}: {} KiB", info.kind, info.bytes >> 10),
                }
                // A disk's role comes from what is on it. A GPT with an
                // EFI system partition is the boot disk (M12): its ESP
                // holds the generations, its JakoFS partition (formatted
                // when blank: the type says it is ours) is `/cfg` and
                // `/data`. A JakoFS superblock is a data disk (M11);
                // anything else is the document image.
                if let Some(layout) = bootdisk::probe(disk) {
                    match bootdisk::attach(disk, &layout) {
                        Ok(r) => println!("jako: boot disk {disk}: {r}"),
                        Err(e) => println!("jako: boot disk {disk}: ESP not readable: {e:?}"),
                    }
                    if let Some(p) = &layout.data {
                        let region = data::Region {
                            disk,
                            base: p.first * jako_disk::SECTOR as u64,
                            bytes: p.sectors() * jako_disk::SECTOR as u64,
                        };
                        match data::attach(region) {
                            Ok(r) => println!("jako: data partition: {r}"),
                            Err(e) => println!("jako: data partition not mounted: {e:?}"),
                        }
                    }
                    continue;
                }
                let Some(whole) = data::Region::whole(disk) else {
                    continue;
                };
                if data::is_jakofs(whole) || (data::format_requested() && data::is_blank(whole)) {
                    match data::attach(whole) {
                        Ok(r) => println!("jako: data disk {disk}: {r}"),
                        Err(e) => println!("jako: data disk {disk} not mounted: {e:?}"),
                    }
                    continue;
                }
                // An update bundle (M12): a tar whose first entry says so.
                if upgrade::probe_bundle(disk) {
                    println!("jako: update bundle on disk {disk}");
                    continue;
                }
                match docs::mount(disk) {
                    Ok(n) => println!("jako: /docs mounted from disk {disk} ({n} inodes)"),
                    Err(e) => println!("jako: /docs not mounted: {e:?}"),
                }
            }
        }
        Err(blk::BlkError::NoDevice) => {}
        Err(e) => println!("jako: virtio-blk: {e:?}"),
    }
    // Finish or roll back an upgrade (M12); may reboot.
    if let Some(line) = upgrade::on_boot() {
        println!("jako: upgrade: {line}");
    }
    if hw::i8042() {
        match input::init_ps2() {
            Ok(()) => println!("jako: PS/2 keyboard and mouse on interrupts"),
            Err(e) => println!("jako: PS/2 polled ({e})"),
        }
    } else {
        println!("jako: no PS/2 controller (FADT)");
    }
    let hids = usb::init();
    if hids > 0 {
        println!("jako: USB: {hids} HID device(s)");
    }
    let (w, h, real) = display::init();
    println!(
        "jako: display {w}x{h}{}",
        if real {
            ""
        } else {
            " (in memory: no framebuffer)"
        }
    );
    if let Some(mib) = undo_budget(arch::boot::cmdline()) {
        undo::set_budget(mib << 20);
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
    print!(
        "jako: {cpus} CPU(s) online, {}",
        if arch::smp::x2apic() {
            "x2APIC"
        } else {
            "xAPIC"
        }
    );
    for cpu in 0..cpus {
        if let Some(s) = arch::smp::sibling(cpu)
            && cpu < s
        {
            print!(", SMT {cpu}+{s}");
        }
    }
    println!();
    // The hardware report (M13a), also what Settings shows.
    for l in hw::report().lines() {
        println!("jako: hw: {l}");
    }

    #[cfg(feature = "test-boot")]
    tests::run();

    #[cfg(not(feature = "test-boot"))]
    {
        arch::timer::start_periodic(TICK_HZ);
        arch::cpu::enable_interrupts();
        println!("jako: scheduler running at {TICK_HZ} Hz");
        data::start();
        // A trial boot decides (M12), then a pending bundle is staged.
        upgrade::check_trial();
        match upgrade::stage() {
            Ok(true) => upgrade::reboot(),
            Ok(false) => {}
            Err(e) => println!("jako: upgrade: not staged: {e}"),
        }
        if has_flag(arch::boot::cmdline(), "jako.desktop") {
            run_desktop();
        }
        if let Some(name) = cmdline_value(arch::boot::cmdline(), "jako.demo=") {
            let limit =
                cmdline_value(arch::boot::cmdline(), "jako.sessions=").and_then(|v| v.parse().ok());
            let ok = demo::run(name, limit);
            arch::qemu::exit(if ok {
                arch::qemu::ExitCode::Success
            } else {
                arch::qemu::ExitCode::Failure
            });
        }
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

/// Whether the bare option `flag` appears before `--`.
#[cfg(not(feature = "test-boot"))]
fn has_flag(line: &str, flag: &str) -> bool {
    line.split_whitespace()
        .take_while(|w| *w != "--")
        .any(|w| w == flag)
}

/// The undo memory budget in MiB: `undo_budget=N` before `--`.
fn undo_budget(line: &str) -> Option<u64> {
    line.split_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix("undo_budget=")?.parse().ok())
}

/// `jako.desktop`: the compositor and its clients (M8c). Every key is an
/// undo step; F12 goes back one. Runs until QEMU is closed.
#[cfg(not(feature = "test-boot"))]
fn run_desktop() -> ! {
    let theme = arch::boot::cmdline()
        .split_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix("theme="));
    match desktop::start_with(theme) {
        Ok(_) => println!(
            "jako: desktop running (Tab: next window, F12: undo one step, budget {} MiB)",
            undo::budget() >> 20
        ),
        Err(e) => println!("jako: desktop failed to start: {e:?}"),
    }
    loop {
        proc::sleep_ticks(u64::from(TICK_HZ) * 3600);
    }
}

/// The value of option `key` (`key` ends with `=`) before `--`.
fn cmdline_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    line.split_whitespace()
        .take_while(|w| *w != "--")
        .find_map(|w| w.strip_prefix(key))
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
///   `/sbin/wasmrt`; a branded ELF runs as a native Jako program, and any
///   other static ELF under the Linux personality (ADR-0034).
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
            "jako.desktop" => {}
            w if w.starts_with("spec_budget=")
                || w.starts_with("undo_budget=")
                || w.starts_with("theme=")
                || w.starts_with("blk_model=")
                || w.starts_with("jako.demo=")
                || w.starts_with("jako.sessions=") => {}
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
    let id = match proc::spawn_program(image_path, &args, jako_core::sched::Class::Normal) {
        Ok(id) => id,
        Err(proc::SpawnError::NotFound) => {
            println!("jako: no {image_path} in the initramfs");
            return (cmd, None);
        }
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

/// A run ended well: report success to QEMU, unless the command line asks
/// to end through the firmware instead (M13a, `cargo xtask test-hw`):
/// `jako.end=off` powers off through ACPI S5, `jako.end=reboot` resets
/// through the FADT's reset register. Either is checked by QEMU exiting
/// on its own (`-no-reboot`), with no debug-exit device attached.
pub fn end_ok() -> ! {
    match cmdline_value(arch::boot::cmdline(), "jako.end=") {
        Some("off") => {
            println!("jako: powering off through ACPI");
            arch::power::power_off();
            println!("jako: ACPI power-off failed");
            arch::qemu::exit(arch::qemu::ExitCode::Failure)
        }
        Some("reboot") => {
            println!("jako: resetting through ACPI");
            arch::power::reboot()
        }
        _ => arch::qemu::exit(arch::qemu::ExitCode::Success),
    }
}

/// Turn the machine off (Ctrl+Alt+Delete): QEMU's debug exit when it is
/// there, then ACPI S5, then halt.
pub fn power_off() -> ! {
    arch::qemu::signal(arch::qemu::ExitCode::Success);
    arch::power::power_off();
    println!("jako: ACPI power-off failed: halting");
    arch::cpu::halt_forever()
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
