// SPDX-License-Identifier: GPL-2.0-only
//! AHCI: SATA disks behind an AHCI controller (class 01:06:01), polled.
//!
//! One command slot per port: a command list and received-FIS area in one
//! page, a command table (FIS and up to 248 PRD entries) in another.
//! Commands: IDENTIFY DEVICE, READ/WRITE DMA EXT, FLUSH CACHE EXT. Only
//! 512-byte logical sectors are taken (4K-physical disks still report 512).

use super::{Drive, SECTOR, request_bytes, wait};
use crate::arch::mm::dma::{DmaBuf, fence};
use crate::arch::pci::{Device, MmioRegion};
use crate::blk::BlkError;
use alloc::boxed::Box;
use alloc::vec::Vec;

const GHC: u64 = 0x04;
const PI: u64 = 0x0C;
const CAP: u64 = 0x00;
const GHC_AE: u32 = 1 << 31;
const CAP_SSS: u32 = 1 << 27;

const P_CLB: u64 = 0x00;
const P_FB: u64 = 0x08;
const P_IS: u64 = 0x10;
const P_IE: u64 = 0x14;
const P_CMD: u64 = 0x18;
const P_TFD: u64 = 0x20;
const P_SIG: u64 = 0x24;
const P_SSTS: u64 = 0x28;
const P_SERR: u64 = 0x30;
const P_CI: u64 = 0x38;

const CMD_ST: u32 = 1;
const CMD_SUD: u32 = 1 << 1;
const CMD_FRE: u32 = 1 << 4;
const CMD_FR: u32 = 1 << 14;
const CMD_CR: u32 = 1 << 15;
const IS_TFES: u32 = 1 << 30;
const TFD_ERR: u32 = 1;
const TFD_DRQ: u32 = 1 << 3;
const TFD_BSY: u32 = 1 << 7;
const SIG_ATA: u32 = 0x0000_0101;

const ATA_IDENTIFY: u8 = 0xEC;
const ATA_READ_DMA_EXT: u8 = 0x25;
const ATA_WRITE_DMA_EXT: u8 = 0x35;
const ATA_FLUSH_EXT: u8 = 0xEA;

/// PRD entries that fit in the command table page.
const MAX_PRD: usize = (4096 - 0x80) / 16;

/// One SATA disk.
pub struct Ahci {
    regs: MmioRegion,
    port: u64,
    /// Command list (0) and received FIS (1024).
    list: DmaBuf,
    /// Command table: FIS at 0, PRDT at 0x80.
    table: DmaBuf,
    sectors: u64,
}

fn preg(port: u64, r: u64) -> u64 {
    0x100 + port * 0x80 + r
}

/// Set up every SATA disk on controller `dev`.
pub fn probe(dev: &Device) -> Result<Vec<Box<dyn Drive>>, BlkError> {
    dev.enable();
    let regs = dev
        .mmio_bar(5, 0x1100)
        .map_err(|_| BlkError::Setup("AHCI BAR 5"))?;
    regs.write32(GHC, regs.read32(GHC) | GHC_AE);
    let pi = regs.read32(PI);
    let staggered = regs.read32(CAP) & CAP_SSS != 0;
    let mut out: Vec<Box<dyn Drive>> = Vec::new();
    for port in 0..32u64 {
        if pi & (1 << port) == 0 {
            continue;
        }
        let ssts = regs.read32(preg(port, P_SSTS));
        // DET 3: a device is there and talking; IPM 1: active.
        if ssts & 0xF != 3 || (ssts >> 8) & 0xF != 1 {
            continue;
        }
        if regs.read32(preg(port, P_SIG)) != SIG_ATA {
            continue; // ATAPI, port multiplier, ...
        }
        match Ahci::start(regs, port, staggered) {
            Ok(d) => out.push(Box::new(d)),
            Err(e) => println!("jako: ahci port {port}: {e:?}"),
        }
    }
    Ok(out)
}

impl Ahci {
    fn r(&self, reg: u64) -> u32 {
        self.regs.read32(preg(self.port, reg))
    }
    fn w(&self, reg: u64, v: u32) {
        self.regs.write32(preg(self.port, reg), v);
    }

