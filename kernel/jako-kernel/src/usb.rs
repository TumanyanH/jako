// SPDX-License-Identifier: GPL-2.0-only
//! USB (M13a): xHCI controllers and HID keyboards and mice in boot
//! protocol, so UEFI-only machines without PS/2 emulation have input.
//!
//! # Controller
//! Every xHCI controller (class 0C:03:30) is taken from the firmware (the
//! USB legacy-support handoff), reset, and given a command ring, one event
//! ring and a device-context array (with scratchpad buffers when it asks
//! for them). Rings are one page each: 255 TRBs and a link TRB back.
//!
//! # Devices
//! Devices on root ports are enumerated once, at boot: port reset, Enable
//! Slot, Address Device, the device and configuration descriptors, then,
//! for a HID interface in the boot subclass (keyboard or mouse), Set
//! Configuration, Set Protocol (boot), Set Idle, and Configure Endpoint
//! for its interrupt IN endpoint. Hubs, hot-plug and other classes are not
//! handled (ADR-0051).
//!
//! # Reports
//! Each HID endpoint always has one 8-byte transfer queued. CPU 0's tick
//! ([`poll`]) drains the event ring: a keyboard report becomes the PS/2
//! set-1 scancodes of what changed since the last one, fed to the same
//! decoder as the i8042's, and a mouse report becomes a pointer event.

use crate::arch;
use crate::arch::mm::dma::{DmaBuf, fence};
use crate::arch::pci::{Device, MmioRegion};
use crate::arch::sync::IrqSpinLock;
use alloc::vec::Vec;

const TRBS: usize = 256;
const DEADLINE_NS: u64 = 2_000_000_000;

// TRB types.
const TRB_NORMAL: u32 = 1;
const TRB_SETUP: u32 = 2;
const TRB_DATA: u32 = 3;
const TRB_STATUS: u32 = 4;
const TRB_LINK: u32 = 6;
const TRB_ENABLE_SLOT: u32 = 9;
const TRB_ADDRESS_DEVICE: u32 = 11;
const TRB_CONFIGURE_EP: u32 = 12;
const TRB_TRANSFER_EVENT: u32 = 32;
const TRB_COMMAND_DONE: u32 = 33;

const CC_SUCCESS: u32 = 1;
const CC_SHORT_PACKET: u32 = 13;

/// What a device is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A boot-protocol keyboard.
    Keyboard,
    /// A boot-protocol mouse.
    Mouse,
}

/// A TRB ring: producer side.
struct Ring {
    buf: DmaBuf,
    enq: usize,
    cycle: bool,
}

impl Ring {
    fn new() -> Option<Ring> {
        let buf = DmaBuf::new(1)?;
        // The last TRB links back to the first and toggles the cycle.
        let last = (TRBS - 1) * 16;
        buf.store64(last, buf.phys());
        buf.store32(last + 8, 0);
        buf.store32(last + 12, (TRB_LINK << 10) | (1 << 1));
        Some(Ring {
            buf,
            enq: 0,
            cycle: true,
        })
    }

    fn phys(&self) -> u64 {
        self.buf.phys()
    }

    /// Queue one TRB; returns its physical address.
    fn push(&mut self, param: u64, status: u32, control: u32) -> u64 {
        let at = self.enq * 16;
        self.buf.store64(at, param);
        self.buf.store32(at + 8, status);
        fence();
        self.buf.store32(at + 12, control | u32::from(self.cycle));
        let phys = self.buf.phys() + at as u64;
        self.enq += 1;
        if self.enq == TRBS - 1 {
            // Hand the link TRB over with the current cycle, then flip.
            let last = (TRBS - 1) * 16;
            let c = self.buf.load32(last + 12) & !1;
            self.buf.store32(last + 12, c | u32::from(self.cycle));
            self.enq = 0;
            self.cycle = !self.cycle;
        }
        phys
    }
}

/// One HID device being read.
struct Hid {
    kind: Kind,
    slot: u8,
    dci: u8,
    ring: Ring,
    report: DmaBuf,
    /// The keyboard's previous report.
    last: [u8; 8],
}

