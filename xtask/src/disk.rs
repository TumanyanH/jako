// SPDX-License-Identifier: GPL-2.0-only
//! `cargo xtask disk`: an installable Jako disk image (M12, ADR-0048).
//!
//! A GPT disk with:
//! - a BIOS boot partition in the gap before 1 MiB, for Limine's BIOS
//!   stage 2;
//! - an EFI system partition (FAT32, [`ESP_MIB`]): Limine for BIOS and
//!   UEFI, `limine.conf` in the slot layout of `jako_disk::boot`, and
//!   generation 1 in `/jako/gen-1/`;
//! - a JakoFS partition ([`DATA_MIB`]) for `/cfg` and `/data`, left blank:
//!   the kernel formats a blank partition of Jako's type on first boot.
//!
//! The FAT32 and GPT code is the kernel's own (`jako-disk`), so the image
//! is written exactly as an upgrade will later rewrite it. Limine's BIOS
//! stage is installed with `limine bios-install` at the end.

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use jako_disk::{Blocks, Part, SECTOR, boot, fat, gpt};

use crate::Result;

/// Size of the EFI system partition: room for [`boot::SLOTS`] debug
/// generations (a kernel and an initramfs each).
pub const ESP_MIB: u64 = 512;
/// Size of the JakoFS partition.
pub const DATA_MIB: u64 = 128;
/// Where the ESP starts (1 MiB in, the usual alignment; Limine's BIOS
/// stage goes in the gap before it).
const ESP_START: u64 = 2048;

/// A disk image file as a device.
struct FileDev {
    f: fs::File,
    sectors: u64,
}

impl Blocks for FileDev {
    fn read(&mut self, lba: u64, buf: &mut [u8]) -> std::result::Result<(), jako_disk::Error> {
        self.f
            .seek(SeekFrom::Start(lba * SECTOR as u64))
            .and_then(|_| self.f.read_exact(buf))
            .map_err(|_| jako_disk::Error::Io)
    }
    fn write(&mut self, lba: u64, buf: &[u8]) -> std::result::Result<(), jako_disk::Error> {
        self.f
            .seek(SeekFrom::Start(lba * SECTOR as u64))
            .and_then(|_| self.f.write_all(buf))
            .map_err(|_| jako_disk::Error::Io)
    }
    fn sectors(&self) -> u64 {
        self.sectors
    }
}

fn de(what: &str) -> impl Fn(jako_disk::Error) -> String + '_ {
    move |e| format!("{what}: {e:?}")
}

/// What goes on the boot partition besides the generation.
pub struct Limine<'a> {
    /// The directory with `limine-bios.sys` and `BOOTX64.EFI`.
    pub dir: &'a Path,
    /// The `limine` host tool (for `bios-install`).
    pub tool: &'a str,
}

