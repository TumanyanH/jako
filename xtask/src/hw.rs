// SPDX-License-Identifier: GPL-2.0-only
//! `cargo xtask test-hw` (M13a): the QEMU hardware matrix; and
//! `cargo xtask test-install` (M13b).
//!
//! Each case builds a machine (chipset, firmware, CPUs, the bus of the
//! data disk, PS/2 or USB input) and boots the test kernel on it with:
//! - the M11 data-disk tests, so the disk is formatted, written, synced
//!   and read back through that bus's driver;
//! - `m13a_hardware_matches_the_machine` with `hw.expect=...`, what the
//!   kernel must find;
//! - `jako.end=off` or `jako.end=reboot`: the run ends through ACPI (S5
//!   or the reset register), and **no `isa-debug-exit` device is
//!   attached**, so QEMU exiting on its own (with `-no-reboot`) is the
//!   proof that power-off or reset worked.

use crate::{Firmware, Opts, Result, build_iso, copy, env_or, root, strip_ansi};
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// The bus the data disk is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Bus {
    Virtio,
    Ahci,
    Nvme,
}

struct Case {
    name: &'static str,
    /// Extra kernel command-line words.
    args: &'static str,
    /// `pc` (i440fx) or `q35`, with options.
    machine: &'static str,
    firmware: Firmware,
    smp: &'static str,
    kvm: bool,
    disk: Bus,
    usb: bool,
    end: &'static str,
    expect: &'static str,
}

const CASES: &[Case] = &[
    Case {
        args: "",
        name: "pc-bios-virtio-ps2",
        machine: "pc",
        firmware: Firmware::Bios,
        smp: "1",
        kvm: true,
        disk: Bus::Virtio,
        usb: false,
        end: "off",
        expect: "x2apic+cpus=1+disk=virtio+ps2=1+s5",
    },
    Case {
        args: "",
        name: "q35-uefi-ahci-usb-no-i8042-smp8",
        machine: "q35,i8042=off",
        firmware: Firmware::Uefi,
        smp: "8",
        kvm: true,
        disk: Bus::Ahci,
        usb: true,
        end: "reboot",
        expect: "x2apic+cpus=8+disk=ahci+ps2=0+usb-kbd+usb-mouse+s5+reset",
    },
    Case {
        args: "tsc=hpet",
        name: "q35-uefi-nvme-smp4-hpet",
        machine: "q35",
        firmware: Firmware::Uefi,
        smp: "4",
        kvm: true,
        disk: Bus::Nvme,
        usb: false,
        end: "off",
        expect: "x2apic+cpus=4+disk=nvme+ps2=1+s5+reset",
    },
    Case {
        args: "",
        name: "q35-bios-nvme-usb-no-i8042",
        machine: "q35,i8042=off",
        firmware: Firmware::Bios,
        smp: "8",
        kvm: true,
        disk: Bus::Nvme,
        usb: true,
        end: "reboot",
        expect: "x2apic+cpus=8+disk=nvme+ps2=0+usb-kbd+usb-mouse+reset",
    },
    Case {
        args: "",
        name: "pc-uefi-ahci-usb",
        machine: "pc",
        firmware: Firmware::Uefi,
        smp: "1",
        kvm: true,
        disk: Bus::Ahci,
        usb: true,
        end: "off",
        expect: "cpus=1+disk=ahci+usb-kbd+usb-mouse+s5",
    },
    Case {
        args: "",
        name: "q35-bios-ahci-tcg-xapic",
        machine: "q35",
        firmware: Firmware::Bios,
        smp: "2",
        kvm: false,
        disk: Bus::Ahci,
        usb: false,
        end: "off",
        expect: "xapic+cpus=2+disk=ahci+s5",
    },
];

const TIMEOUT: Duration = Duration::from_secs(300);

fn disk_args(bus: Bus, machine: &str, image: &Path) -> Vec<String> {
    let drive = format!("file={},if=none,id=data,format=raw", image.display());
    let dev = match bus {
        Bus::Virtio => String::from("virtio-blk-pci,drive=data,disable-modern=on"),
        // q35 has an AHCI controller built in (the CD is on its port 2).
        Bus::Ahci if machine.starts_with("q35") => String::from("ide-hd,drive=data,bus=ide.4"),
        Bus::Ahci => String::from("ahci,id=ahci0 -device ide-hd,drive=data,bus=ahci0.0"),
        Bus::Nvme => String::from("nvme,serial=jako0,drive=data"),
    };
    let mut out = vec![String::from("-drive"), drive];
    for (i, part) in dev.split(" -device ").enumerate() {
        let _ = i;
        out.push(String::from("-device"));
        out.push(part.to_string());
    }
    out
}