/// One controller.
struct Xhci {
    regs: MmioRegion,
    op: u64,
    rt: u64,
    db: u64,
    csz: usize,
    dcbaa: DmaBuf,
    _scratch: Vec<DmaBuf>,
    cmd: Ring,
    events: DmaBuf,
    _erst: DmaBuf,
    ev_deq: usize,
    ev_cycle: bool,
    /// Per slot: the output device context and EP0's ring.
    slots: Vec<(u8, DmaBuf, Ring)>,
    hids: Vec<Hid>,
}

static CONTROLLERS: IrqSpinLock<Vec<Xhci>> = IrqSpinLock::new(Vec::new());
static DEVICES: IrqSpinLock<Vec<(Kind, &'static str)>> = IrqSpinLock::new(Vec::new());

/// The HID devices found: `(kind, "keyboard" or "mouse")`.
pub fn devices() -> Vec<(&'static str, &'static str)> {
    DEVICES
        .lock()
        .iter()
        .map(|(k, _)| match k {
            Kind::Keyboard => ("hid", "keyboard"),
            Kind::Mouse => ("hid", "mouse"),
        })
        .collect()
}

/// Find every xHCI controller and enumerate its root ports. Returns how
/// many HID devices are being read.
pub fn init() -> usize {
    let mut n = 0;
    for dev in arch::pci::scan() {
        if dev.class() != 0x0C_03_30 {
            continue;
        }
        match Xhci::start(&dev) {
            Ok(mut x) => {
                x.enumerate();
                n += x.hids.len();
                for h in &x.hids {
                    let name = match h.kind {
                        Kind::Keyboard => "keyboard",
                        Kind::Mouse => "mouse",
                    };
                    DEVICES.lock().push((h.kind, name));
                }
                CONTROLLERS.lock().push(x);
            }
            Err(e) => println!("jako: xhci {:?}: {e}", dev.addr),
        }
    }
    n
}

/// CPU 0's tick: take the reports that arrived.
pub fn poll() {
    let Some(mut g) = CONTROLLERS.try_lock_for(1) else {
        return;
    };
    for x in g.iter_mut() {
        x.drain();
    }
}

fn spin(mut done: impl FnMut() -> bool) -> bool {
    let until = arch::timer::now_ns() + DEADLINE_NS;
    while !done() {
        if arch::timer::now_ns() > until {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

impl Xhci {
    fn start(dev: &Device) -> Result<Xhci, &'static str> {
        dev.enable();
        let regs = dev.mmio_bar(0, 0x1_0000).map_err(|_| "BAR 0")?;
        let caplen = u64::from(regs.read8(0));
        let hcs1 = regs.read32(4);
        let hcs2 = regs.read32(8);
        let hcc1 = regs.read32(0x10);
        let db = u64::from(regs.read32(0x14) & !3);
        let rt = u64::from(regs.read32(0x18) & !0x1F);
        let op = caplen;
        // USB legacy support: take ownership from the firmware.
        let mut ext = u64::from(hcc1 >> 16) * 4;
        while ext != 0 && ext < regs.len() {
            let cap = regs.read32(ext);
            if cap & 0xFF == 1 {
                regs.write32(ext, cap | (1 << 24));
                spin(|| regs.read32(ext) & (1 << 16) == 0);
                // Turn the firmware's SMIs off.
                regs.write32(ext + 4, regs.read32(ext + 4) & 0xFFFF_0000 & !0x1F);
            }
            let next = u64::from((cap >> 8) & 0xFF) * 4;
            if next == 0 {
                break;
            }
            ext += next;
        }
        // Stop and reset.
        regs.write32(op, regs.read32(op) & !1);
        if !spin(|| regs.read32(op + 4) & 1 == 1) {
            return Err("did not halt");
        }
        regs.write32(op, 1 << 1);
        if !spin(|| regs.read32(op) & (1 << 1) == 0 && regs.read32(op + 4) & (1 << 11) == 0) {
            return Err("did not reset");
        }
        let max_slots = (hcs1 & 0xFF).min(32);
        regs.write32(op + 0x38, max_slots);
        let dcbaa = DmaBuf::new(1).ok_or("memory")?;
        // Scratchpad buffers the controller asks for.
        let nscratch = (((hcs2 >> 21) & 0x1F) << 5) | ((hcs2 >> 27) & 0x1F);
        let mut scratch = Vec::new();
        if nscratch > 0 {
            let array = DmaBuf::new(1).ok_or("memory")?;
            for i in 0..nscratch as usize {
                let p = DmaBuf::new(1).ok_or("memory")?;
                array.store64(8 * i, p.phys());
                scratch.push(p);
            }
            dcbaa.store64(0, array.phys());
            scratch.push(array);
        }
        regs.write64(op + 0x30, dcbaa.phys());
        let cmd = Ring::new().ok_or("memory")?;
        regs.write64(op + 0x18, cmd.phys() | 1);
        // One event ring segment.
        let events = DmaBuf::new(1).ok_or("memory")?;
        let erst = DmaBuf::new(1).ok_or("memory")?;
        erst.store64(0, events.phys());
        erst.store32(8, TRBS as u32);
        let ir = rt + 0x20;
        regs.write32(ir + 8, 1);
        regs.write64(ir + 0x18, events.phys());
        regs.write64(ir + 0x10, erst.phys());
        // Run (interrupts stay off: the event ring is polled).
        regs.write32(op, 1);
        if !spin(|| regs.read32(op + 4) & 1 == 0) {
            return Err("did not start");
        }
        Ok(Xhci {
            regs,
            op,
            rt,
            db,
            csz: if hcc1 & (1 << 2) != 0 { 64 } else { 32 },
            dcbaa,
            _scratch: scratch,
            cmd,
            events,
            _erst: erst,
            ev_deq: 0,
            ev_cycle: true,
            slots: Vec::new(),
            hids: Vec::new(),
        })
    }

    fn ports(&self) -> u32 {
        self.regs.read32(4) >> 24
    }

    fn ring_doorbell(&self, slot: u8, target: u8) {
        self.regs
            .write32(self.db + 4 * u64::from(slot), u32::from(target));
    }

    /// The next event, if there is one: `(param, status, control)`.
    fn next_event(&mut self) -> Option<(u64, u32, u32)> {
        let at = self.ev_deq * 16;
        fence();
        let control = self.events.load32(at + 12);
        if (control & 1 == 1) != self.ev_cycle {
            return None;
        }
        let param =
            u64::from(self.events.load32(at)) | (u64::from(self.events.load32(at + 4)) << 32);
        let status = self.events.load32(at + 8);
        self.ev_deq += 1;
        if self.ev_deq == TRBS {
            self.ev_deq = 0;
            self.ev_cycle = !self.ev_cycle;
        }
        let erdp = self.events.phys() + (self.ev_deq * 16) as u64;
        self.regs.write64(self.rt + 0x20 + 0x18, erdp | (1 << 3));
        Some((param, status, control))
    }

    /// Wait for the event of type `ty` about TRB `trb`; its completion
    /// code and control word. Other events (reports) are handled.
    fn wait_event(&mut self, ty: u32, trb: u64) -> Option<(u32, u32)> {
        let until = arch::timer::now_ns() + DEADLINE_NS;
        while arch::timer::now_ns() < until {
            if let Some((param, status, control)) = self.next_event() {
                let t = (control >> 10) & 0x3F;
                if t == ty && param == trb {
                    return Some((status >> 24, control));
                }
                if t == TRB_TRANSFER_EVENT {
                    self.on_transfer(status, control);
                }
            }
            core::hint::spin_loop();
        }
        None
    }

    fn command(&mut self, param: u64, control: u32) -> Option<u32> {
        let trb = self.cmd.push(param, 0, control);
        self.ring_doorbell(0, 0);
        match self.wait_event(TRB_COMMAND_DONE, trb)? {
            (CC_SUCCESS, c) => Some(c),
            _ => None,
        }
    }

    fn enumerate(&mut self) {
        let base = self.op + 0x400;
        for p in 0..self.ports() {
            let sc = base + 0x10 * u64::from(p);
            let v = self.regs.read32(sc);
            if v & 1 == 0 {
                continue;
            }
            // Reset the port (USB 2 needs it to enable; USB 3 is enabled
            // by link training, and a warm reset is not needed here).
            if v & 2 == 0 {
                // Keep PP, clear the change bits by writing them back.
                self.regs
                    .write32(sc, (v & 0x0E00_C3E0 & !0x2) | (1 << 9) | (1 << 4));
                spin(|| self.regs.read32(sc) & (1 << 21) != 0);
                let v = self.regs.read32(sc);
                self.regs
                    .write32(sc, (v & 0x0E00_C3E0 & !0x2) | (1 << 9) | (1 << 21));
            }
            let v = self.regs.read32(sc);
            if v & 2 == 0 {
                continue;
            }
            let speed = (v >> 10) & 0xF;
            if let Err(e) = self.attach(p as u8 + 1, speed) {
                println!("jako: usb port {}: {e}", p + 1);
            }
        }
    }

    /// Context `i` (0: input control, 1: slot, 2: EP0, ...) of an input
    /// context buffer.
    fn ctx(&self, i: usize) -> usize {
        i * self.csz
    }

    fn attach(&mut self, port: u8, speed: u32) -> Result<(), &'static str> {
        let c = self
            .command(0, TRB_ENABLE_SLOT << 10)
            .ok_or("Enable Slot failed")?;
        let slot = (c >> 24) as u8;
        let out = DmaBuf::new(1).ok_or("memory")?;
        self.dcbaa.store64(8 * usize::from(slot), out.phys());
        let ep0 = Ring::new().ok_or("memory")?;
        let input = DmaBuf::new(1).ok_or("memory")?;
        let mps: u32 = match speed {
            2 | 1 => 8, // low, full (FS may be 64; 8 is always valid to start)
            3 => 64,    // high
            _ => 512,   // super
        };
        input.store32(self.ctx(0) + 4, 0b11); // add slot and EP0
        input.store32(self.ctx(1), (speed << 20) | (1 << 27));
        input.store32(self.ctx(1) + 4, u32::from(port) << 16);
        input.store32(self.ctx(2) + 4, (3 << 1) | (4 << 3) | (mps << 16));
        input.store64(self.ctx(2) + 8, ep0.phys() | 1);
        input.store32(self.ctx(2) + 16, 8);
        self.command(
            input.phys(),
            (TRB_ADDRESS_DEVICE << 10) | (u32::from(slot) << 24),
        )
        .ok_or("Address Device failed")?;
        self.slots.push((slot, out, ep0));
        // Device descriptor, then the whole configuration.
        let buf = DmaBuf::new(1).ok_or("memory")?;
        self.control(slot, 0x80, 6, 0x0100, 0, 18, Some(&buf))?;
        let total = self.config(slot, &buf)?;
        if usize::from(total) > 4096 {
            return Err("configuration too long");
        }
        let mut cfg = alloc::vec![0u8; usize::from(total)];
        buf.read(0, &mut cfg);
        self.setup_hid(slot, speed, &cfg)
    }

    fn config(&mut self, slot: u8, buf: &DmaBuf) -> Result<u16, &'static str> {
        self.control(slot, 0x80, 6, 0x0200, 0, 9, Some(buf))?;
        let total = buf.load16(2);
        self.control(slot, 0x80, 6, 0x0200, 0, total, Some(buf))?;
        Ok(total)
    }

    /// A control transfer on EP0.
    #[allow(clippy::too_many_arguments)]
    fn control(
        &mut self,
        slot: u8,
        request_type: u8,
        request: u8,
        value: u16,
        index: u16,
        length: u16,
        data: Option<&DmaBuf>,
    ) -> Result<(), &'static str> {
        let i = self
            .slots
            .iter()
            .position(|s| s.0 == slot)
            .ok_or("no slot")?;
        let setup = u64::from(request_type)
            | (u64::from(request) << 8)
            | (u64::from(value) << 16)
            | (u64::from(index) << 32)
            | (u64::from(length) << 48);
        let into = request_type & 0x80 != 0;
        let trt = match (data.is_some() && length > 0, into) {
            (false, _) => 0,
            (true, false) => 2,
            (true, true) => 3,
        };
        let ring = &mut self.slots[i].2;
        ring.push(setup, 8, (TRB_SETUP << 10) | (1 << 6) | (trt << 16));
        if let (Some(d), true) = (data, length > 0) {
            ring.push(
                d.phys(),
                u32::from(length),
                (TRB_DATA << 10) | (u32::from(into) << 16),
            );
        }
        let status_in = !(into && length > 0);
        let last = ring.push(
            0,
            0,
            (TRB_STATUS << 10) | (1 << 5) | (u32::from(status_in) << 16),
        );
        self.ring_doorbell(slot, 1);
        match self.wait_event(TRB_TRANSFER_EVENT, last) {
            Some((CC_SUCCESS | CC_SHORT_PACKET, _)) => Ok(()),
            Some(_) => Err("control transfer failed"),
            None => Err("control transfer timed out"),
        }
    }

    fn setup_hid(&mut self, slot: u8, speed: u32, cfg: &[u8]) -> Result<(), &'static str> {
        let config_value = *cfg.get(5).ok_or("short configuration")?;
        // Walk the descriptors: the first boot HID interface and its
        // interrupt IN endpoint.
        let mut at = 0;
        let mut iface: Option<(u8, Kind)> = None;
        let mut found = None;
        while at + 2 <= cfg.len() {
            let len = usize::from(cfg[at]);
            if len < 2 || at + len > cfg.len() {
                break;
            }
            let d = &cfg[at..at + len];
            match (d[1], len) {
                (4, 9..) => {
                    iface = match (d[5], d[6], d[7]) {
                        (3, 1, 1) => Some((d[2], Kind::Keyboard)),
                        (3, 1, 2) => Some((d[2], Kind::Mouse)),
                        _ => None,
                    };
                }
                (5, 7..) if found.is_none() => {
                    if let Some((num, kind)) = iface
                        && d[2] & 0x80 != 0
                        && d[3] & 3 == 3
                    {
                        let mps = u16::from_le_bytes([d[4], d[5]]) & 0x7FF;
                        found = Some((num, kind, d[2] & 0xF, mps, d[6]));
                    }
                }
                _ => {}
            }
            at += len;
        }
        let Some((num, kind, ep, mps, interval)) = found else {
            return Err("not a boot keyboard or mouse");
        };
        self.control(slot, 0x00, 9, u16::from(config_value), 0, 0, None)?;
        // Boot protocol, and reports only on change.
        self.control(slot, 0x21, 0x0B, 0, u16::from(num), 0, None)?;
        let _ = self.control(slot, 0x21, 0x0A, 0, u16::from(num), 0, None);
        let dci = 2 * ep + 1;
        let ring = Ring::new().ok_or("memory")?;
        let input = DmaBuf::new(1).ok_or("memory")?;
        input.store32(self.ctx(0) + 4, 1 | (1 << dci));
        let port = {
            let out = &self.slots.iter().find(|s| s.0 == slot).ok_or("no slot")?.1;
            (out.load32(4) >> 16) & 0xFF
        };
        input.store32(self.ctx(1), (speed << 20) | (u32::from(dci) << 27));
        input.store32(self.ctx(1) + 4, port << 16);
        // Interval: 125 us units as 2^n. Full/low speed give ms.
        let exp = match speed {
            1 | 2 => 3 + (u32::from(interval.max(1))).ilog2(),
            _ => u32::from(interval.clamp(1, 16)) - 1,
        }
        .min(15);
        let e = self.ctx(1 + usize::from(dci));
        input.store32(e, exp << 16);
        input.store32(e + 4, (3 << 1) | (7 << 3) | (u32::from(mps) << 16));
        input.store64(e + 8, ring.phys() | 1);
        input.store32(e + 16, u32::from(mps) | (u32::from(mps) << 16));
        self.command(
            input.phys(),
            (TRB_CONFIGURE_EP << 10) | (u32::from(slot) << 24),
        )
        .ok_or("Configure Endpoint failed")?;
        let mut hid = Hid {
            kind,
            slot,
            dci,
            ring,
            report: DmaBuf::new(1).ok_or("memory")?,
            last: [0; 8],
        };
        self.queue(&mut hid);
        self.hids.push(hid);
        Ok(())
    }

    fn queue(&self, hid: &mut Hid) {
        hid.ring.push(
            hid.report.phys(),
            8,
            (TRB_NORMAL << 10) | (1 << 5) | (1 << 2),
        );
        self.ring_doorbell(hid.slot, hid.dci);
    }

    fn drain(&mut self) {
        while let Some((_, status, control)) = self.next_event() {
            if (control >> 10) & 0x3F == TRB_TRANSFER_EVENT {
                self.on_transfer(status, control);
            }
        }
    }

    fn on_transfer(&mut self, status: u32, control: u32) {
        let slot = (control >> 24) as u8;
        let dci = ((control >> 16) & 0x1F) as u8;
        let Some(i) = self
            .hids
            .iter()
            .position(|h| h.slot == slot && h.dci == dci)
        else {
            return;
        };
        let mut hid = self.hids.swap_remove(i);
        let code = status >> 24;
        if code == CC_SUCCESS || code == CC_SHORT_PACKET {
            let mut r = [0u8; 8];
            hid.report.read(0, &mut r);
            match hid.kind {
                Kind::Keyboard => {
                    keyboard_report(&hid.last, &r);
                    hid.last = r;
                }
                Kind::Mouse => crate::input::usb_pointer(
                    r[0] & 7,
                    i32::from(r[1] as i8),
                    i32::from(r[2] as i8),
                ),
            }
        }
        self.queue(&mut hid);
        self.hids.push(hid);
    }
}

