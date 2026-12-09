// SPDX-License-Identifier: GPL-2.0-only
//! Scripted input (M7): a virtual keyboard that replays a session script,
//! and the render marks that measure trigger-to-first-render latency.
//!
//! A session is a list of key presses `(code, think time)`. The keyboard
//! releases key *k* a think time after the app marked step *k − 1* as
//! rendered ([`mark`]), the way a user reads a note before pressing the
//! next key. Step 0 is the app start, measured from [`start`].
//!
//! - `INPUT_READ` ([`read`]) blocks until the next key is released and
//!   returns its code, or `NoEnt` once the script is done. Before it blocks
//!   it lets speculation run on the coming key (`spec::before_trigger`),
//!   and when a key arrives it is fed to the learner as `Input(code)`.
//! - `MARK` ([`mark`]) records that the current step is on screen. Its
//!   latency is from the key's release (or the start) to the mark.
//!
//! Releases happen on CPU 0's 1 ms tick ([`on_tick`]).

use crate::arch;
use crate::arch::sync::IrqSpinLock;
use crate::arch::task::ThreadId;
use crate::proc;
use crate::spec;
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use jako_abi::Errno;

/// One rendered step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    /// 0 for the app start, then one per key.
    pub step: u32,
    /// From the key's release (or the session start) to the mark.
    pub latency_ns: u64,
    /// What the app reported (jdocs: a checksum of the rendered text).
    pub value: u64,
}

struct Input {
    active: bool,
    pending: VecDeque<(u16, u64)>,
    /// When the next key is released.
    release_at: Option<u64>,
    /// A released key not yet read, with its release time.
    ready: Option<(u16, u64)>,
    /// The time the current step began (start or release).
    step_from: u64,
    step: u32,
    reader: Option<ThreadId>,
    marks: Vec<Mark>,
}

static INPUT: IrqSpinLock<Input> = IrqSpinLock::new(Input {
    active: false,
    pending: VecDeque::new(),
    release_at: None,
    ready: None,
    step_from: 0,
    step: 0,
    reader: None,
    marks: Vec::new(),
});

/// Begin a session with `steps` (`(code, think_ms)`), now.
pub fn start(steps: &[(u16, u32)]) {
    let mut i = INPUT.lock();
    i.active = true;
    i.pending = steps
        .iter()
        .map(|&(c, t)| (c, u64::from(t) * 1_000_000))
        .collect();
    i.release_at = None;
    i.ready = None;
    i.step_from = arch::timer::now_ns();
    i.step = 0;
    i.reader = None;
    i.marks.clear();
}

/// End the session and return its marks.
pub fn finish() -> Vec<Mark> {
    let mut i = INPUT.lock();
    i.active = false;
    i.pending.clear();
    i.release_at = None;
    i.ready = None;
    i.reader = None;
    core::mem::take(&mut i.marks)
}

/// `MARK`: the current step is rendered; `value` is the app's checksum.
pub fn mark(value: u64) {
    let now = arch::timer::now_ns();
    let mut i = INPUT.lock();
    if !i.active {
        return;
    }
    let m = Mark {
        step: i.step,
        latency_ns: now.saturating_sub(i.step_from),
        value,
    };
    if i.marks.try_reserve(1).is_ok() {
        i.marks.push(m);
    }
    i.release_at = i.pending.front().map(|&(_, think)| now + think);
}

/// `INPUT_READ`: the next key's code, blocking until it is released.
/// `NoEnt` when the script is done (or there is no session).
pub fn read() -> Result<u16, Errno> {
    let me = arch::task::current();
    let mut predicted = false;
    loop {
        let got = arch::cpu::without_interrupts(|| {
            let mut i = INPUT.lock();
            if !i.active {
                return Err(Errno::NoEnt);
            }
            if let Some((code, at)) = i.ready.take() {
                i.step += 1;
                i.step_from = at;
                return Ok(Some(code));
            }
            if i.pending.is_empty() {
                return Err(Errno::NoEnt);
            }
            i.reader = Some(me);
            Ok(None)
        })?;
        if let Some(code) = got {
            spec::on_trigger(jako_learner::Trigger::Input(code));
            return Ok(code);
        }
        if !predicted {
            predicted = true;
            spec::before_trigger(jako_learner::Trigger::Input(0));
        }
        proc::block_current();
    }
}

// ---- The desktop keyboard (M8c) ------------------------------------------

/// Whether keys go to the desktop session.
static DESKTOP: AtomicBool = AtomicBool::new(false);
/// Ticks since the last clock event.
static CLOCK_TICKS: AtomicU64 = AtomicU64::new(0);

struct Kbd {
    /// The previous byte was the `0xE0` prefix.
    extended: bool,
    shift: bool,
    ctrl: bool,
    alt: bool,
    /// Ctrl+Alt+Delete was pressed: power off.
    power_off: bool,
}

static KBD: IrqSpinLock<Kbd> = IrqSpinLock::new(Kbd {
    extended: false,
    shift: false,
    ctrl: false,
    alt: false,
    power_off: false,
});

