// SPDX-License-Identifier: GPL-2.0-only
//! PCI: configuration space through the legacy 0xCF8/0xCFC mechanism,
//! device discovery, I/O BARs as bounded [`IoRegion`]s, memory BARs as
//! bounded [`MmioRegion`]s (M13a: AHCI, NVMe, xHCI), and MSI-X routing of
//! one table entry to a vector on the calling CPU.
//!
//! Drivers live in the kernel crate. They reach a device's registers only
//! through the region of one of its own BARs, never through raw ports.

use crate::mm::paging::{self, Flags};
use crate::port::{Port8, Port16, Port32};
use crate::sync::IrqSpinLock;
use alloc::vec::Vec;

const CONFIG_ADDRESS: u16 = 0xCF8;
const CONFIG_DATA: u16 = 0xCFC;
/// Kernel virtual window for MSI-X tables, one page each.
const MMIO_WINDOW: u64 = 0xFFFF_FE00_0010_0000;
const MMIO_SLOTS: u64 = 16;

static CONFIG: IrqSpinLock<()> = IrqSpinLock::new(());
static NEXT_MMIO: IrqSpinLock<u64> = IrqSpinLock::new(0);
/// Kernel virtual window for memory BARs (64 MiB), handed out in order.
const BAR_WINDOW: u64 = 0xFFFF_FE00_1000_0000;
const BAR_WINDOW_LEN: u64 = 64 << 20;
static NEXT_BAR: IrqSpinLock<u64> = IrqSpinLock::new(0);

/// Bus, device and function of a PCI function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PciAddr {
    /// Bus number.
    pub bus: u8,
    /// Device number (0..32).
    pub dev: u8,
    /// Function number (0..8).
    pub func: u8,
}

/// The configuration-mechanism ports. Callers hold `CONFIG`.
fn config_ports() -> (Port32, Port32) {
    // SAFETY: 0xCF8/0xCFC are the PCI configuration mechanism #1 ports;
    // every access goes through `PciAddr`, serialized by `CONFIG`.
    let addr = unsafe { Port32::new(CONFIG_ADDRESS) };
    // SAFETY: as above.
    let data = unsafe { Port32::new(CONFIG_DATA) };
    (addr, data)
}

impl PciAddr {
    fn address(self, off: u8) -> u32 {
        0x8000_0000
            | (u32::from(self.bus) << 16)
            | (u32::from(self.dev & 31) << 11)
            | (u32::from(self.func & 7) << 8)
            | u32::from(off & 0xFC)
    }

    /// A 32-bit configuration register (`off` is rounded down to 4).
    pub fn read32(self, off: u8) -> u32 {
        let _g = CONFIG.lock();
        let (addr, data) = config_ports();
        addr.write(self.address(off));
        data.read()
    }

    /// Write a 32-bit configuration register.
    pub fn write32(self, off: u8, value: u32) {
        let _g = CONFIG.lock();
        let (addr, data) = config_ports();
        addr.write(self.address(off));
        data.write(value);
    }

    fn read16(self, off: u8) -> u16 {
        (self.read32(off) >> ((off & 2) * 8)) as u16
    }

    fn write16(self, off: u8, value: u16) {
        let shift = (off & 2) * 8;
        let old = self.read32(off);
        let new = (old & !(0xFFFF << shift)) | (u32::from(value) << shift);
        self.write32(off, new);
    }

    /// Write one configuration byte (read-modify-write of its dword).
    pub fn write_config8(self, off: u8, value: u8) {
        let shift = (off & 3) * 8;
        let old = self.read32(off);
        self.write32(off, (old & !(0xFF << shift)) | (u32::from(value) << shift));
    }

    fn read8(self, off: u8) -> u8 {
        (self.read32(off) >> ((off & 3) * 8)) as u8
    }
}

/// A PCI function found by [`scan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Device {
    /// Where it is.
    pub addr: PciAddr,
    /// Vendor id.
    pub vendor: u16,
    /// Device id.
    pub device: u16,
}

/// Why a device could not be set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PciError {
    /// The BAR is missing, of the wrong kind, or too large.
    BadBar,
    /// The device has no MSI-X capability, or the entry is out of range.
    NoMsix,
    /// Mapping the MSI-X table failed.
    Map,
}

/// Every function on every bus (M13a: real machines put NVMe and USB
/// controllers behind bridges, on buses well above 8).
pub fn scan() -> Vec<Device> {
    static FOUND: IrqSpinLock<Option<Vec<Device>>> = IrqSpinLock::new(None);
    if let Some(v) = FOUND.lock().as_ref() {
        return v.clone();
    }
    let v = scan_all();
    *FOUND.lock() = Some(v.clone());
    v
}

