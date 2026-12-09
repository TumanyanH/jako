// SPDX-License-Identifier: GPL-2.0-only
//! The block layer: virtio-blk (legacy PCI interface), with an optional
//! slow-media model, and the AHCI and NVMe disks of [`crate::storage`]
//! numbered after the virtio ones (M13a).
//!
//! # Devices
//! Every QEMU `virtio-blk-pci` with `disable-modern=on` (vendor 0x1AF4,
//! device 0x1001) is set up, in PCI order: disk 0, 1, ... (M11: the
//! document disk and the JakoFS data disk can both be attached). Each is
//! driven through its I/O BAR with one virtqueue. A request is a chain: a
//! header (type IN, OUT or FLUSH, and the sector), up to [`MAX_PAGES`]
//! page buffers (written by the device for IN, read by it for OUT), and a
//! status byte. FLUSH is used when the device offers it
//! (`VIRTIO_BLK_F_FLUSH`); a device that doesn't is write-through, so a
//! flush is then a no-op.
//! Completions arrive as MSI-X interrupts on CPU 0. The handler marks the
//! request done and wakes the thread blocked on it. Before the scheduler
//! runs (mounting at boot), [`read_polled`] spins on the used ring instead.
//!
//! # Slow-media model (ADR-0031)
//! `blk_model=MBPS,LAT_US` on the command line makes the driver complete
//! each request no earlier than a serial device would:
//! `start = max(now, busy_until)`, `done = start + latency + bytes / rate`,
//! `busy_until = done`. Completions that the real device delivers earlier
//! are held until `done` and released by CPU 0's 1 ms tick. QEMU's own
//! throttling has no latency knob, and its bucket lets a burst of 10% of
//! the rate through after every idle period, which would hide exactly the
//! cold reads after think time that M7 measures.

use crate::arch;
use crate::arch::mm::dma::{self, DmaBuf};
use crate::arch::pci::{self, IoRegion};
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::proc;
use alloc::vec::Vec;

const VENDOR: u16 = 0x1AF4;
const DEVICE_LEGACY_BLK: u16 = 0x1001;
/// Most page buffers in one request.
pub const MAX_PAGES: usize = 64;
/// Requests in flight at once.
const SLOTS: usize = 16;
const SECTOR: u64 = 512;
const PAGE: u64 = 4096;

// Legacy register offsets (I/O BAR 0).
const REG_HOST_FEATURES: u16 = 0x00;
const REG_GUEST_FEATURES: u16 = 0x04;
const REG_QUEUE_PFN: u16 = 0x08;
const REG_QUEUE_SIZE: u16 = 0x0C;
const REG_QUEUE_SELECT: u16 = 0x0E;
const REG_QUEUE_NOTIFY: u16 = 0x10;
const REG_STATUS: u16 = 0x12;
const REG_ISR: u16 = 0x13;
const REG_CONFIG_VECTOR: u16 = 0x14;
const REG_QUEUE_VECTOR: u16 = 0x16;
/// Device config (capacity) once MSI-X is on.
const REG_CAPACITY: u16 = 0x18;

const STATUS_ACK: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const NO_VECTOR: u16 = 0xFFFF;

const DESC_NEXT: u16 = 1;
const DESC_WRITE: u16 = 2;
const F_FLUSH: u32 = 1 << 9;
/// Most disks.
pub const MAX_DISKS: usize = 4;

/// What a request does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Req {
    In = 0,
    Out = 1,
    Flush = 4,
}

/// Why the device is unusable or a read failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlkError {
    /// No virtio-blk device, or it is not attached.
    NoDevice,
    /// Setup failed (BAR, MSI-X, queue).
    Setup(&'static str),
    /// Out of memory for the queue or headers.
    NoMemory,
    /// The read is out of range or too large.
    Range,
    /// The device reported an error.
    Io(u8),
    /// The queue is full; try again.
    Busy,
}

/// The slow-media model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Model {
    /// Bytes per second.
    pub bytes_per_s: u64,
    /// Fixed latency per request, in nanoseconds.
    pub latency_ns: u64,
}

impl Model {
    /// Parse `blk_model=MBPS,LAT_US` from the command line.
    pub fn from_cmdline(line: &str) -> Option<Self> {
        let v = line
            .split_whitespace()
            .take_while(|w| *w != "--")
            .find_map(|w| w.strip_prefix("blk_model="))?;
        let (mbps, lat) = v.split_once(',')?;
        Some(Self {
            bytes_per_s: mbps.parse::<u64>().ok()?.checked_mul(1_000_000)?,
            latency_ns: lat.parse::<u64>().ok()?.checked_mul(1_000)?,
        })
    }
}