/// One QEMU run with no debug-exit device: it must end on its own.
struct Boot<'a> {
    machine: &'a str,
    firmware: Firmware,
    smp: &'a str,
    mem: &'a str,
    kvm: bool,
    cdrom: Option<&'a Path>,
    disk: Bus,
    image: &'a Path,
    usb: bool,
    /// Name for the log and the UEFI variables.
    name: String,
}

/// Run `b`; returns the serial output, or why it failed.
fn boot(b: &Boot<'_>) -> Result<String> {
    let build = root().join("build");
    let log = build.join(format!("{}.log", b.name));
    let mut cmd = Command::new(env_or("JAKO_QEMU", "qemu-system-x86_64"));
    cmd.args(["-M", b.machine, "-m", b.mem, "-smp", b.smp])
        .args(["-serial", "stdio", "-no-reboot", "-display", "none"]);
    if let Some(iso) = b.cdrom {
        cmd.arg("-cdrom").arg(iso);
    }
    if b.kvm {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    }
    if b.firmware == Firmware::Uefi {
        let ovmf = std::path::PathBuf::from(env_or("JAKO_OVMF_DIR", "/usr/share/edk2/x64"));
        let vars = build.join(format!("{}-vars.fd", b.name));
        copy(&ovmf.join("OVMF_VARS.4m.fd"), &vars)?;
        cmd.arg("-drive")
            .arg(format!(
                "if=pflash,format=raw,readonly=on,file={}",
                ovmf.join("OVMF_CODE.4m.fd").display()
            ))
            .arg("-drive")
            .arg(format!("if=pflash,format=raw,file={}", vars.display()));
    }
    cmd.args(disk_args(b.disk, b.machine, b.image));
    if b.usb {
        cmd.args(["-device", "qemu-xhci,id=xhci"])
            .args(["-device", "usb-kbd,bus=xhci.0"])
            .args(["-device", "usb-mouse,bus=xhci.0"]);
    }
    let out = fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;
    let start = Instant::now();
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(s) => break Some(s),
            None if start.elapsed() > TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };
    let serial = strip_ansi(&String::from_utf8_lossy(
        &fs::read(&log).unwrap_or_default(),
    ));
    let passed = serial.lines().any(|l| {
        let l = l.trim_end_matches('\r');
        l.starts_with("jako: all ") && l.ends_with(" tests passed")
    });
    match status {
        None => Err(format!(
            "timed out after {}s (see {})",
            TIMEOUT.as_secs(),
            log.display()
        )),
        Some(s) if !s.success() => Err(format!("QEMU exited with {s} (see {})", log.display())),
        Some(_) if !passed => Err(format!("the tests did not pass (see {})", log.display())),
        Some(_) => Ok(serial),
    }
}

fn run_case(opts: &Opts, c: &Case) -> Result<()> {
    let mut o = opts.clone();
    o.kernel_args
        .push(String::from("test=m11_sync,m11_an,m13a"));
    o.kernel_args.push(format!("jako.end={}", c.end));
    o.kernel_args.push(format!("hw.expect={}", c.expect));
    o.kernel_args
        .extend(c.args.split_whitespace().map(String::from));
    let iso = build_iso(&o, true)?;
    let data = root().join("build").join(format!("hw-{}.img", c.name));
    fs::File::create(&data)
        .and_then(|f| f.set_len(32 << 20))
        .map_err(|e| format!("{}: {e}", data.display()))?;
    let start = Instant::now();
    let serial = boot(&Boot {
        machine: c.machine,
        firmware: c.firmware,
        smp: c.smp,
        mem: "1G",
        kvm: c.kvm,
        cdrom: Some(&iso),
        disk: c.disk,
        image: &data,
        usb: c.usb,
        name: format!("hw-{}", c.name),
    })?;
    let ended = match c.end {
        "off" => "jako: powering off through ACPI",
        _ => "jako: resetting through ACPI",
    };
    if !serial.contains(ended) {
        return Err(format!("no `{ended}` (see build/hw-{}.log)", c.name));
    }
    let report: Vec<&str> = serial
        .lines()
        .filter(|l| l.starts_with("jako: hw: "))
        .collect();
    println!(
        "test-hw {}: PASS ({:.1}s)\n    {}",
        c.name,
        start.elapsed().as_secs_f32(),
        report.join("\n    ")
    );
    Ok(())
}