/// Route the keyboard to the desktop (or stop).
pub fn set_desktop(on: bool) {
    DESKTOP.store(on, Ordering::Relaxed);
}

/// A key for the desktop, as if it had been typed: a step boundary, then
/// delivered (or, for [`jako_abi::keys::UNDO`], the undo hotkey).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn inject(code: u16) {
    crate::undo::post_key(code);
}

/// Scancode set 1 make codes to characters: (plain, shifted).
const SET1: &[(u8, u8, u8)] = &[
    (0x02, b'1', b'!'),
    (0x03, b'2', b'@'),
    (0x04, b'3', b'#'),
    (0x05, b'4', b'$'),
    (0x06, b'5', b'%'),
    (0x07, b'6', b'^'),
    (0x08, b'7', b'&'),
    (0x09, b'8', b'*'),
    (0x0A, b'9', b'('),
    (0x0B, b'0', b')'),
    (0x0C, b'-', b'_'),
    (0x0D, b'=', b'+'),
    (0x10, b'q', b'Q'),
    (0x11, b'w', b'W'),
    (0x12, b'e', b'E'),
    (0x13, b'r', b'R'),
    (0x14, b't', b'T'),
    (0x15, b'y', b'Y'),
    (0x16, b'u', b'U'),
    (0x17, b'i', b'I'),
    (0x18, b'o', b'O'),
    (0x19, b'p', b'P'),
    (0x1A, b'[', b'{'),
    (0x1B, b']', b'}'),
    (0x1E, b'a', b'A'),
    (0x1F, b's', b'S'),
    (0x20, b'd', b'D'),
    (0x21, b'f', b'F'),
    (0x22, b'g', b'G'),
    (0x23, b'h', b'H'),
    (0x24, b'j', b'J'),
    (0x25, b'k', b'K'),
    (0x26, b'l', b'L'),
    (0x27, b';', b':'),
    (0x28, b'\'', b'"'),
    (0x29, b'`', b'~'),
    (0x2B, b'\\', b'|'),
    (0x2C, b'z', b'Z'),
    (0x2D, b'x', b'X'),
    (0x2E, b'c', b'C'),
    (0x2F, b'v', b'V'),
    (0x30, b'b', b'B'),
    (0x31, b'n', b'N'),
    (0x32, b'm', b'M'),
    (0x33, b',', b'<'),
    (0x34, b'.', b'>'),
    (0x35, b'/', b'?'),
    (0x39, b' ', b' '),
];

/// Decode one scancode byte; returns a key code on a key press.
fn decode(k: &mut Kbd, byte: u8) -> Option<u16> {
    if byte == 0xE0 {
        k.extended = true;
        return None;
    }
    let extended = core::mem::take(&mut k.extended);
    let release = byte & 0x80 != 0;
    let code = byte & 0x7F;
    if code == 0x2A || code == 0x36 {
        k.shift = !release;
        return None;
    }
    // Left and right (0xE0-prefixed) Ctrl and Alt.
    if code == 0x1D {
        k.ctrl = !release;
        return None;
    }
    if code == 0x38 {
        k.alt = !release;
        return None;
    }
    // Ctrl+Alt+Delete (either Delete key) powers off.
    if code == 0x53 && !release && k.ctrl && k.alt {
        k.power_off = true;
        return None;
    }
    if release {
        return None;
    }
    use jako_abi::keys as K;
    let ctrl_alt = if k.ctrl { K::CTRL } else { 0 } | if k.alt { K::ALT } else { 0 };
    let shift = if k.shift { K::SHIFT } else { 0 };
    // Keys Shift doesn't change carry it as a modifier (U5).
    let with_mods = |c: u16| Some(c | ctrl_alt | shift);
    if extended {
        return match code {
            0x48 => with_mods(K::UP),
            0x50 => with_mods(K::DOWN),
            0x4B => with_mods(K::LEFT),
            0x4D => with_mods(K::RIGHT),
            0x47 => with_mods(K::HOME),
            0x4F => with_mods(K::END),
            0x49 => with_mods(K::PAGE_UP),
            0x51 => with_mods(K::PAGE_DOWN),
            0x52 => with_mods(K::INSERT),
            0x53 => with_mods(K::DELETE),
            // Keypad Enter and /.
            0x1C => with_mods(K::ENTER),
            0x35 => Some(u16::from(b'/') | ctrl_alt),
            _ => None,
        };
    }
    match code {
        0x01 => with_mods(K::ESCAPE),
        0x0E => with_mods(K::BACKSPACE),
        0x0F => with_mods(K::TAB),
        0x1C => with_mods(K::ENTER),
        0x58 => Some(K::UNDO),
        // F1..F4: workspaces (U3).
        0x3B..=0x3E => Some(K::WORKSPACE + u16::from(code - 0x3B)),
        // F5, F6, F7: start Files, Settings, Terminal (U4, U5).
        0x3F..=0x41 => Some(K::LAUNCH + u16::from(code - 0x3F)),
        // F8, F9, F10 and F11 go to the app (U5).
        0x42..=0x44 => with_mods(K::F8 + u16::from(code - 0x42)),
        0x57 => with_mods(K::F8 + 3),
        c => SET1
            .iter()
            .find(|e| e.0 == c)
            .map(|e| u16::from(if k.shift { e.2 } else { e.1 }) | ctrl_alt),
    }
}

