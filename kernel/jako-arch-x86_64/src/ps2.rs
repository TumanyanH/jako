// SPDX-License-Identifier: GPL-2.0-only
//! The PS/2 keyboard and mouse (i8042).
//!
//! With an I/O APIC (U2), [`enable_interrupts`] turns on the mouse and both
//! interrupts (IRQ 1 and IRQ 12): every byte is handed to the kernel's
//! callback in interrupt context, marked keyboard or mouse. Without one
//! (M8c), the kernel polls the output buffer from CPU 0's tick ([`poll`]),
//! keyboard only. Firmware leaves the controller translating to scancode
//! set 1.

use crate::port::Port8;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

const STATUS_OUTPUT_FULL: u8 = 1 << 0;
const STATUS_AUX: u8 = 1 << 5;
/// Reads per poll at most, so a stuck controller can't stall the tick.
const MAX_READS: usize = 16;

static ABSENT: AtomicBool = AtomicBool::new(false);

fn status() -> Port8 {
    // SAFETY: 0x64 is the i8042 status/command port on every PC; reading it
    // has no side effects.
    unsafe { Port8::new(0x64) }
}

fn data() -> Port8 {
    // SAFETY: 0x60 is the i8042 data port; reading it pops one byte from
    // the controller's output buffer, which is what we want.
    unsafe { Port8::new(0x60) }
}

/// Collect pending scancode bytes into `out`; returns how many.
pub fn poll(out: &mut [u8]) -> usize {
    if ABSENT.load(Ordering::Relaxed) {
        return 0;
    }
    let mut n = 0;
    for _ in 0..MAX_READS {
        let s = status().read();
        if s == 0xFF {
            // No controller decodes the port.
            ABSENT.store(true, Ordering::Relaxed);
            return n;
        }
        if s & STATUS_OUTPUT_FULL == 0 {
            break;
        }
        let byte = data().read();
        if s & STATUS_AUX != 0 {
            continue;
        }
        if let Some(slot) = out.get_mut(n) {
            *slot = byte;
            n += 1;
        }
    }
    n
}

static IRQ_MODE: AtomicBool = AtomicBool::new(false);
/// The kernel's byte callback, a `fn(u8, bool)`.
static ON_BYTE: AtomicUsize = AtomicUsize::new(0);
const STATUS_INPUT_FULL: u8 = 1 << 1;

fn wait_writable() -> bool {
    for _ in 0..100_000 {
        if status().read() & STATUS_INPUT_FULL == 0 {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

fn read_timeout() -> Option<u8> {
    for _ in 0..100_000 {
        if status().read() & STATUS_OUTPUT_FULL != 0 {
            return Some(data().read());
        }
        core::hint::spin_loop();
    }
    None
}

fn command(c: u8) -> bool {
    if !wait_writable() {
        return false;
    }
    // SAFETY: writing 0x64 sends a command to the i8042 controller.
    unsafe { Port8::new(0x64) }.write(c);
    true
}

fn write_data(b: u8) -> bool {
    if !wait_writable() {
        return false;
    }
    data().write(b);
    true
}

/// Send `b` to the mouse and wait for its acknowledgement (0xFA).
fn mouse_command(b: u8) -> bool {
    if !(command(0xD4) && write_data(b)) {
        return false;
    }
    for _ in 0..4 {
        match read_timeout() {
            Some(0xFA) => return true,
            Some(_) => continue,
            None => return false,
        }
    }
    false
}

/// Turn on the mouse and the keyboard and mouse interrupts, delivered to
/// `on_byte(byte, from_mouse)` through the I/O APIC.
pub fn enable_interrupts(on_byte: fn(u8, bool)) -> Result<(), &'static str> {
    if ABSENT.load(Ordering::Relaxed) || status().read() == 0xFF {
        return Err("no i8042");
    }
    ON_BYTE.store(on_byte as usize, Ordering::Release);
    crate::cpu::without_interrupts(|| {
        while status().read() & STATUS_OUTPUT_FULL != 0 {
            let _ = data().read();
        }
        if !command(0xA8) {
            return Err("i8042 does not take commands");
        }
        // Defaults (100 samples/s, 4 counts/mm), then streaming. A machine
        // without a mouse just never sends one.
        let _ = mouse_command(0xF6);
        let _ = mouse_command(0xF4);
        if !command(0x20) {
            return Err("cannot read the i8042 configuration");
        }
        let config = read_timeout().ok_or("no i8042 configuration")?;
        // Both interrupts on, both clocks on; translation as it was.
        let config = (config | 0b11) & !(0b11 << 4);
        if !(command(0x60) && write_data(config)) {
            return Err("cannot write the i8042 configuration");
        }
        Ok(())
    })?;
    let vector = crate::irq::register(on_irq).ok_or("no free vector")?;
    crate::acpi::route_isa(1, vector).map_err(|_| "keyboard IRQ not routed")?;
    crate::acpi::route_isa(12, vector).map_err(|_| "mouse IRQ not routed")?;
    IRQ_MODE.store(true, Ordering::Release);
    Ok(())
}

/// Whether bytes arrive by interrupt (else [`poll`]).
pub fn irq_mode() -> bool {
    IRQ_MODE.load(Ordering::Acquire)
}

fn on_irq() {
    let raw = ON_BYTE.load(Ordering::Acquire);
    for _ in 0..MAX_READS {
        let s = status().read();
        if s & STATUS_OUTPUT_FULL == 0 {
            break;
        }
        let byte = data().read();
        if raw != 0 {
            // SAFETY: only `enable_interrupts` stores into ON_BYTE, and it
            // stores the address of a `fn(u8, bool)`.
            let f: fn(u8, bool) = unsafe { core::mem::transmute::<usize, fn(u8, bool)>(raw) };
            f(byte, s & STATUS_AUX != 0);
        }
    }
}

/// Make the controller deliver `byte` as if the keyboard (or, with
/// `mouse`, the mouse) had sent it: it then raises the same interrupt as
/// for a real one (tests drive the interrupt path with this).
pub fn inject(byte: u8, mouse: bool) -> bool {
    crate::cpu::without_interrupts(|| command(if mouse { 0xD3 } else { 0xD2 }) && write_data(byte))
}
