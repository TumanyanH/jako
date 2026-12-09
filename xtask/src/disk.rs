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
//! The layout and the FAT32 and GPT code are the kernel's own
//! (`jako_disk::install`), so the image is written exactly as the
//! installer writes a disk and as an upgrade later rewrites it. Limine's
//! BIOS stage is installed with `limine bios-install` at the end.

use std::fs;
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;

use jako_disk::{Blocks, SECTOR, boot, gpt, install};

use crate::Result;

/// Size of the JakoFS partition.
pub const DATA_MIB: u64 = 128;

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
/// with command line `cmdline` (`gen=1` is added). The layout is
/// `jako_disk::install`'s, the installer's own.
pub fn build(
    out: &Path,
    kernel: &Path,
    initramfs: &Path,
    cmdline: &str,
    limine: &Limine<'_>,
) -> Result<PathBuf> {
    let read = |p: &Path| fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let (bootx64, sys) = (
        read(&limine.dir.join("BOOTX64.EFI"))?,
        read(&limine.dir.join("limine-bios.sys"))?,
    );
    let (k, i) = (read(kernel)?, read(initramfs)?);
    let files = install::Files {
        bootx64: &bootx64,
        bootia32: None,
        limine_bios_sys: &sys,
        kernel: &k,
        initramfs: &i,
        cmdline,
        bios: None,
    };
    write_image(out, &files, DATA_MIB)?;
    bios_install(out, limine)?;
    Ok(out.to_path_buf())
}

/// A fresh image of the right size with `files` on it.
fn write_image(out: &Path, files: &install::Files<'_>, data_mib: u64) -> Result {
    let total = install::sectors_for(data_mib);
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
    install::write(&mut dev, files, install::Ids::FIXED, data_mib, &mut |_| {})
        .map_err(de("write the disk"))?;
    Ok(())
}

fn bios_install(out: &Path, limine: &Limine<'_>) -> Result {
    // The BIOS boot partition is number 1.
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
    Ok(())
}

/// Limine's BIOS stage for the installer's layout (M13b): the MBR boot
/// code and stage 2 as `limine bios-install` writes them, taken from a
/// scratch image (`dir/template.img`). They are the same for every disk
/// with this layout, so the installer copies them instead of running
/// `bios-install`.
pub fn bios_stage(dir: &Path, limine: &Limine<'_>) -> Result<(Vec<u8>, Vec<u8>)> {
    fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let img = dir.join("template.img");
    let sys = fs::read(limine.dir.join("limine-bios.sys")).map_err(|e| e.to_string())?;
    let files = install::Files {
        bootx64: b"-",
        bootia32: None,
        limine_bios_sys: &sys,
        kernel: b"-",
        initramfs: b"-",
        cmdline: "",
        bios: None,
    };
    write_image(&img, &files, 64)?;
    bios_install(&img, limine)?;
    let bytes = fs::read(&img).map_err(|e| format!("{}: {e}", img.display()))?;
    let code = bytes[..440].to_vec();
    let from = gpt::FIRST_USABLE as usize * SECTOR;
    let mut stage2 = bytes[from..install::ESP_START as usize * SECTOR].to_vec();
    while stage2.last() == Some(&0) {
        stage2.pop();
    }
    let _ = fs::remove_file(&img);
    Ok((code, stage2))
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
