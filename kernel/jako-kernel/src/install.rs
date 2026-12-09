// SPDX-License-Identifier: GPL-2.0-only
//! The installer (M13b, ADR-0052): writes a whole disk with
//! `jako_disk::install`, from what the live system was booted with (the
//! kernel file and the initramfs module, which hold everything; no USB
//! storage driver is needed) and the boot loader files under `/install`
//! in the image.

use crate::bootdisk::Sectors;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use jako_disk::install::{self, BiosStage, Files, Ids};
use jako_disk::{Blocks, SECTOR};

/// A disk the installer can write.
#[derive(Debug, Clone)]
pub struct Target {
    /// The disk number.
    pub disk: usize,
    /// `"virtio"`, `"ahci"` or `"nvme"`.
    pub kind: &'static str,
    /// Its size.
    pub bytes: u64,
    /// What is on it now (`"empty"`, `"Jako"`, `"GPT"`, `"MBR"`, `"data"`).
    pub holds: &'static str,
    /// Whether the running system uses it (never offered).
    pub in_use: bool,
}

/// `jako.install` is on the command line: the live installer's boot.
pub fn live() -> bool {
    crate::arch::boot::cmdline()
        .split_whitespace()
        .take_while(|w| *w != "--")
        .any(|w| w == "jako.install")
}

/// Every disk, with what it holds.
pub fn targets() -> Vec<Target> {
    let disks = crate::hw::disks();
    let mut out = Vec::new();
    for (disk, &(kind, bytes)) in disks.iter().enumerate() {
        let mut first = alloc::vec![0u8; 2 * SECTOR];
        let read = Sectors::whole(disk).is_some_and(|mut d| d.read(0, &mut first).is_ok());
        let holds = if !read {
            "unreadable"
        } else if crate::bootdisk::probe(disk)
            .is_some_and(|l| l.data.is_some() && l.esp.first == install::ESP_START)
        {
            "Jako"
        } else if first[SECTOR..SECTOR + 8] == *b"EFI PART" {
            "GPT"
        } else if first[510..512] == [0x55, 0xAA] {
            "MBR"
        } else if first.starts_with(jako_fs::jakofs::MAGIC) {
            "data"
        } else if first.iter().all(|&b| b == 0) {
            "empty"
        } else {
            "unknown"
        };
        let in_use = crate::bootdisk::disk() == Some(disk) || crate::data::disk() == Some(disk);
        out.push(Target {
            disk,
            kind,
            bytes,
            holds,
            in_use,
        });
    }
    out
}

/// The installer's list, one line per disk.
pub fn list() -> String {
    let mut s = String::new();
    for t in targets() {
        s.push_str(&format!(
            "disk {}: {} {} MiB, {}{}\n",
            t.disk,
            t.kind,
            t.bytes >> 20,
            t.holds,
            if t.in_use { " (in use)" } else { "" }
        ));
    }
    if s.is_empty() {
        s.push_str("no disks\n");
    }
    s
}

/// The installed system's command line: this one without `gen=`,
/// `jako.install` and `--` arguments, and with every `install.KEY=V`
/// taking the place of `KEY=...`.
pub fn installed_cmdline(live: &str) -> String {
    let words: Vec<&str> = live.split_whitespace().take_while(|w| *w != "--").collect();
    let over: Vec<&str> = words
        .iter()
        .filter_map(|w| w.strip_prefix("install."))
        .collect();
    let key = |w: &str| String::from(w.split('=').next().unwrap_or(""));
    let mut out: Vec<&str> = words
        .iter()
        .copied()
        .filter(|w| !w.starts_with("gen=") && *w != "jako.install" && !w.starts_with("install."))
        .filter(|w| !over.iter().any(|o| key(o) == key(w)))
        .collect();
    out.extend(over);
    out.join(" ")
}

fn image(path: &str) -> Result<&'static [u8], String> {
    crate::vfs::read_file(path).ok_or_else(|| format!("{path} is not in the system image"))
}

/// Install to `disk`, all of it. `progress` gets a line per step.
pub fn run(disk: usize, progress: &mut dyn FnMut(&str)) -> Result<(), String> {
    let t = targets()
        .into_iter()
        .find(|t| t.disk == disk)
        .ok_or_else(|| format!("no disk {disk}"))?;
    if t.in_use {
        return Err(format!("disk {disk} is in use by the running system"));
    }
    if t.bytes < install::MIN_DISK_MIB << 20 {
        return Err(format!(
            "disk {disk} is too small ({} MiB, at least {} MiB)",
            t.bytes >> 20,
            install::MIN_DISK_MIB
        ));
    }
    let kernel = crate::arch::boot::kernel_file().ok_or("the boot loader gave no kernel file")?;
    let initramfs = crate::arch::boot::module(crate::vfs::MODULE)
        .ok_or("no initramfs module")?
        .data;
    let cmdline = installed_cmdline(crate::arch::boot::cmdline());
    let files = Files {
        bootx64: image("install/BOOTX64.EFI")?,
        bootia32: crate::vfs::read_file("install/BOOTIA32.EFI"),
        limine_bios_sys: image("install/limine-bios.sys")?,
        kernel,
        initramfs,
        cmdline: &cmdline,
        bios: Some(BiosStage {
            boot_code: image("install/bios-code.bin")?,
            stage2: image("install/bios-stage2.bin")?,
        }),
    };
    let mut r = [0u8; 64];
    for c in r.chunks_mut(8) {
        c.copy_from_slice(&crate::rng::next().to_le_bytes());
    }
    let mut dev = Sectors::whole(disk).ok_or("out of memory")?;
    let data = install::write(&mut dev, &files, Ids::random(&r), 0, progress)
        .map_err(|e| format!("writing disk {disk}: {e:?}"))?;
    progress("flush");
    crate::blk::flush(disk).map_err(|e| format!("flush: {e:?}"))?;
    progress(&format!(
        "done: {} MiB for /cfg and /data",
        (data.sectors() * SECTOR as u64) >> 20
    ));
    Ok(())
}
