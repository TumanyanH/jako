// SPDX-License-Identifier: GPL-2.0-only
//! 16550 UART driver for COM1, the early kernel console.
//!
//! Each `write_str` holds an interrupt-safe lock, so lines from different
//! contexts don't interleave mid-string. If the lock can't be taken (e.g. a
//! panic while printing), output proceeds unlocked rather than hanging.

use crate::port::Port8;
use crate::sync::IrqSpinLock;
use core::fmt;

const COM1: u16 = 0x3F8;

/// Offsets of the 16550 registers from the base port.
const DATA: u16 = 0;
const INT_ENABLE: u16 = 1;
const FIFO_CTRL: u16 = 2;
const LINE_CTRL: u16 = 3;
const MODEM_CTRL: u16 = 4;
const LINE_STATUS: u16 = 5;

const LSR_TX_EMPTY: u8 = 1 << 5;

static LOCK: IrqSpinLock<()> = IrqSpinLock::new(());

fn reg(offset: u16) -> Port8 {
    // SAFETY: COM1 (0x3F8..=0x3FF) is the standard PC serial port. These
    // registers are byte-wide and have no effect beyond the UART.
    unsafe { Port8::new(COM1 + offset) }
}

/// Initialize COM1 as 115200 baud, 8N1, FIFO enabled, no interrupts.
pub(crate) fn init() {
    reg(INT_ENABLE).write(0x00); // no UART interrupts
    reg(LINE_CTRL).write(0x80); // DLAB on: next two writes set the divisor
    reg(DATA).write(0x01); // divisor low byte: 115200 baud
    reg(INT_ENABLE).write(0x00); // divisor high byte
    reg(LINE_CTRL).write(0x03); // DLAB off, 8 data bits, no parity, 1 stop bit
    reg(FIFO_CTRL).write(0xC7); // enable and clear FIFOs, 14-byte threshold
    reg(MODEM_CTRL).write(0x03); // DTR + RTS
}

fn write_byte(byte: u8) {
    // Bounded wait: if the UART never drains (absent device), drop the byte
    // rather than hanging the kernel.
    for _ in 0..100_000 {
        if reg(LINE_STATUS).read() & LSR_TX_EMPTY != 0 {
            reg(DATA).write(byte);
            return;
        }
        core::hint::spin_loop();
    }
}

/// Write raw bytes (e.g. user output) to the console, translating `\n` to `\r\n`.
pub fn write_bytes(bytes: &[u8]) {
    let _guard = LOCK.try_lock_for(10_000_000);
    for &byte in bytes {
        if byte == b'\n' {
            write_byte(b'\r');
        }
        write_byte(byte);
    }
}

/// Zero-sized handle to the serial console, implementing [`fmt::Write`].
#[derive(Debug, Default, Clone, Copy)]
pub struct Serial;

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let _guard = LOCK.try_lock_for(10_000_000);
        for byte in s.bytes() {
            if byte == b'\n' {
                write_byte(b'\r');
            }
            write_byte(byte);
        }
        Ok(())
    }
}