    fn start(regs: MmioRegion, port: u64, staggered: bool) -> Result<Ahci, BlkError> {
        let list = DmaBuf::new(1).ok_or(BlkError::NoMemory)?;
        let table = DmaBuf::new(1).ok_or(BlkError::NoMemory)?;
        let mut d = Ahci {
            regs,
            port,
            list,
            table,
            sectors: 0,
        };
        // Stop the command engine and FIS receive before moving them.
        d.w(P_CMD, d.r(P_CMD) & !CMD_ST);
        wait(|| Ok(d.r(P_CMD) & CMD_CR == 0))?;
        d.w(P_CMD, d.r(P_CMD) & !CMD_FRE);
        wait(|| Ok(d.r(P_CMD) & CMD_FR == 0))?;
        d.w(P_CLB, d.list.phys() as u32);
        d.w(P_CLB + 4, (d.list.phys() >> 32) as u32);
        d.w(P_FB, (d.list.phys() + 1024) as u32);
        d.w(P_FB + 4, ((d.list.phys() + 1024) >> 32) as u32);
        d.w(P_SERR, u32::MAX);
        d.w(P_IS, u32::MAX);
        d.w(P_IE, 0);
        let mut cmd = d.r(P_CMD) | CMD_FRE;
        if staggered {
            cmd |= CMD_SUD;
        }
        d.w(P_CMD, cmd);
        wait(|| Ok(d.r(P_TFD) & (TFD_BSY | TFD_DRQ) == 0))?;
        d.w(P_CMD, d.r(P_CMD) | CMD_ST);
        // IDENTIFY DEVICE into a page.
        let id = DmaBuf::new(1).ok_or(BlkError::NoMemory)?;
        d.command(ATA_IDENTIFY, 0, 0, false, &[(&id, 512)])?;
        let word = |i: usize| id.load16(2 * i);
        if word(106) & 0xC000 == 0x4000 && word(106) & (1 << 12) != 0 {
            let words = u32::from(word(117)) | (u32::from(word(118)) << 16);
            if words != 256 {
                return Err(BlkError::Setup("sector size is not 512"));
            }
        }
        let lba48 = word(83) & (1 << 10) != 0;
        d.sectors = if lba48 {
            (0..4).fold(0u64, |a, i| a | (u64::from(word(100 + i)) << (16 * i)))
        } else {
            u64::from(word(60)) | (u64::from(word(61)) << 16)
        };
        if d.sectors == 0 {
            return Err(BlkError::Setup("IDENTIFY reports no sectors"));
        }
        Ok(d)
    }

    /// Issue `cmd` on slot 0 with `bufs` as its data and wait for it.
    fn command(
        &mut self,
        cmd: u8,
        lba: u64,
        count: u16,
        write: bool,
        bufs: &[(&DmaBuf, u64)],
    ) -> Result<(), BlkError> {
        if bufs.len() > MAX_PRD {
            return Err(BlkError::Range);
        }
        let t = &self.table;
        for i in 0..0x80 / 4 {
            t.store32(4 * i, 0);
        }
        // Register H2D FIS.
        let lb = lba.to_le_bytes();
        let fis = [
            0x27,
            0x80,
            cmd,
            0,
            lb[0],
            lb[1],
            lb[2],
            0x40,
            lb[3],
            lb[4],
            lb[5],
            0,
            count as u8,
            (count >> 8) as u8,
            0,
            0,
        ];
        for (i, b) in fis.iter().enumerate() {
            t.store8(i, *b);
        }
        for (i, (buf, bytes)) in bufs.iter().enumerate() {
            let at = 0x80 + 16 * i;
            t.store64(at, buf.phys());
            t.store32(at + 8, 0);
            t.store32(at + 12, (*bytes as u32 - 1) & 0x3F_FFFF);
        }
        // Command header 0: 5-dword FIS, direction, PRD count, table.
        let mut dw0 = 5u32 | ((bufs.len() as u32) << 16);
        if write {
            dw0 |= 1 << 6;
        }
        self.list.store32(0, dw0);
        self.list.store32(4, 0);
        self.list.store64(8, t.phys());
        fence();
        self.w(P_IS, u32::MAX);
        self.w(P_CI, 1);
        let r = wait(|| {
            if self.r(P_IS) & IS_TFES != 0 {
                return Err(BlkError::Io((self.r(P_TFD) >> 8) as u8));
            }
            Ok(self.r(P_CI) & 1 == 0)
        });
        fence();
        r?;
        if self.r(P_TFD) & TFD_ERR != 0 {
            return Err(BlkError::Io((self.r(P_TFD) >> 8) as u8));
        }
        Ok(())
    }
}

impl Drive for Ahci {
    fn kind(&self) -> &'static str {
        "ahci"
    }

    fn bytes(&self) -> u64 {
        self.sectors * SECTOR
    }

    fn transfer(
        &mut self,
        write: bool,
        off: u64,
        pages: &[&DmaBuf],
        limit: u64,
    ) -> Result<(), BlkError> {
        let bytes = request_bytes(pages, limit);
        if !off.is_multiple_of(SECTOR) || !bytes.is_multiple_of(SECTOR) || bytes == 0 {
            return Err(BlkError::Range);
        }
        let (lba, count) = (off / SECTOR, bytes / SECTOR);
        if lba + count > self.sectors || count > 0xFFFF {
            return Err(BlkError::Range);
        }
        let mut left = bytes;
        let mut bufs = Vec::new();
        for p in pages {
            if left == 0 {
                break;
            }
            let n = left.min(4096);
            bufs.push((*p, n));
            left -= n;
        }
        let cmd = if write {
            ATA_WRITE_DMA_EXT
        } else {
            ATA_READ_DMA_EXT
        };
        self.command(cmd, lba, count as u16, write, &bufs)
    }

    fn flush(&mut self) -> Result<(), BlkError> {
        self.command(ATA_FLUSH_EXT, 0, 0, false, &[])
    }
}