/// Driver counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlkStats {
    /// Requests completed.
    pub requests: u64,
    /// Bytes read.
    pub bytes: u64,
}

#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    busy: bool,
    head: u16,
    ndesc: u16,
    waiter: Option<ThreadId>,
    completed: bool,
    status: u8,
    due_ns: u64,
    /// The waiter was killed: free the slot once the device is done.
    orphan: bool,
}

struct Blk {
    io: IoRegion,
    ring: DmaBuf,
    qsize: u16,
    avail_off: usize,
    used_off: usize,
    free: Vec<u16>,
    avail_idx: u16,
    last_used: u16,
    /// Header (16 bytes) and status byte per slot, 32 bytes apart.
    hdrs: DmaBuf,
    slots: [Slot; SLOTS],
    capacity: u64,
    model: Option<Model>,
    busy_until: u64,
    stats: BlkStats,
    /// The device takes FLUSH requests.
    flush: bool,
}

static BLK: IrqSpinLock<Vec<Blk>> = IrqSpinLock::new(Vec::new());

/// Information about the attached device.
#[derive(Debug, Clone, Copy)]
pub struct Info {
    /// `"virtio"`, `"ahci"` or `"nvme"`.
    pub kind: &'static str,
    /// Capacity in bytes.
    pub bytes: u64,
    /// The slow-media model, if any.
    pub model: Option<Model>,
}

/// Find and set up every device. Call once, on CPU 0 (MSI-X targets it).
/// Returns them in disk order.
///
/// Virtio disks come first, then AHCI and NVMe disks ([`crate::storage`],
/// M13a), which the slow-media model does not apply to.
pub fn init(model: Option<Model>) -> Result<Vec<Info>, BlkError> {
    let devs: Vec<_> = pci::scan()
        .into_iter()
        .filter(|d| d.vendor == VENDOR && d.device == DEVICE_LEGACY_BLK)
        .take(MAX_DISKS)
        .collect();
    let mut infos = Vec::new();
    for dev in devs {
        let (blk, info) = setup(&dev, model)?;
        BLK.lock().push(blk);
        infos.push(info);
    }
    for (kind, bytes) in crate::storage::init() {
        infos.push(Info {
            kind,
            bytes,
            model: None,
        });
    }
    if infos.is_empty() {
        return Err(BlkError::NoDevice);
    }
    Ok(infos)
}

/// Disk `disk` as an index among the AHCI/NVMe disks, if it is one.
fn native(disk: usize) -> Option<usize> {
    disk.checked_sub(BLK.lock().len())
}

fn setup(dev: &pci::Device, model: Option<Model>) -> Result<(Blk, Info), BlkError> {
    dev.enable();
    let io = dev.io_bar(0).map_err(|_| BlkError::Setup("I/O BAR"))?;
    io.write8(REG_STATUS, 0);
    io.write8(REG_STATUS, STATUS_ACK | STATUS_DRIVER);
    let flush = io.read32(REG_HOST_FEATURES) & F_FLUSH != 0;
    io.write32(REG_GUEST_FEATURES, if flush { F_FLUSH } else { 0 });

    let vector = arch::irq::register(on_irq).ok_or(BlkError::Setup("no vector"))?;
    dev.enable_msix(0, vector)
        .map_err(|_| BlkError::Setup("MSI-X"))?;
    io.write16(REG_CONFIG_VECTOR, NO_VECTOR);

    io.write16(REG_QUEUE_SELECT, 0);
    let qsize = io.read16(REG_QUEUE_SIZE);
    if qsize == 0 {
        return Err(BlkError::Setup("queue 0 missing"));
    }
    let q = usize::from(qsize);
    let avail_off = 16 * q;
    let used_off = (avail_off + 6 + 2 * q).next_multiple_of(PAGE as usize);
    let pages = (used_off + 6 + 8 * q).div_ceil(PAGE as usize) as u64;
    let ring = DmaBuf::new(pages).ok_or(BlkError::NoMemory)?;
    io.write32(REG_QUEUE_PFN, (ring.phys() / PAGE) as u32);
    io.write16(REG_QUEUE_VECTOR, 0);
    if io.read16(REG_QUEUE_VECTOR) != 0 {
        return Err(BlkError::Setup("queue vector refused"));
    }
    let hdrs = DmaBuf::new(1).ok_or(BlkError::NoMemory)?;
    let capacity =
        u64::from(io.read32(REG_CAPACITY)) | (u64::from(io.read32(REG_CAPACITY + 4)) << 32);
    let mut free = Vec::new();
    free.try_reserve_exact(q).map_err(|_| BlkError::NoMemory)?;
    free.extend((0..qsize).rev());
    io.write8(REG_STATUS, STATUS_ACK | STATUS_DRIVER | STATUS_DRIVER_OK);
    let blk = Blk {
        io,
        ring,
        qsize,
        avail_off,
        used_off,
        free,
        avail_idx: 0,
        last_used: 0,
        hdrs,
        slots: [Slot::default(); SLOTS],
        capacity: capacity * SECTOR,
        model,
        busy_until: 0,
        stats: BlkStats::default(),
        flush,
    };
    Ok((
        blk,
        Info {
            kind: "virtio",
            bytes: capacity * SECTOR,
            model,
        },
    ))
}

