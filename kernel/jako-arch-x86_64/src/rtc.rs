// SPDX-License-Identifier: GPL-2.0-only
//! The CMOS real-time clock (M13a): raw registers, read consistently.

use crate::port::Port8;

fn cmos(index: u8) -> u8 {
    // SAFETY: 0x70 is the CMOS index port. Bit 7 of the index is the NMI
    // mask, which stays clear; selecting a register has no other effect.
    unsafe { Port8::new(0x70).write(index & 0x7F) };
    // SAFETY: 0x71 is the CMOS data port; reading the selected register
    // has no side effect.
    unsafe { Port8::new(0x71).read() }
}

fn snapshot(century: u8) -> ([u8; 6], u8) {
    let raw = [cmos(0), cmos(2), cmos(4), cmos(7), cmos(8), cmos(9)];
    let c = if century != 0 { cmos(century) } else { 0 };
    (raw, c)
}

/// `([sec, min, hour, day, month, year], century, status B)`: read when
/// no update is in progress, and again until two reads agree.
/// `century_index` is the FADT's (0: none).
pub fn read(century_index: u8) -> ([u8; 6], u8, u8) {
    let mut last = None;
    for _ in 0..100 {
        let mut spins = 0;
        while cmos(0x0A) & 0x80 != 0 && spins < 1_000_000 {
            spins += 1;
            core::hint::spin_loop();
        }
        let now = snapshot(century_index);
        if last == Some(now) {
            break;
        }
        last = Some(now);
    }
    let (raw, c) = last.unwrap_or(([0; 6], 0));
    (raw, c, cmos(0x0B))
}
