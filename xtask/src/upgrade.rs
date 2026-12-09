// SPDX-License-Identifier: GPL-2.0-only
//! `cargo xtask test-upgrade` (M12, ADR-0048): upgrades driven over many
//! boots of one disk, with the power cut at each durable step.
//!
//! Generation 1 is on a fresh boot disk; a bundle disk carries generation
//! 2 (the same test kernel with `gen=2`, or one told to fail its health
//! check). Each scenario boots the disk until the test kernel reports
//! `m12: settled` and checks which generation it settled on. A power cut
//! (QEMU status 37) clears the bundle's cut point, so the cut happens
//! once, and the disk is booted again; status 39 is the kernel asking to
//! reboot.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

use crate::{BOOT_TIMEOUT, Firmware, Opts, QEMU_FAILURE, QEMU_SUCCESS, Result, disk, root};

const POWER_CUT: i32 = 37;
const REBOOT: i32 = 39;
/// Boots one stage of a scenario may take.
const MAX_BOOTS: usize = 10;

/// One upgrade within a scenario: a bundle, where to cut the power, and
/// what the disk must settle on (`m12: settled: <want>`).
struct Stage {
    bundle: PathBuf,
    cut: u32,
    want: String,
}

struct Scenario {
    name: String,
    firmware: Firmware,
    stages: Vec<Stage>,
}

/// The steps a healthy upgrade goes through (`upgrade.rs` in the kernel):
/// 2–8 on the old generation, 9–12 on the trial. A cut after 9 or 10
/// interrupts the trial itself, which then counts as failed. Step 1 only
/// happens when every slot is taken (the chained scenario).
const HEALTHY_STEPS: std::ops::RangeInclusive<u32> = 2..=12;
/// The steps only a failed trial takes.
const FAILED_STEPS: std::ops::RangeInclusive<u32> = 13..=15;

const UPGRADED: &str = "generation 2, rolled back from 0";
/// Rolled back after the trial wrote to `/data` (which must stay).
const ROLLED_BACK: &str = "generation 1, rolled back from 2, trial data kept";
/// Rolled back after the trial died before writing anything.
const DIED_ON_TRIAL: &str = "generation 1, rolled back from 2, trial data none";

pub fn test_upgrade(opts: &Opts) -> Result {
    let mut o = opts.clone();
    o.tests = true;
    o.kernel_args.push(String::from("test=m12"));
    let base = root().join("build/m12-base.img");
    crate::build_boot_disk(&o, true, &base)?;
    let kernel = crate::build_kernel(&o, true)?;
    let initramfs = crate::build_initramfs(true, false)?;
    let cmdline = o.cmdline();
    let make = |name: &str, generation: u32, extra: &str| {
        disk::bundle(
            &root().join(format!("build/m12-{name}.img")),
            generation,
            &format!("{cmdline}{extra}"),
            &kernel,
            &initramfs,
            0,
        )
    };
    let good = make("bundle-2", 2, "")?;
    let bad = make("bundle-2-bad", 2, " m12.unhealthy")?;
    let gen3 = make("bundle-3", 3, "")?;
    let gen4 = make("bundle-4", 4, "")?;
    let one = |bundle: &PathBuf, cut, want: &str| {
        vec![Stage {
            bundle: bundle.clone(),
            cut,
            want: String::from(want),
        }]
    };

    let mut scenarios = Vec::new();
    for firmware in [Firmware::Bios, Firmware::Uefi] {
        scenarios.push(Scenario {
            name: format!("{firmware:?}: upgrade"),
            firmware,
            stages: one(&good, 0, UPGRADED),
        });
        scenarios.push(Scenario {
            name: format!("{firmware:?}: the trial fails its health check"),
            firmware,
            stages: one(&bad, 0, ROLLED_BACK),
        });
    }
    for cut in HEALTHY_STEPS {
        let want = if cut == 9 || cut == 10 {
            DIED_ON_TRIAL
        } else {
            UPGRADED
        };
        scenarios.push(Scenario {
            name: format!("Bios: upgrade, power cut after step {cut}"),
            firmware: Firmware::Bios,
            stages: one(&good, cut, want),
        });
    }
    for cut in FAILED_STEPS {
        scenarios.push(Scenario {
            name: format!("Bios: failed trial, power cut after step {cut}"),
            firmware: Firmware::Bios,
            stages: one(&bad, cut, ROLLED_BACK),
        });
    }
    // Three upgrades in a row: the last finds every slot taken, replaces
    // the oldest generation (step 1), and the power is cut right there.
    scenarios.push(Scenario {
        name: String::from(
            "Bios: 1 -> 2 -> 3 -> 4, the last replaces generation 1, cut after step 1",
        ),
        firmware: Firmware::Bios,
        stages: vec![
            Stage {
                bundle: good.clone(),
                cut: 0,
                want: String::from(UPGRADED),
            },
            Stage {
                bundle: gen3.clone(),
                cut: 0,
                want: String::from("generation 3, rolled back from 0"),
            },
            Stage {
                bundle: gen4.clone(),
                cut: 1,
                want: String::from("generation 4, rolled back from 0"),
            },
        ],
    });

    let work = root().join("build/m12-work.img");
    let mut failures = Vec::new();
    for s in &scenarios {
        copy_sparse(&base, &work)?;
        let t0 = Instant::now();
        match run_scenario(s, &work) {
            Ok(boots) => println!(
                "test-upgrade {}: PASS ({boots} boots, {:.1}s)",
                s.name,
                t0.elapsed().as_secs_f32()
            ),
            Err(e) => {
                println!("test-upgrade {}: FAIL: {e}", s.name);
                failures.push(format!("{}: {e}", s.name));
            }
        }
    }
    if failures.is_empty() {
        println!("test-upgrade: all {} scenarios pass", scenarios.len());
        Ok(())
    } else {
        Err(failures.join("; "))
    }
}