/// Whether disk `disk` is attached and set up.
pub fn present(disk: usize) -> bool {
    native(disk).is_none_or(|i| i < crate::storage::count())
}

/// Counters of all disks together.
pub fn stats() -> BlkStats {
    let g = BLK.lock();
    let mut t = BlkStats::default();
    for b in g.iter() {
        t.requests += b.stats.requests;
        t.bytes += b.stats.bytes;
    }
    t
}

/// Capacity of disk `disk` in bytes.
pub fn capacity(disk: usize) -> Option<u64> {
    match native(disk) {
        Some(i) => crate::storage::bytes(i),
        None => BLK.lock().get(disk).map(|b| b.capacity),
    }
}

/// An AHCI/NVMe request, done synchronously.
fn native_request(
    i: usize,
    req: Req,
    off: u64,
    pages: &[&DmaBuf],
    limit: u64,
) -> Result<(), BlkError> {
    match req {
        Req::Flush => crate::storage::flush(i),
        Req::In => crate::storage::transfer(i, false, off, pages, limit),
        Req::Out => crate::storage::transfer(i, true, off, pages, limit),
    }
}

impl Blk {
    /// Queue a read of `pages.len()` pages from byte offset `off`
    /// (sector-aligned) into `pages`. Returns the slot.
    fn submit(
        &mut self,
        req: Req,
        off: u64,
        pages: &[&DmaBuf],
        limit: u64,
        waiter: Option<ThreadId>,
    ) -> Result<usize, BlkError> {
        if req != Req::Flush
            && (pages.is_empty() || pages.len() > MAX_PAGES || !off.is_multiple_of(SECTOR))
        {
            return Err(BlkError::Range);
        }
        if req != Req::Flush && off >= self.capacity {
            return Err(BlkError::Range);
        }
        // Pages may run past the end of the device: shorten the last one
        // and leave out those wholly beyond it (they stay zero).
        let mut lens: [u32; MAX_PAGES] = [0; MAX_PAGES];
        let mut bytes = 0u64;
        let mut used = 0usize;
        for (i, len) in lens.iter_mut().enumerate().take(pages.len()) {
            let start = off + i as u64 * PAGE;
            let n = self
                .capacity
                .saturating_sub(start)
                .min(PAGE)
                .min(limit.saturating_sub(i as u64 * PAGE));
            *len = n as u32;
            bytes += n;
            if n > 0 {
                used = i + 1;
            }
        }
        let pages = pages.get(..used).unwrap_or(&[]);
        let ndesc = pages.len() + 2;
        let slot = self
            .slots
            .iter()
            .position(|s| !s.busy)
            .ok_or(BlkError::Busy)?;
        if self.free.len() < ndesc {
            return Err(BlkError::Busy);
        }
        let hdr = slot * 32;
        self.hdrs.store32(hdr, req as u32);
        self.hdrs.store32(hdr + 4, 0);
        self.hdrs
            .store64(hdr + 8, if req == Req::Flush { 0 } else { off / SECTOR });
        self.hdrs.store8(hdr + 16, 0xFF);
        let mut descs: [u16; MAX_PAGES + 2] = [0; MAX_PAGES + 2];
        for d in descs.iter_mut().take(ndesc) {
            *d = self.free.pop().unwrap_or(0);
        }
        let set = |i: usize, addr: u64, len: u32, flags: u16| {
            let Some(&d) = descs.get(i) else { return };
            let at = usize::from(d) * 16;
            let next = descs.get(i + 1).copied().unwrap_or(0);
            self.ring.store64(at, addr);
            self.ring.store32(at + 8, len);
            self.ring.store16(at + 12, flags);
            self.ring.store16(at + 14, next);
        };
        set(0, self.hdrs.phys() + hdr as u64, 16, DESC_NEXT);
        for (i, page) in pages.iter().enumerate() {
            let len = lens.get(i).copied().unwrap_or(0);
            let flags = if req == Req::In {
                DESC_NEXT | DESC_WRITE
            } else {
                DESC_NEXT
            };
            set(1 + i, page.phys(), len, flags);
        }
        set(ndesc - 1, self.hdrs.phys() + hdr as u64 + 16, 1, DESC_WRITE);
        let head = descs.first().copied().unwrap_or(0);
        let now = arch::timer::now_ns();
        let due = match self.model {
            Some(m) => {
                let start = now.max(self.busy_until);
                let xfer = bytes.saturating_mul(1_000_000_000) / m.bytes_per_s.max(1);
                let done = start + m.latency_ns + xfer;
                self.busy_until = done;
                done
            }
            None => 0,
        };
        if let Some(s) = self.slots.get_mut(slot) {
            *s = Slot {
                busy: true,
                head,
                ndesc: ndesc as u16,
                waiter,
                completed: false,
                status: 0xFF,
                due_ns: due,
                orphan: false,
            };
        }
        let q = usize::from(self.qsize);
        let ring_at = self.avail_off + 4 + 2 * (usize::from(self.avail_idx) % q);
        self.ring.store16(ring_at, head);
        dma::fence();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.ring.store16(self.avail_off + 2, self.avail_idx);
        dma::fence();
        self.io.write16(REG_QUEUE_NOTIFY, 0);
        self.stats.bytes += bytes;
        Ok(slot)
    }