/// `cargo xtask test-hw [NAME...]`: every case, or the named ones.
pub fn test_hw(opts: &Opts) -> Result {
    let mut failures = Vec::new();
    for c in CASES {
        if !opts.positional.is_empty()
            && !opts.positional.iter().any(|p| c.name.contains(p.as_str()))
        {
            continue;
        }
        if c.kvm && fs::File::open("/dev/kvm").is_err() {
            println!("test-hw {}: SKIP (no /dev/kvm)", c.name);
            continue;
        }
        if let Err(e) = run_case(opts, c) {
            println!("test-hw {}: FAIL: {e}", c.name);
            failures.push(format!("{}: {e}", c.name));
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

/// One `test-install` case: where the installer runs and the disk's bus.
struct Install {
    name: &'static str,
    machine: &'static str,
    firmware: Firmware,
    disk: Bus,
}

const INSTALLS: &[Install] = &[
    Install {
        name: "bios-virtio",
        machine: "pc",
        firmware: Firmware::Bios,
        disk: Bus::Virtio,
    },
    Install {
        name: "bios-ahci",
        machine: "q35",
        firmware: Firmware::Bios,
        disk: Bus::Ahci,
    },
    Install {
        name: "bios-nvme",
        machine: "q35",
        firmware: Firmware::Bios,
        disk: Bus::Nvme,
    },
    Install {
        name: "uefi-virtio",
        machine: "q35",
        firmware: Firmware::Uefi,
        disk: Bus::Virtio,
    },
    Install {
        name: "uefi-ahci",
        machine: "q35",
        firmware: Firmware::Uefi,
        disk: Bus::Ahci,
    },
    Install {
        name: "uefi-nvme",
        machine: "pc",
        firmware: Firmware::Uefi,
        disk: Bus::Nvme,
    },
];

/// The installed disk's size (sparse).
const INSTALL_DISK: u64 = 8 << 30;

/// `cargo xtask test-install [NAME...]` (M13b): for each case, three
/// boots, each ending through ACPI power-off:
/// 1. the installer ISO with one empty 8 GiB disk: `jako.install` and
///    `m13b_install_writes_a_disk_that_boots` install Jako on it;
/// 2. **only the disk**, same firmware: the installed system is the boot
///    disk running generation 1, and `m11_data_survives_a_reboot` writes
///    to `/data`;
/// 3. only the disk, **the other firmware** (a disk installed under BIOS
///    boots under OVMF, and the reverse): the `/data` files are there.
pub fn test_install(opts: &Opts) -> Result {
    if fs::File::open("/dev/kvm").is_err() {
        return Err(String::from("test-install needs /dev/kvm"));
    }
    let mut o = opts.clone();
    o.kernel_args.extend(
        [
            "jako.install",
            "test=m13b",
            "install.test=m13b,m11_data",
            "jako.end=off",
        ]
        .map(String::from),
    );
    let iso = build_iso(&o, true)?;
    let mut failures = Vec::new();
    for c in INSTALLS {
        if !opts.positional.is_empty()
            && !opts.positional.iter().any(|p| c.name.contains(p.as_str()))
        {
            continue;
        }
        let start = Instant::now();
        let r = (|| -> Result {
            let image = root().join("build").join(format!("install-{}.img", c.name));
            let _ = fs::remove_file(&image);
            fs::File::create(&image)
                .and_then(|f| f.set_len(INSTALL_DISK))
                .map_err(|e| format!("{}: {e}", image.display()))?;
            let other = match c.firmware {
                Firmware::Bios => Firmware::Uefi,
                Firmware::Uefi => Firmware::Bios,
            };
            let steps = [
                (
                    "install",
                    Some(iso.as_path()),
                    c.firmware,
                    "m13b: installed on disk",
                ),
                ("first boot", None, c.firmware, "m11: phase 1 written"),
                ("other firmware", None, other, "m11: phase 2 verified"),
            ];
            for (i, (what, cdrom, firmware, want)) in steps.into_iter().enumerate() {
                let serial = boot(&Boot {
                    machine: c.machine,
                    firmware,
                    smp: "2",
                    mem: "2G",
                    kvm: true,
                    cdrom,
                    disk: c.disk,
                    image: &image,
                    usb: false,
                    name: format!("install-{}-{}", c.name, i + 1),
                })
                .map_err(|e| format!("{what}: {e}"))?;
                if !serial.contains(want) {
                    return Err(format!(
                        "{what}: no `{want}` (see build/install-{}-{}.log)",
                        c.name,
                        i + 1
                    ));
                }
                if cdrom.is_none()
                    && !serial.contains("m13b: installed system running generation 1")
                {
                    return Err(format!("{what}: not the installed system"));
                }
            }
            let _ = fs::remove_file(&image);
            Ok(())
        })();
        match r {
            Ok(()) => println!(
                "test-install {}: PASS ({:.1}s)",
                c.name,
                start.elapsed().as_secs_f32()
            ),
            Err(e) => {
                println!("test-install {}: FAIL: {e}", c.name);
                failures.push(format!("{}: {e}", c.name));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}