fn copy_sparse(from: &Path, to: &Path) -> Result {
    let st = Command::new("cp")
        .args(["--sparse=always", "--reflink=auto"])
        .arg(from)
        .arg(to)
        .status()
        .map_err(|e| format!("cp: {e}"))?;
    if st.success() {
        Ok(())
    } else {
        Err(format!("cp {} {} failed", from.display(), to.display()))
    }
}

/// Run every stage of `s` on `image`; returns the number of boots.
fn run_scenario(s: &Scenario, image: &Path) -> Result<usize> {
    let slug: String = s
        .name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let log_path: PathBuf = root().join(format!("build/m12-{slug}.log"));
    let at = |what: String| format!("{what} (log: {})", log_path.display());
    let mut log = String::new();
    let mut boots = 0;
    for (i, stage) in s.stages.iter().enumerate() {
        disk::set_cut(&stage.bundle, stage.cut)?;
        let mut cuts = 0;
        let settled = loop {
            if boots == MAX_BOOTS * s.stages.len() {
                return Err(at(format!(
                    "stage {}: not settled after {boots} boots",
                    i + 1
                )));
            }
            boots += 1;
            let (code, serial) = boot_once(image, &stage.bundle, s.firmware)?;
            log.push_str(&format!(
                "=== stage {}, boot {boots}: exit {code:?} ===\n{serial}\n",
                i + 1
            ));
            let _ = fs::write(&log_path, &log);
            match code {
                Some(POWER_CUT) => {
                    cuts += 1;
                    disk::set_cut(&stage.bundle, 0)?;
                }
                Some(REBOOT) | Some(0) => {}
                Some(QEMU_SUCCESS) => {
                    break serial
                        .lines()
                        .find_map(|l| {
                            l.split_once("m12: settled: ")
                                .map(|(_, r)| r.trim_end_matches('\r'))
                        })
                        .map(String::from)
                        .ok_or_else(|| at(String::from("no `m12: settled` line")))?;
                }
                Some(QEMU_FAILURE) => {
                    let failed: Vec<&str> =
                        serial.lines().filter(|l| l.contains("FAILED")).collect();
                    return Err(at(format!(
                        "boot {boots}: the kernel reported failure: {}",
                        failed.join(" | ")
                    )));
                }
                other => return Err(at(format!("boot {boots}: QEMU exited with {other:?}"))),
            }
        };
        if stage.cut != 0 && cuts != 1 {
            return Err(at(format!(
                "stage {}: the power was cut {cuts} times, expected once",
                i + 1
            )));
        }
        if settled != stage.want {
            return Err(at(format!(
                "stage {}: settled on `{settled}`, expected `{}`",
                i + 1,
                stage.want
            )));
        }
    }
    Ok(boots)
}

fn boot_once(image: &Path, bundle: &Path, firmware: Firmware) -> Result<(Option<i32>, String)> {
    let serial_path = root().join("build/m12-serial.log");
    let out =
        fs::File::create(&serial_path).map_err(|e| format!("{}: {e}", serial_path.display()))?;
    let mut cmd = crate::qemu(image, firmware, "1", "stdio")?;
    cmd.args(disk::bundle_args(bundle));
    if crate::kvm_usable() {
        cmd.args(["-accel", "kvm", "-cpu", "host"]);
    }
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot start QEMU: {e}"))?;
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child
            .try_wait()
            .map_err(|e| format!("waiting for QEMU: {e}"))?
        {
            break Some(st);
        }
        if start.elapsed() > BOOT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let serial = String::from_utf8_lossy(&fs::read(&serial_path).unwrap_or_default()).into_owned();
    match status {
        Some(st) => Ok((st.code(), serial)),
        None => Err(format!("timed out after {}s", BOOT_TIMEOUT.as_secs())),
    }
}
