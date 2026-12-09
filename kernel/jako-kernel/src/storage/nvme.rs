// SPDX-License-Identifier: GPL-2.0-only
//! NVMe: namespace 1 of an NVMe controller (class 01:08:02), polled.
//!
//! One admin queue pair and one I/O queue pair of 64 entries, 4 KiB
//! pages. A transfer of n pages uses PRP1, plus PRP2 or a PRP list. The
//! namespace's block size may be 512 bytes or 4 KiB; a request smaller
//! than a block (M12's single-sector writes) is a read-modify-write of
//! that one block, which the device writes atomically.

use super::{Drive, SECTOR, request_bytes, wait};
use crate::arch::mm::dma::{DmaBuf, fence};
use crate::arch::pci::{Device, MmioRegion};
use crate::blk::BlkError;
use alloc::boxed::Box;

const CAP: u64 = 0x00;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1C;
const AQA: u64 = 0x24;
const ASQ: u64 = 0x28;
const ACQ: u64 = 0x30;
const DOORBELLS: u64 = 0x1000;

const ENTRIES: u16 = 64;
const SQE: usize = 64;
const CQE: usize = 16;

const ADMIN_CREATE_SQ: u8 = 0x01;
const ADMIN_CREATE_CQ: u8 = 0x05;
const ADMIN_IDENTIFY: u8 = 0x06;
const IO_FLUSH: u8 = 0x00;
const IO_WRITE: u8 = 0x01;
const IO_READ: u8 = 0x02;

struct Queue {
    sq: DmaBuf,
    cq: DmaBuf,
    id: u16,
    tail: u16,
    head: u16,
    phase: bool,
    cid: u16,
}

/// The namespace.
pub struct Nvme {
    regs: MmioRegion,
    stride: u64,
    admin: Queue,
    io: Queue,
    /// PRP list page.
    prp: DmaBuf,
    /// Bounce block for sub-block requests.
    bounce: DmaBuf,
    block: u64,
    blocks: u64,
}

impl Queue {
    fn new(id: u16) -> Result<Queue, BlkError> {
        Ok(Queue {
            sq: DmaBuf::new(1).ok_or(BlkError::NoMemory)?,
            cq: DmaBuf::new(1).ok_or(BlkError::NoMemory)?,
            id,
            tail: 0,
            head: 0,
            phase: true,
            cid: 0,
        })
    }
}

/// Set up namespace 1 of controller `dev`.
pub fn probe(dev: &Device) -> Result<Box<dyn Drive>, BlkError> {
    dev.enable();
    let regs = dev
        .mmio_bar(0, 0x2000)
        .map_err(|_| BlkError::Setup("NVMe BAR 0"))?;
    let cap = regs.read64(CAP);
    let stride = 4u64 << ((cap >> 32) & 0xF);
    if DOORBELLS + 4 * stride > regs.len() {
        return Err(BlkError::Setup("NVMe doorbell stride"));
    }
    if (cap >> 48) & 0xF > 0 {
        return Err(BlkError::Setup("NVMe needs pages over 4 KiB"));
    }
    let mut n = Nvme {
        regs,
        stride,
        admin: Queue::new(0)?,
        io: Queue::new(1)?,
        prp: DmaBuf::new(1).ok_or(BlkError::NoMemory)?,
        bounce: DmaBuf::new(1).ok_or(BlkError::NoMemory)?,
        block: SECTOR,
        blocks: 0,
    };
    // Disable, program the admin queues, enable.
    regs.write32(CC, regs.read32(CC) & !1);
    wait(|| Ok(regs.read32(CSTS) & 1 == 0))?;
    let q = u32::from(ENTRIES - 1);
    regs.write32(AQA, (q << 16) | q);
    regs.write64(ASQ, n.admin.sq.phys());
    regs.write64(ACQ, n.admin.cq.phys());
    // IOCQES 4 (16 B), IOSQES 6 (64 B), MPS 0 (4 KiB), NVM command set.
    regs.write32(CC, (4 << 20) | (6 << 16) | 1);
    wait(|| {
        let s = regs.read32(CSTS);
        if s & 2 != 0 {
            return Err(BlkError::Setup("NVMe controller fatal status"));
        }
        Ok(s & 1 == 1)
    })?;
    // I/O completion queue 1 (physically contiguous), then submission 1.
    let cq = n.io.cq.phys();
    n.admin_cmd(ADMIN_CREATE_CQ, 0, cq, (q << 16) | 1, 1)?;
    let sq = n.io.sq.phys();
    n.admin_cmd(ADMIN_CREATE_SQ, 0, sq, (q << 16) | 1, (1 << 16) | 1)?;
    // Identify namespace 1: size and the block size in use.
    let id = DmaBuf::new(1).ok_or(BlkError::NoMemory)?;
    n.admin_cmd(ADMIN_IDENTIFY, 1, id.phys(), 0, 0)?;
    let nsze = u64::from(id.load32(0)) | (u64::from(id.load32(4)) << 32);
    let flbas = usize::from(id.load8(26) & 0xF);
    let lbads = (id.load32(128 + 4 * flbas) >> 16) & 0xFF;
    if !(9..=12).contains(&lbads) {
        return Err(BlkError::Setup("NVMe block size"));
    }
    n.block = 1 << lbads;
    n.blocks = nsze;
    if n.blocks == 0 {
        return Err(BlkError::Setup("NVMe namespace 1 is empty"));
    }
    Ok(Box::new(n))
}