/// Mouse packet assembly (U2).
struct Mouse {
    bytes: [u8; 3],
    have: usize,
}

static MOUSE: IrqSpinLock<Mouse> = IrqSpinLock::new(Mouse {
    bytes: [0; 3],
    have: 0,
});

/// Turn on interrupt-driven PS/2 input (U2): the keyboard and the mouse
/// arrive through the I/O APIC. Without one, the keyboard stays polled.
pub fn init_ps2() -> Result<(), &'static str> {
    arch::ps2::enable_interrupts(on_ps2_byte)
}

/// One set-1 scancode byte from a USB keyboard (M13a; CPU 0's tick).
pub fn usb_key_byte(byte: u8) {
    on_ps2_byte(byte, false);
}

/// A USB mouse report (M13a): buttons, and motion with y growing down.
pub fn usb_pointer(buttons: u8, dx: i32, dy: i32) {
    if DESKTOP.load(Ordering::Relaxed) {
        crate::undo::post_pointer(buttons & 7, dx, dy);
    }
}

/// One byte from the i8042 (interrupt context).
fn on_ps2_byte(byte: u8, mouse: bool) {
    if !DESKTOP.load(Ordering::Relaxed) {
        return;
    }
    if mouse {
        on_mouse_byte(byte);
        return;
    }
    let (code, power_off) = {
        let Some(mut k) = KBD.try_lock_for(1) else {
            return;
        };
        let c = decode(&mut k, byte);
        (c, core::mem::take(&mut k.power_off))
    };
    if power_off {
        println!("jako: Ctrl+Alt+Delete: powering off");
        crate::power_off();
    }
    if let Some(c) = code {
        crate::undo::post_key(c);
    }
}

/// Assemble 3-byte PS/2 mouse packets. The first byte always has bit 3
/// set: a byte without it where a packet should start is dropped, which
/// resynchronizes after a lost byte.
fn on_mouse_byte(byte: u8) {
    let packet = {
        let Some(mut m) = MOUSE.try_lock_for(1) else {
            return;
        };
        if m.have == 0 && byte & 0x08 == 0 {
            return;
        }
        let i = m.have;
        if let Some(slot) = m.bytes.get_mut(i) {
            *slot = byte;
        }
        m.have += 1;
        if m.have < 3 {
            return;
        }
        m.have = 0;
        m.bytes
    };
    let [b0, b1, b2] = packet;
    // Overflowed packets carry no usable motion.
    if b0 & 0xC0 != 0 {
        return;
    }
    let dx = i32::from(b1) - if b0 & 0x10 != 0 { 256 } else { 0 };
    let dy = i32::from(b2) - if b0 & 0x20 != 0 { 256 } else { 0 };
    // PS/2 counts up as the mouse moves away; the screen's y grows down.
    crate::undo::post_pointer(b0 & 0x07, dx, -dy);
}

/// The desktop part of CPU 0's tick: keyboard bytes (when not by
/// interrupt) and the clock.
fn desktop_tick() {
    crate::usb::poll();
    let mut bytes = [0u8; 16];
    let n = if arch::ps2::irq_mode() {
        0
    } else {
        arch::ps2::poll(&mut bytes)
    };
    if n > 0 {
        let mut codes = Vec::new();
        let mut power_off = false;
        if let Some(mut k) = KBD.try_lock_for(1) {
            for &b in bytes.get(..n).unwrap_or(&[]) {
                if let Some(c) = decode(&mut k, b) {
                    codes.push(c);
                }
            }
            power_off = core::mem::take(&mut k.power_off);
        }
        if power_off {
            println!("jako: Ctrl+Alt+Delete: powering off");
            // Under QEMU (isa-debug-exit) this exits; elsewhere ACPI S5.
            crate::power_off();
        }
        for c in codes {
            crate::undo::post_key(c);
        }
    }
    if CLOCK_TICKS.fetch_add(1, Ordering::Relaxed) + 1 >= 1000 {
        CLOCK_TICKS.store(0, Ordering::Relaxed);
        crate::undo::post_event(jako_abi::keys::TICK);
    }
}

/// CPU 0's tick: release the next key when its think time is over.
pub fn on_tick() {
    if DESKTOP.load(Ordering::Relaxed) {
        desktop_tick();
    }
    let now = arch::timer::now_ns();
    let wake = {
        let Some(mut i) = INPUT.try_lock_for(1) else {
            return;
        };
        match i.release_at {
            Some(t) if t <= now && i.ready.is_none() => {
                i.release_at = None;
                match i.pending.pop_front() {
                    Some((code, _)) => {
                        i.ready = Some((code, now));
                        i.reader.take()
                    }
                    None => None,
                }
            }
            _ => None,
        }
    };
    if let Some(t) = wake {
        proc::wake(t);
    }
}