/// Write the disk image `out`: generation 1 is `kernel` and `initramfs`
/// with command line `cmdline` (`gen=1` is added).
pub fn build(
    out: &Path,
    kernel: &Path,
    initramfs: &Path,
    cmdline: &str,
    limine: &Limine<'_>,
) -> Result<PathBuf> {
    let total = (ESP_START + (ESP_MIB + DATA_MIB) * 2048) + 2048;
    let _ = fs::remove_file(out);
    let f = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(out)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    f.set_len(total * SECTOR as u64)
        .map_err(|e| format!("{}: {e}", out.display()))?;
    let mut dev = FileDev { f, sectors: total };
    let esp = gpt::Partition {
        kind: gpt::ESP,
        id: gpt::Guid::new(0x4A41_4B4F, 0x4553, 0x5031, [0x80, 0, 0, 0, 0, 0, 0, 1]),
        first: ESP_START,
        last: ESP_START + ESP_MIB * 2048 - 1,
        name: String::from("Jako boot"),
    };
    let data = gpt::Partition {
        kind: gpt::JAKOFS,
        id: gpt::Guid::new(0x4A41_4B4F, 0x4441, 0x5431, [0x80, 0, 0, 0, 0, 0, 0, 2]),
        first: esp.last + 1,
        last: esp.last + DATA_MIB * 2048,
        name: String::from("Jako data"),
    };
    let bios = gpt::Partition {
        kind: gpt::BIOS_BOOT,
        id: gpt::Guid::new(0x4A41_4B4F, 0x4249, 0x4F53, [0x80, 0, 0, 0, 0, 0, 0, 3]),
        first: gpt::FIRST_USABLE,
        last: ESP_START - 1,
        name: String::from("BIOS boot"),
    };
    let disk_id = gpt::Guid::new(0x4A41_4B4F, 0x4449, 0x534B, [0x80, 0, 0, 0, 0, 0, 0, 0]);
    // The BIOS boot partition is number 1 (`bios-install` below).
    gpt::write(&mut dev, disk_id, &[bios, esp.clone(), data]).map_err(de("GPT"))?;
    {
        let mut p = Part::new(&mut dev, esp.first, esp.sectors()).map_err(de("ESP"))?;
        fat::format(&mut p, "JAKO BOOT", 0x4A41_4B4F, esp.first as u32)
            .map_err(de("format the ESP"))?;
        let mut fs = fat::Fat::mount(&mut p).map_err(de("mount the ESP"))?;
        let put = |fs: &mut fat::Fat<'_, Part<'_, FileDev>>, to: &str, from: &Path| -> Result {
            let bytes = fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
            fs.write_file(to, &bytes).map_err(de(to))
        };
        fs.mkdir_all("/EFI/BOOT").map_err(de("/EFI/BOOT"))?;
        fs.mkdir_all("/boot/limine").map_err(de("/boot/limine"))?;
        fs.mkdir_all(&boot::gen_dir(1)).map_err(de("/jako/gen-1"))?;
        put(
            &mut fs,
            "/EFI/BOOT/BOOTX64.EFI",
            &limine.dir.join("BOOTX64.EFI"),
        )?;
        put(
            &mut fs,
            "/boot/limine/limine-bios.sys",
            &limine.dir.join("limine-bios.sys"),
        )?;
        put(&mut fs, &boot::kernel_path(1), kernel)?;
        put(&mut fs, &boot::initramfs_path(1), initramfs)?;
        let cmdline = format!("gen=1 {cmdline}");
        // The manifest lets the running generation check its own files.
        let manifest = boot::Manifest::of(
            1,
            cmdline.trim(),
            &fs::read(kernel).map_err(|e| format!("{}: {e}", kernel.display()))?,
            &fs::read(initramfs).map_err(|e| format!("{}: {e}", initramfs.display()))?,
        );
        fs.write_file(&boot::manifest_path(1), manifest.encode().as_bytes())
            .map_err(de("manifest"))?;
        let slot = boot::Slot {
            generation: 1,
            cmdline: String::from(cmdline.trim()),
        };
        let conf = boot::conf(1, 2, &[Some(slot), None, None])
            .map_err(|_| String::from("the command line doesn't fit a limine.conf slot"))?;
        fs.write_file(boot::CONF, &conf).map_err(de(boot::CONF))?;
    }
    drop(dev);
    let st = Command::new(limine.tool)
        .arg("bios-install")
        .arg(out)
        .arg("1")
        .output()
        .map_err(|e| format!("cannot run `{} bios-install`: {e}", limine.tool))?;
    if !st.status.success() {
        return Err(format!(
            "`{} bios-install {}` failed: {}",
            limine.tool,
            out.display(),
            String::from_utf8_lossy(&st.stderr).trim()
        ));
    }
    Ok(out.to_path_buf())
}

/// QEMU arguments that make `image` the boot disk (virtio, first in the
/// boot order; SeaBIOS and OVMF both boot from it).
pub fn boot_args(image: &Path) -> Vec<String> {
    vec![
        String::from("-drive"),
        format!("file={},if=none,id=boot,format=raw", image.display()),
        String::from("-device"),
        String::from("virtio-blk-pci,drive=boot,bootindex=0,disable-modern=on"),
    ]
}

/// Write the update bundle `out` (M12, `jako_disk::bundle`): generation
/// `generation`, with command line `cmdline` (`gen=N` is added), and the
/// power-cut step `cut` (tests; 0 for none).
pub fn bundle(
    out: &Path,
    generation: u32,
    cmdline: &str,
    kernel: &Path,
    initramfs: &Path,
    cut: u32,
) -> Result<PathBuf> {
    use jako_disk::bundle as b;
    let read = |p: &Path| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let (k, i) = (read(kernel)?, read(initramfs)?);
    let cmdline = format!("gen={generation} {cmdline}");
    let manifest = boot::Manifest::of(generation, cmdline.trim(), &k, &i).encode();
    let mut f = fs::File::create(out).map_err(|e| format!("{}: {e}", out.display()))?;
    for (name, data) in [
        (b::MARK, &b::mark(cut)[..]),
        (b::MANIFEST, manifest.as_bytes()),
        (b::KERNEL, &k[..]),
        (b::INITRAMFS, &i[..]),
    ] {
        let h = b::header(name, data.len() as u64).map_err(de(name))?;
        let pad = (b::padded(data.len() as u64) - data.len() as u64) as usize;
        f.write_all(&h)
            .and_then(|()| f.write_all(data))
            .and_then(|()| f.write_all(&vec![0; pad]))
            .map_err(|e| format!("{}: {e}", out.display()))?;
    }
    // The end of the archive: two zero sectors.
    f.write_all(&[0; 2 * SECTOR])
        .map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(out.to_path_buf())
}

/// Rewrite the power-cut step of bundle `path` in place.
pub fn set_cut(path: &Path, cut: u32) -> Result {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    f.seek(SeekFrom::Start(jako_disk::bundle::MARK_BODY))
        .and_then(|_| f.write_all(&jako_disk::bundle::mark(cut)))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// QEMU arguments that attach bundle `path` as a disk.
pub fn bundle_args(path: &Path) -> Vec<String> {
    vec![
        String::from("-drive"),
        format!("file={},if=none,id=bundle,format=raw", path.display()),
        String::from("-device"),
        String::from("virtio-blk-pci,drive=bundle,disable-modern=on"),
    ]
}