impl Nvme {
    fn doorbell(&self, qid: u16, completion: bool, v: u16) {
        let at = DOORBELLS + (2 * u64::from(qid) + u64::from(completion)) * self.stride;
        self.regs.write32(at, u32::from(v));
    }

    /// Submit one command on `admin` or the I/O queue and wait for it.
    fn submit(&mut self, admin: bool, cmd: [u32; 16]) -> Result<(), BlkError> {
        let q = if admin { &mut self.admin } else { &mut self.io };
        q.cid = q.cid.wrapping_add(1);
        let mut cmd = cmd;
        cmd[0] |= u32::from(q.cid) << 16;
        let at = usize::from(q.tail) * SQE;
        for (i, w) in cmd.iter().enumerate() {
            q.sq.store32(at + 4 * i, *w);
        }
        q.tail = (q.tail + 1) % ENTRIES;
        let (id, tail, cid) = (q.id, q.tail, q.cid);
        fence();
        self.doorbell(id, false, tail);
        let mut status = 0u16;
        {
            let q = if admin { &mut self.admin } else { &mut self.io };
            let (cqb, head, phase) = (&q.cq, q.head, q.phase);
            let at = usize::from(head) * CQE;
            wait(|| {
                fence();
                let dw3 = cqb.load32(at + 12);
                if ((dw3 >> 16) & 1 == 1) != phase {
                    return Ok(false);
                }
                if dw3 & 0xFFFF != u32::from(cid) {
                    return Err(BlkError::Io(0xFE));
                }
                status = (dw3 >> 17) as u16;
                Ok(true)
            })?;
            q.head = (q.head + 1) % ENTRIES;
            if q.head == 0 {
                q.phase = !q.phase;
            }
        }
        let head = if admin { self.admin.head } else { self.io.head };
        self.doorbell(id, true, head);
        if status & 0x7FF != 0 {
            return Err(BlkError::Io(status as u8));
        }
        Ok(())
    }

    fn admin_cmd(
        &mut self,
        op: u8,
        nsid: u32,
        prp1: u64,
        cdw10: u32,
        cdw11: u32,
    ) -> Result<(), BlkError> {
        let mut c = [0u32; 16];
        c[0] = u32::from(op);
        c[1] = nsid;
        c[6] = prp1 as u32;
        c[7] = (prp1 >> 32) as u32;
        c[10] = cdw10;
        c[11] = cdw11;
        self.submit(true, c)
    }

    /// Read or write `blocks` blocks at `lba` through `phys` pages.
    fn io(&mut self, write: bool, lba: u64, blocks: u64, phys: &[u64]) -> Result<(), BlkError> {
        let first = *phys.first().ok_or(BlkError::Range)?;
        let prp2 = match phys.len() {
            1 => 0,
            2 => phys[1],
            n if n <= 513 => {
                for (i, p) in phys[1..].iter().enumerate() {
                    self.prp.store64(8 * i, *p);
                }
                self.prp.phys()
            }
            _ => return Err(BlkError::Range),
        };
        let mut c = [0u32; 16];
        c[0] = u32::from(if write { IO_WRITE } else { IO_READ });
        c[1] = 1;
        c[6] = first as u32;
        c[7] = (first >> 32) as u32;
        c[8] = prp2 as u32;
        c[9] = (prp2 >> 32) as u32;
        c[10] = lba as u32;
        c[11] = (lba >> 32) as u32;
        c[12] = (blocks - 1) as u32 & 0xFFFF;
        self.submit(false, c)
    }
}

impl Drive for Nvme {
    fn kind(&self) -> &'static str {
        "nvme"
    }

    fn bytes(&self) -> u64 {
        self.blocks * self.block
    }

    fn transfer(
        &mut self,
        write: bool,
        off: u64,
        pages: &[&DmaBuf],
        limit: u64,
    ) -> Result<(), BlkError> {
        let bytes = request_bytes(pages, limit);
        if bytes == 0 || off + bytes > self.bytes() {
            return Err(BlkError::Range);
        }
        if off.is_multiple_of(self.block) && bytes.is_multiple_of(self.block) {
            let phys: alloc::vec::Vec<u64> = pages
                .iter()
                .take(bytes.div_ceil(4096) as usize)
                .map(|p| p.phys())
                .collect();
            return self.io(write, off / self.block, bytes / self.block, &phys);
        }
        // Part of one block: through the bounce block.
        let lba = off / self.block;
        let within = (off % self.block) as usize;
        let page = pages.first().ok_or(BlkError::Range)?;
        if within + bytes as usize > self.block as usize || bytes > 4096 {
            return Err(BlkError::Range);
        }
        let bounce = self.bounce.phys();
        self.io(false, lba, 1, &[bounce])?;
        let mut tmp = alloc::vec![0u8; bytes as usize];
        if write {
            page.read(0, &mut tmp);
            self.bounce.write(within, &tmp);
            self.io(true, lba, 1, &[bounce])
        } else {
            self.bounce.read(within, &mut tmp);
            // The caller's page is shared; write through a store per byte.
            for (i, b) in tmp.iter().enumerate() {
                page.store8(i, *b);
            }
            Ok(())
        }
    }

    fn flush(&mut self) -> Result<(), BlkError> {
        let mut c = [0u32; 16];
        c[0] = u32::from(IO_FLUSH);
        c[1] = 1;
        self.submit(false, c)
    }
}