fn scan_all() -> Vec<Device> {
    let mut out = Vec::new();
    for bus in 0..=255u8 {
        for dev in 0..32u8 {
            for func in 0..8u8 {
                let addr = PciAddr { bus, dev, func };
                let id = addr.read32(0);
                let vendor = id as u16;
                if vendor == 0xFFFF {
                    if func == 0 {
                        break;
                    }
                    continue;
                }
                if out.try_reserve(1).is_ok() {
                    out.push(Device {
                        addr,
                        vendor,
                        device: (id >> 16) as u16,
                    });
                }
                // Header type bit 7: multi-function.
                if func == 0 && addr.read8(0x0E) & 0x80 == 0 {
                    break;
                }
            }
        }
    }
    out
}

/// A range of I/O ports belonging to one BAR of a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoRegion {
    base: u16,
    len: u16,
}

impl IoRegion {
    fn port(&self, off: u16, size: u16) -> Option<u16> {
        (off.checked_add(size)? <= self.len).then_some(self.base + off)
    }

    /// Read a byte at `off` (0 if out of range).
    pub fn read8(&self, off: u16) -> u8 {
        // SAFETY: the port lies inside a BAR the device decodes.
        self.port(off, 1)
            .map_or(0, |p| unsafe { Port8::new(p) }.read())
    }

    /// Read 16 bits at `off` (0 if out of range).
    pub fn read16(&self, off: u16) -> u16 {
        // SAFETY: as in `read8`.
        self.port(off, 2)
            .map_or(0, |p| unsafe { Port16::new(p) }.read())
    }

    /// Read 32 bits at `off` (0 if out of range).
    pub fn read32(&self, off: u16) -> u32 {
        // SAFETY: as in `read8`.
        self.port(off, 4)
            .map_or(0, |p| unsafe { Port32::new(p) }.read())
    }

    /// Write a byte at `off` (ignored if out of range).
    pub fn write8(&self, off: u16, v: u8) {
        if let Some(p) = self.port(off, 1) {
            // SAFETY: as in `read8`.
            unsafe { Port8::new(p) }.write(v);
        }
    }

    /// Write 16 bits at `off` (ignored if out of range).
    pub fn write16(&self, off: u16, v: u16) {
        if let Some(p) = self.port(off, 2) {
            // SAFETY: as in `read8`.
            unsafe { Port16::new(p) }.write(v);
        }
    }

    /// Write 32 bits at `off` (ignored if out of range).
    pub fn write32(&self, off: u16, v: u32) {
        if let Some(p) = self.port(off, 4) {
            // SAFETY: as in `read8`.
            unsafe { Port32::new(p) }.write(v);
        }
    }
}

impl Device {
    fn bar_off(bar: u8) -> Option<u8> {
        (bar < 6).then_some(0x10 + 4 * bar)
    }

    /// The I/O-port BAR `bar` as a region.
    pub fn io_bar(&self, bar: u8) -> Result<IoRegion, PciError> {
        let off = Self::bar_off(bar).ok_or(PciError::BadBar)?;
        let a = self.addr;
        let raw = a.read32(off);
        if raw & 1 == 0 {
            return Err(PciError::BadBar);
        }
        a.write32(off, 0xFFFF_FFFF);
        let mask = a.read32(off);
        a.write32(off, raw);
        let size = (!(mask & !0x3) & 0xFFFF).wrapping_add(1);
        let base = u16::try_from(raw & 0xFFFC).map_err(|_| PciError::BadBar)?;
        let len = u16::try_from(size).map_err(|_| PciError::BadBar)?;
        if len == 0 || base.checked_add(len - 1).is_none() {
            return Err(PciError::BadBar);
        }
        Ok(IoRegion { base, len })
    }

    /// Physical address of memory BAR `bar` (32- or 64-bit).
    fn mem_bar(&self, bar: u8) -> Result<u64, PciError> {
        let off = Self::bar_off(bar).ok_or(PciError::BadBar)?;
        let raw = self.addr.read32(off);
        if raw & 1 != 0 {
            return Err(PciError::BadBar);
        }
        let mut addr = u64::from(raw & !0xF);
        if (raw >> 1) & 3 == 2 {
            let hi = Self::bar_off(bar + 1).ok_or(PciError::BadBar)?;
            addr |= u64::from(self.addr.read32(hi)) << 32;
        }
        Ok(addr)
    }

    /// The class code: `class << 16 | subclass << 8 | prog_if`.
    pub fn class(&self) -> u32 {
        self.addr.read32(0x08) >> 8
    }

    /// Map memory BAR `bar` (its first `len` bytes) uncached.
    pub fn mmio_bar(&self, bar: u8, len: u64) -> Result<MmioRegion, PciError> {
        let phys = self.mem_bar(bar)?;
        if phys == 0 || len == 0 {
            return Err(PciError::BadBar);
        }
        let pages = (len + (phys & 0xFFF)).div_ceil(0x1000);
        let virt = {
            let mut next = NEXT_BAR.lock();
            if (*next + pages) * 0x1000 > BAR_WINDOW_LEN {
                return Err(PciError::Map);
            }
            let v = BAR_WINDOW + *next * 0x1000;
            *next += pages;
            v
        };
        for i in 0..pages {
            paging::map_4k(
                virt + i * 0x1000,
                (phys & !0xFFF) + i * 0x1000,
                Flags::KERNEL_MMIO,
            )
            .map_err(|_| PciError::Map)?;
        }
        Ok(MmioRegion {
            virt: virt + (phys & 0xFFF),
            len,
        })
    }