    /// Process the used ring. Returns the waiters that may run now.
    fn reap(&mut self, out: &mut Vec<ThreadId>) {
        let q = usize::from(self.qsize);
        loop {
            dma::fence();
            let used_idx = self.ring.load16(self.used_off + 2);
            if used_idx == self.last_used {
                break;
            }
            let at = self.used_off + 4 + 8 * (usize::from(self.last_used) % q);
            let head = self.ring.load32(at) as u16;
            self.last_used = self.last_used.wrapping_add(1);
            let Some(i) = self
                .slots
                .iter()
                .position(|s| s.busy && !s.completed && s.head == head)
            else {
                continue;
            };
            // Return the chain's descriptors.
            let mut d = head;
            let n = self.slots.get(i).map_or(0, |s| s.ndesc);
            for _ in 0..n {
                let next = self.ring.load16(usize::from(d) * 16 + 14);
                self.free.push(d);
                d = next;
            }
            let status = self.hdrs.load8(i * 32 + 16);
            if let Some(s) = self.slots.get_mut(i) {
                s.completed = true;
                s.status = status;
            }
            self.stats.requests += 1;
        }
        self.release_due(out);
    }

    /// Free completed slots whose waiter was killed.
    fn free_orphans(&mut self) {
        for s in &mut self.slots {
            if s.busy && s.orphan && s.completed {
                s.busy = false;
                s.orphan = false;
            }
        }
    }

    /// Waiters whose request is complete and due.
    fn release_due(&mut self, out: &mut Vec<ThreadId>) {
        self.free_orphans();
        let now = arch::timer::now_ns();
        for s in &mut self.slots {
            if !(s.busy && s.completed && s.due_ns <= now) {
                continue;
            }
            match s.waiter {
                Some(w) if out.try_reserve(1).is_ok() => {
                    out.push(w);
                    // Woken once; `take_done` frees the slot.
                    s.waiter = None;
                }
                _ => {}
            }
        }
    }

    /// Whether slot `i` is finished (complete and due); frees it if so.
    fn take_done(&mut self, i: usize) -> Option<Result<(), BlkError>> {
        let now = arch::timer::now_ns();
        let s = self.slots.get_mut(i)?;
        if !(s.busy && s.completed && s.due_ns <= now) {
            return None;
        }
        s.busy = false;
        s.waiter = None;
        Some(if s.status == 0 {
            Ok(())
        } else {
            Err(BlkError::Io(s.status))
        })
    }
}

fn wake_all(list: &[ThreadId]) {
    for &t in list {
        proc::wake(t);
    }
}

/// The MSI-X handler (interrupt context, CPU 0).
fn on_irq() {
    let mut woken = Vec::new();
    for b in BLK.lock().iter_mut() {
        let _ = b.io.read8(REG_ISR);
        b.reap(&mut woken);
    }
    wake_all(&woken);
}

/// Thread `id` was killed: its requests have no reader any more. A slot
/// still in flight is marked orphaned and freed when it completes.
pub fn cancel_waiter(id: ThreadId) {
    for b in BLK.lock().iter_mut() {
        for s in &mut b.slots {
            if s.busy && s.waiter == Some(id) {
                s.waiter = None;
                s.orphan = true;
            }
        }
        b.free_orphans();
    }
}

