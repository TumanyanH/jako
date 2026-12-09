// SPDX-License-Identifier: GPL-2.0-only
//! Writing a whole Jako disk (M12a's `cargo xtask disk`, M13b's
//! installer): one layout, the same code on the host and in the kernel.
//!
//! - GPT with a protective MBR; partition 1 is the BIOS boot partition in
//!   the gap before 1 MiB, for Limine's BIOS stage 2; partition 2 the EFI
//!   system partition (FAT32, [`ESP_MIB`]); partition 3 JakoFS for the
//!   rest (or `data_mib`), left blank: the kernel formats a blank
//!   partition of Jako's type on first boot.
//! - The ESP holds Limine for UEFI (`BOOTX64.EFI`, and `BOOTIA32.EFI` for
//!   32-bit UEFI when given) and BIOS (`limine-bios.sys`), `limine.conf`
//!   in the slot layout of [`crate::boot`], and generation 1.
//! - Limine's BIOS stage is either installed afterwards by the host's
//!   `limine bios-install`, or written from a [`BiosStage`]: the boot code
//!   and stage 2 that `bios-install` produced for this same layout (they
//!   name stage 2's sectors, which are the same on every disk written
//!   here).

use crate::{Blocks, Error, Part, SECTOR, boot, fat, gpt};
use alloc::format;
use alloc::string::String;
use alloc::vec;

/// Size of the EFI system partition: room for [`boot::SLOTS`] debug
/// generations (a kernel and an initramfs each).
pub const ESP_MIB: u64 = 512;
/// Where the ESP starts (1 MiB in; the BIOS stage goes before it).
pub const ESP_START: u64 = 2048;
/// The smallest disk the installer takes.
pub const MIN_DISK_MIB: u64 = ESP_MIB + 64 + 2;

/// Limine's BIOS stage for this layout.
#[derive(Debug, Clone, Copy)]
pub struct BiosStage<'a> {
    /// The MBR's first 440 bytes (boot code with stage 2's location).
    pub boot_code: &'a [u8],
    /// Stage 2, from [`gpt::FIRST_USABLE`] on.
    pub stage2: &'a [u8],
}

/// What goes on the disk.
#[derive(Debug, Clone, Copy)]
pub struct Files<'a> {
    /// Limine for 64-bit UEFI.
    pub bootx64: &'a [u8],
    /// Limine for 32-bit UEFI, if it is to be there.
    pub bootia32: Option<&'a [u8]>,
    /// Limine's BIOS stage 3.
    pub limine_bios_sys: &'a [u8],
    /// Generation 1's kernel.
    pub kernel: &'a [u8],
    /// Generation 1's initramfs.
    pub initramfs: &'a [u8],
    /// Its command line (`gen=1` is put first).
    pub cmdline: &'a str,
    /// The BIOS stage, if it is written here.
    pub bios: Option<BiosStage<'a>>,
}

/// The GUIDs to use: the disk's and its three partitions'.
#[derive(Debug, Clone, Copy)]
pub struct Ids {
    /// The disk.
    pub disk: gpt::Guid,
    /// BIOS boot, ESP, JakoFS.
    pub parts: [gpt::Guid; 3],
}

impl Ids {
    /// Fixed ids (reproducible images).
    pub const FIXED: Ids = Ids {
        disk: gpt::Guid::new(0x4A41_4B4F, 0x4449, 0x534B, [0x80, 0, 0, 0, 0, 0, 0, 0]),
        parts: [
            gpt::Guid::new(0x4A41_4B4F, 0x4249, 0x4F53, [0x80, 0, 0, 0, 0, 0, 0, 3]),
            gpt::Guid::new(0x4A41_4B4F, 0x4553, 0x5031, [0x80, 0, 0, 0, 0, 0, 0, 1]),
            gpt::Guid::new(0x4A41_4B4F, 0x4441, 0x5431, [0x80, 0, 0, 0, 0, 0, 0, 2]),
        ],
    };

    /// Ids from 64 random bytes (version 4 GUIDs).
    pub fn random(r: &[u8; 64]) -> Ids {
        let g = |i: usize| {
            let mut b = [0u8; 16];
            b.copy_from_slice(&r[16 * i..16 * i + 16]);
            b[7] = (b[7] & 0x0F) | 0x40;
            b[8] = (b[8] & 0x3F) | 0x80;
            gpt::Guid(b)
        };
        Ids {
            disk: g(0),
            parts: [g(1), g(2), g(3)],
        }
    }
}

