// SPDX-License-Identifier: GPL-2.0-only
//! Legacy 8259 PIC: remapped away from the exception vectors and fully masked.
//! Jako uses the local APIC (and, later, the I/O APIC) instead.

use crate::port::Port8;
use crate::trap::PIC_BASE;

fn port(p: u16) -> Port8 {
    // SAFETY: 0x20/0x21 and 0xA0/0xA1 are the standard 8259 command and data
    // ports; writing them only affects the PICs.
    unsafe { Port8::new(p) }
}

/// Remap both PICs to `PIC_BASE..PIC_BASE + 16` and mask every line.
pub(crate) fn disable() {
    let (cmd1, data1, cmd2, data2) = (port(0x20), port(0x21), port(0xA0), port(0xA1));
    cmd1.write(0x11); // ICW1: init, ICW4 follows
    cmd2.write(0x11);
    data1.write(PIC_BASE); // ICW2: vector offsets
    data2.write(PIC_BASE + 8);
    data1.write(0x04); // ICW3: slave on IRQ2
    data2.write(0x02);
    data1.write(0x01); // ICW4: 8086 mode
    data2.write(0x01);
    data1.write(0xFF); // mask everything
    data2.write(0xFF);
}