/// CPU 0's tick: release completions the slow-media model held back.
pub fn on_tick() {
    let mut woken = Vec::new();
    if let Some(mut g) = BLK.try_lock_for(1) {
        for b in g.iter_mut() {
            b.release_due(&mut woken);
        }
    }
    wake_all(&woken);
}

fn request(disk: usize, req: Req, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request_limited(disk, req, off, pages, u64::MAX)
}

fn request_limited(
    disk: usize,
    req: Req,
    off: u64,
    pages: &[&DmaBuf],
    limit: u64,
) -> Result<(), BlkError> {
    if let Some(i) = native(disk) {
        return native_request(i, req, off, pages, limit);
    }
    let me = arch::task::current();
    let slot = loop {
        let r = arch::cpu::without_interrupts(|| {
            let mut g = BLK.lock();
            let b = g.get_mut(disk).ok_or(BlkError::NoDevice)?;
            if req == Req::Flush && !b.flush {
                return Ok(None);
            }
            b.submit(req, off, pages, limit, Some(me)).map(Some)
        });
        match r {
            Ok(Some(s)) => break s,
            Ok(None) => return Ok(()),
            Err(BlkError::Busy) => proc::sleep_ticks(1),
            Err(e) => return Err(e),
        }
    };
    loop {
        let done = arch::cpu::without_interrupts(|| {
            BLK.lock().get_mut(disk).and_then(|b| b.take_done(slot))
        });
        if let Some(r) = done {
            return r;
        }
        proc::block_current();
    }
}

fn request_polled(disk: usize, req: Req, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request_polled_limited(disk, req, off, pages, u64::MAX)
}

fn request_polled_limited(
    disk: usize,
    req: Req,
    off: u64,
    pages: &[&DmaBuf],
    limit: u64,
) -> Result<(), BlkError> {
    if let Some(i) = native(disk) {
        return native_request(i, req, off, pages, limit);
    }
    let slot = arch::cpu::without_interrupts(|| {
        let mut g = BLK.lock();
        let b = g.get_mut(disk).ok_or(BlkError::NoDevice)?;
        if req == Req::Flush && !b.flush {
            return Ok(None);
        }
        b.submit(req, off, pages, limit, None).map(Some)
    })?;
    let Some(slot) = slot else { return Ok(()) };
    loop {
        let done = arch::cpu::without_interrupts(|| {
            let mut g = BLK.lock();
            let b = g.get_mut(disk)?;
            let mut none = Vec::new();
            b.reap(&mut none);
            b.take_done(slot)
        });
        if let Some(r) = done {
            return r;
        }
        core::hint::spin_loop();
    }
}

/// Read `pages.len()` pages of disk `disk` from byte offset `off`
/// (sector-aligned) into `pages`, blocking the calling thread until the
/// data is there. Needs the scheduler and interrupts.
pub fn read(disk: usize, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request(disk, Req::In, off, pages)
}

/// [`read`] by spinning on the used ring (before the scheduler runs).
pub fn read_polled(disk: usize, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request_polled(disk, Req::In, off, pages)
}

/// Write `pages` to disk `disk` at byte offset `off` (M11). Durable only
/// after a [`flush`].
pub fn write(disk: usize, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request(disk, Req::Out, off, pages)
}

/// [`write`] by spinning (before the scheduler runs).
pub fn write_polled(disk: usize, off: u64, pages: &[&DmaBuf]) -> Result<(), BlkError> {
    request_polled(disk, Req::Out, off, pages)
}

/// Read or write `bytes` (a multiple of 512, at most a page) of disk
/// `disk` at byte offset `off` through `page` (M12): a single-sector
/// request is a single-sector write, which a power cut can't tear. Spins
/// instead of blocking before interrupts run.
pub fn sectors(
    disk: usize,
    write: bool,
    off: u64,
    page: &DmaBuf,
    bytes: u64,
) -> Result<(), BlkError> {
    if bytes == 0 || bytes > PAGE || !bytes.is_multiple_of(SECTOR) {
        return Err(BlkError::Range);
    }
    let req = if write { Req::Out } else { Req::In };
    if arch::cpu::interrupts_enabled() {
        request_limited(disk, req, off, &[page], bytes)
    } else {
        request_polled_limited(disk, req, off, &[page], bytes)
    }
}

/// Make every completed write to disk `disk` durable.
pub fn flush(disk: usize) -> Result<(), BlkError> {
    request(disk, Req::Flush, 0, &[])
}

/// [`flush`] by spinning (before the scheduler runs).
pub fn flush_polled(disk: usize) -> Result<(), BlkError> {
    request_polled(disk, Req::Flush, 0, &[])
}