/// Set-1 scancode of HID usage `u`: `(code, extended)`.
fn scancode(u: u8) -> Option<(u8, bool)> {
    const LETTERS: [u8; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    const KEYPAD: [u8; 9] = [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49];
    let plain = |c| Some((c, false));
    let ext = |c| Some((c, true));
    match u {
        0x04..=0x1D => plain(LETTERS[usize::from(u - 0x04)]),
        0x1E..=0x27 => plain(u - 0x1E + 0x02),
        0x28 => plain(0x1C),
        0x29 => plain(0x01),
        0x2A => plain(0x0E),
        0x2B => plain(0x0F),
        0x2C => plain(0x39),
        0x2D => plain(0x0C),
        0x2E => plain(0x0D),
        0x2F => plain(0x1A),
        0x30 => plain(0x1B),
        0x31 | 0x32 => plain(0x2B),
        0x33 => plain(0x27),
        0x34 => plain(0x28),
        0x35 => plain(0x29),
        0x36 => plain(0x33),
        0x37 => plain(0x34),
        0x38 => plain(0x35),
        0x39 => plain(0x3A),
        0x3A..=0x43 => plain(u - 0x3A + 0x3B),
        0x44 => plain(0x57),
        0x45 => plain(0x58),
        0x47 => plain(0x46),
        0x49 => ext(0x52),
        0x4A => ext(0x47),
        0x4B => ext(0x49),
        0x4C => ext(0x53),
        0x4D => ext(0x4F),
        0x4E => ext(0x51),
        0x4F => ext(0x4D),
        0x50 => ext(0x4B),
        0x51 => ext(0x50),
        0x52 => ext(0x48),
        0x53 => plain(0x45),
        0x54 => ext(0x35),
        0x55 => plain(0x37),
        0x56 => plain(0x4A),
        0x57 => plain(0x4E),
        0x58 => ext(0x1C),
        0x59..=0x61 => plain(KEYPAD[usize::from(u - 0x59)]),
        0x62 => plain(0x52),
        0x63 => plain(0x53),
        0x64 => plain(0x56),
        _ => None,
    }
}

/// Modifier bit `i` of a report: its set-1 scancode.
const MODIFIERS: [(u8, bool); 8] = [
    (0x1D, false),
    (0x2A, false),
    (0x38, false),
    (0x5B, true),
    (0x1D, true),
    (0x36, false),
    (0x38, true),
    (0x5C, true),
];

fn emit(out: &mut Vec<u8>, (code, ext): (u8, bool), up: bool) {
    if ext {
        out.push(0xE0);
    }
    out.push(if up { code | 0x80 } else { code });
}

/// Scancodes for the change from report `old` to `new`.
pub fn keyboard_bytes(old: &[u8; 8], new: &[u8; 8]) -> Vec<u8> {
    let mut out = Vec::new();
    // Rollover error (all keys 0x01): ignore the report.
    if new[2..].iter().all(|&k| k == 1) {
        return out;
    }
    for (i, m) in MODIFIERS.iter().enumerate() {
        let (was, is) = (old[0] & (1 << i) != 0, new[0] & (1 << i) != 0);
        if was != is {
            emit(&mut out, *m, was);
        }
    }
    for &k in &old[2..] {
        if k > 3
            && !new[2..].contains(&k)
            && let Some(s) = scancode(k)
        {
            emit(&mut out, s, true);
        }
    }
    for &k in &new[2..] {
        if k > 3
            && !old[2..].contains(&k)
            && let Some(s) = scancode(k)
        {
            emit(&mut out, s, false);
        }
    }
    out
}

fn keyboard_report(old: &[u8; 8], new: &[u8; 8]) {
    for b in keyboard_bytes(old, new) {
        crate::input::usb_key_byte(b);
    }
}