/// Sectors a disk needs for an ESP and `data_mib` of JakoFS.
pub fn sectors_for(data_mib: u64) -> u64 {
    ESP_START + (ESP_MIB + data_mib) * 2048 + 2048
}

/// Write the whole disk. `data_mib` limits the JakoFS partition (0: the
/// rest of the disk). Returns the JakoFS partition.
pub fn write(
    dev: &mut (impl Blocks + ?Sized),
    files: &Files<'_>,
    ids: Ids,
    data_mib: u64,
    progress: &mut dyn FnMut(&str),
) -> Result<gpt::Partition, Error> {
    let n = dev.sectors();
    if n < MIN_DISK_MIB * 2048 {
        return Err(Error::Invalid);
    }
    let esp = gpt::Partition {
        kind: gpt::ESP,
        id: ids.parts[1],
        first: ESP_START,
        last: ESP_START + ESP_MIB * 2048 - 1,
        name: String::from("Jako boot"),
    };
    let last = if data_mib == 0 {
        // Whole MiBs, so the partition ends aligned.
        let end = gpt::last_usable(n) + 1;
        (end - (end - (esp.last + 1)) % 2048) - 1
    } else {
        esp.last + data_mib * 2048
    };
    let data = gpt::Partition {
        kind: gpt::JAKOFS,
        id: ids.parts[2],
        first: esp.last + 1,
        last,
        name: String::from("Jako data"),
    };
    let bios = gpt::Partition {
        kind: gpt::BIOS_BOOT,
        id: ids.parts[0],
        first: gpt::FIRST_USABLE,
        last: ESP_START - 1,
        name: String::from("BIOS boot"),
    };
    progress("partition table");
    // Blank the start of the data partition: whatever was there before
    // must not look like a file system.
    let zero = vec![0u8; 64 * SECTOR];
    dev.write(data.first, &zero)?;
    gpt::write(dev, ids.disk, &[bios.clone(), esp.clone(), data.clone()])?;
    {
        progress("boot partition (FAT32)");
        let mut p = Part::new(dev, esp.first, esp.sectors())?;
        let serial =
            u32::from_le_bytes([ids.disk.0[0], ids.disk.0[1], ids.disk.0[2], ids.disk.0[3]]);
        fat::format(&mut p, "JAKO BOOT", serial, esp.first as u32)?;
        let mut fs = fat::Fat::mount(&mut p)?;
        fs.mkdir_all("/EFI/BOOT")?;
        fs.mkdir_all("/boot/limine")?;
        fs.mkdir_all(&boot::gen_dir(1))?;
        progress("boot loader");
        fs.write_file("/EFI/BOOT/BOOTX64.EFI", files.bootx64)?;
        if let Some(ia32) = files.bootia32 {
            fs.write_file("/EFI/BOOT/BOOTIA32.EFI", ia32)?;
        }
        fs.write_file("/boot/limine/limine-bios.sys", files.limine_bios_sys)?;
        progress("kernel");
        fs.write_file(&boot::kernel_path(1), files.kernel)?;
        progress("system image");
        fs.write_file(&boot::initramfs_path(1), files.initramfs)?;
        let cmdline = format!("gen=1 {}", files.cmdline);
        let manifest = boot::Manifest::of(1, cmdline.trim(), files.kernel, files.initramfs);
        fs.write_file(&boot::manifest_path(1), manifest.encode().as_bytes())?;
        let slot = boot::Slot {
            generation: 1,
            cmdline: String::from(cmdline.trim()),
        };
        let conf = boot::conf(1, 2, &[Some(slot), None, None])?;
        fs.write_file(boot::CONF, &conf)?;
    }
    if let Some(b) = files.bios {
        progress("BIOS boot code");
        if b.boot_code.len() != 440 || b.stage2.len() as u64 > (bios.sectors()) * SECTOR as u64 {
            return Err(Error::Invalid);
        }
        let mut mbr = vec![0u8; SECTOR];
        dev.read(0, &mut mbr)?;
        mbr[..440].copy_from_slice(b.boot_code);
        // The whole partition, so nothing left from before follows stage 2.
        let mut stage2 = b.stage2.to_vec();
        stage2.resize(bios.sectors() as usize * SECTOR, 0);
        dev.write(bios.first, &stage2)?;
        dev.write(0, &mbr)?;
    }
    Ok(data)
}