    /// Turn on I/O and memory decoding and bus mastering (DMA).
    pub fn enable(&self) {
        let cmd = self.addr.read16(0x04);
        self.addr.write16(0x04, cmd | 0x1 | 0x2 | 0x4);
    }

    fn capability(&self, id: u8) -> Option<u8> {
        if self.addr.read16(0x06) & 0x10 == 0 {
            return None;
        }
        let mut ptr = self.addr.read8(0x34) & 0xFC;
        for _ in 0..48 {
            if ptr == 0 {
                return None;
            }
            if self.addr.read8(ptr) == id {
                return Some(ptr);
            }
            ptr = self.addr.read8(ptr + 1) & 0xFC;
        }
        None
    }

    /// Route MSI-X table entry `entry` to `vector` on the calling CPU, and
    /// enable MSI-X (which also disables the legacy INTx pin).
    pub fn enable_msix(&self, entry: u16, vector: u8) -> Result<(), PciError> {
        let cap = self.capability(0x11).ok_or(PciError::NoMsix)?;
        let control = self.addr.read16(cap + 2);
        if entry > control & 0x7FF {
            return Err(PciError::NoMsix);
        }
        let table = self.addr.read32(cap + 4);
        let base = self.mem_bar((table & 7) as u8)? + u64::from(table & !7);
        let at = base + 16 * u64::from(entry);
        let virt = map_mmio(at & !0xFFF)? + (at & 0xFFF);
        let apic_id = crate::apic::id();
        // Enable with the function masked while the entry is written.
        self.addr.write16(cap + 2, control | 0x8000 | 0x4000);
        let e = virt as *mut u32;
        for (i, v) in [0xFEE0_0000 | (apic_id << 12), 0, u32::from(vector), 0]
            .into_iter()
            .enumerate()
        {
            // SAFETY: `virt` maps the device's MSI-X table entry (16 bytes,
            // 16-aligned, inside the mapped page) as uncached MMIO; word `i`
            // (address low, address high, data, control = unmasked) is in it.
            unsafe { core::ptr::write_volatile(e.wrapping_add(i), v) };
        }
        self.addr.write16(cap + 2, (control | 0x8000) & !0x4000);
        Ok(())
    }
}

/// A device's registers in memory space: one mapped BAR, bounds-checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmioRegion {
    virt: u64,
    len: u64,
}

impl MmioRegion {
    fn at(&self, off: u64, size: u64) -> Option<u64> {
        (off.checked_add(size)? <= self.len && off.is_multiple_of(size)).then_some(self.virt + off)
    }

    /// Length in bytes.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether it is empty (never, once mapped).
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// A 32-bit register (0xFFFF_FFFF out of range).
    pub fn read32(&self, off: u64) -> u32 {
        match self.at(off, 4) {
            // SAFETY: `at` checked that the aligned register lies inside
            // the BAR mapped uncached by `Device::mmio_bar`.
            Some(v) => unsafe { core::ptr::read_volatile(v as *const u32) },
            None => u32::MAX,
        }
    }

    /// Write a 32-bit register (ignored out of range).
    pub fn write32(&self, off: u64, value: u32) {
        if let Some(v) = self.at(off, 4) {
            // SAFETY: as in `read32`.
            unsafe { core::ptr::write_volatile(v as *mut u32, value) }
        }
    }

    /// A 64-bit register, as two 32-bit reads (low first).
    pub fn read64(&self, off: u64) -> u64 {
        u64::from(self.read32(off)) | (u64::from(self.read32(off + 4)) << 32)
    }

    /// Write a 64-bit register, as two 32-bit writes (low first).
    pub fn write64(&self, off: u64, value: u64) {
        self.write32(off, value as u32);
        self.write32(off + 4, (value >> 32) as u32);
    }

    /// An 8-bit register.
    pub fn read8(&self, off: u64) -> u8 {
        match self.at(off, 1) {
            // SAFETY: as in `read32`.
            Some(v) => unsafe { core::ptr::read_volatile(v as *const u8) },
            None => u8::MAX,
        }
    }

    /// A 16-bit register.
    pub fn read16(&self, off: u64) -> u16 {
        match self.at(off, 2) {
            // SAFETY: as in `read32`.
            Some(v) => unsafe { core::ptr::read_volatile(v as *const u16) },
            None => u16::MAX,
        }
    }
}

/// Map one page of device memory uncached; returns its virtual address.
fn map_mmio(phys_page: u64) -> Result<u64, PciError> {
    let mut next = NEXT_MMIO.lock();
    if *next >= MMIO_SLOTS {
        return Err(PciError::Map);
    }
    let virt = MMIO_WINDOW + *next * 0x1000;
    paging::map_4k(virt, phys_page, Flags::KERNEL_MMIO).map_err(|_| PciError::Map)?;
    *next += 1;
    Ok(virt)
}
