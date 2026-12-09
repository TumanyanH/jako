// SPDX-License-Identifier: GPL-2.0-only
//! What this computer is (M13a): the hardware report, shown by
//! "This computer" in Settings and checked by `cargo xtask test-hw`.

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

struct Boot {
    firmware: arch::Firmware,
    memory: u64,
    tsc_hz: u64,
}

static BOOT: IrqSpinLock<Option<Boot>> = IrqSpinLock::new(None);
static DISKS: IrqSpinLock<Vec<(&'static str, u64)>> = IrqSpinLock::new(Vec::new());

/// Record what the boot loader said.
pub fn set_boot(info: &arch::BootInfo) {
    *BOOT.lock() = Some(Boot {
        firmware: info.firmware,
        memory: info.memory.usable_bytes,
        tsc_hz: info.tsc_hz,
    });
}

/// Record the disks found, in disk order: `(kind, bytes)`.
pub fn set_disks(disks: Vec<(&'static str, u64)>) {
    *DISKS.lock() = disks;
}

/// The disks: `(kind, bytes)`.
pub fn disks() -> Vec<(&'static str, u64)> {
    DISKS.lock().clone()
}

/// Whether the platform says it has a PS/2 controller (FADT; no FADT
/// counts as yes).
pub fn i8042() -> bool {
    arch::acpi::fadt().is_none_or(|f| f.i8042)
}

/// The report, one `key: value` per line.
pub fn report() -> String {
    let mut out = String::new();
    let mut line = |k: &str, v: String| {
        out.push_str(k);
        out.push_str(": ");
        out.push_str(&v);
        out.push('\n');
    };
    line("cpu", arch::cpu::brand());
    line(
        "cpus",
        format!(
            "{} ({})",
            arch::smp::cpu_count(),
            if arch::smp::x2apic() {
                "x2APIC"
            } else {
                "xAPIC"
            }
        ),
    );
    if let Some(b) = BOOT.lock().as_ref() {
        line("memory", format!("{} MiB", b.memory >> 20));
        line(
            "firmware",
            String::from(match b.firmware {
                arch::Firmware::Bios => "BIOS",
                arch::Firmware::Uefi => "UEFI",
                arch::Firmware::Unknown => "unknown",
            }),
        );
        line(
            "tsc",
            format!(
                "{} MHz (from {})",
                b.tsc_hz / 1_000_000,
                arch::timer::tsc_source()
            ),
        );
    }
    line(
        "acpi",
        format!(
            "{}, S5 {}, reset {}",
            if arch::acpi::fadt().is_some() {
                "FADT"
            } else {
                "no FADT"
            },
            if arch::power::s5().is_some() {
                "yes"
            } else {
                "no"
            },
            if arch::acpi::fadt().and_then(|f| f.reset).is_some() {
                "register"
            } else {
                "legacy"
            }
        ),
    );
    line("ps2", String::from(if i8042() { "yes" } else { "no" }));
    for (i, (kind, bytes)) in disks().iter().enumerate() {
        line(&format!("disk{i}"), format!("{kind}, {} MiB", bytes >> 20));
    }
    for (kind, name) in crate::usb::devices() {
        line("usb", format!("{kind} {name}"));
    }
    out
}
