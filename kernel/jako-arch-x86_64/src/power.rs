// SPDX-License-Identifier: GPL-2.0-only
//! Power-off and reset through ACPI (M13a).
//!
//! - **Off:** S5. `SLP_TYPa`/`SLP_TYPb` come from `\_S5` in the DSDT (or
//!   an SSDT), decoded by `jako_acpi::s5` without an AML interpreter;
//!   `SLP_TYP | SLP_EN` goes to the PM1a (and PM1b) control registers,
//!   after entering ACPI mode through `SMI_CMD` if the firmware left it
//!   off.
//! - **Reset:** the FADT's reset register when the platform has one, then
//!   the classic fallbacks: port 0xCF9 and the i8042's reset line.

use crate::acpi;
use crate::port::{Port8, Port16};
use jako_acpi::{Gas, space};

const SLP_EN: u16 = 1 << 13;
const SCI_EN: u16 = 1;

fn port16(p: u32) -> Option<Port16> {
    let p = u16::try_from(p).ok().filter(|&p| p != 0)?;
    // SAFETY: the port is a PM1 control register the FADT names; reading
    // it and writing sleep values only affect the platform's power state.
    Some(unsafe { Port16::new(p) })
}

/// The S5 sleep types, searched for in the DSDT, then the SSDTs.
pub fn s5() -> Option<(u8, u8)> {
    let f = acpi::fadt()?;
    if let Some(v) = acpi::table_at(f.dsdt).and_then(|t| jako_acpi::s5(&t)) {
        return Some(v);
    }
    acpi::find_all(b"SSDT")
        .iter()
        .find_map(|t| jako_acpi::s5(t))
}

/// Enter ACPI mode if the firmware hasn't (SCI_EN clear): write
/// `ACPI_ENABLE` to `SMI_CMD`, then wait up to 1 s for SCI_EN.
fn enter_acpi_mode(f: &jako_acpi::Fadt) {
    let Some(cnt) = port16(f.pm1a_cnt) else {
        return;
    };
    if cnt.read() & SCI_EN != 0 || f.smi_cmd == 0 || f.acpi_enable == 0 {
        return;
    }
    if let Ok(p) = u16::try_from(f.smi_cmd) {
        // SAFETY: SMI_CMD is the port the FADT names for this command.
        unsafe { Port8::new(p) }.write(f.acpi_enable);
    }
    let until = crate::timer::now_ns() + 1_000_000_000;
    while cnt.read() & SCI_EN == 0 && crate::timer::now_ns() < until {
        core::hint::spin_loop();
    }
}

/// Turn the machine off. Returns only if ACPI could not (no FADT, no
/// `\_S5`, or the write had no effect).
pub fn power_off() {
    let Some(f) = acpi::fadt() else {
        return;
    };
    let Some((a, b)) = s5() else {
        return;
    };
    crate::cpu::disable_interrupts();
    enter_acpi_mode(f);
    if let Some(p) = port16(f.pm1a_cnt) {
        let v = p.read() & !(7 << 10);
        p.write(v | (u16::from(a & 7) << 10) | SLP_EN);
    }
    if let Some(p) = port16(f.pm1b_cnt) {
        let v = p.read() & !(7 << 10);
        p.write(v | (u16::from(b & 7) << 10) | SLP_EN);
    }
    crate::timer::busy_wait_ns(500_000_000);
}

fn write_gas(g: Gas, value: u8) {
    match g.space {
        space::IO => {
            if let Ok(p) = u16::try_from(g.address) {
                // SAFETY: the FADT's reset register; writing the reset
                // value resets the machine, which the caller asked for.
                unsafe { Port8::new(p) }.write(value);
            }
        }
        space::MEMORY => {
            let mut b = [value];
            let _ = acpi::write_phys(g.address, &mut b);
        }
        space::PCI => {
            let dev = ((g.address >> 32) & 0x1F) as u8;
            let func = ((g.address >> 16) & 7) as u8;
            let off = (g.address & 0xFF) as u8;
            crate::pci::PciAddr { bus: 0, dev, func }.write_config8(off, value);
        }
        _ => {}
    }
}

/// Reset the machine: the ACPI reset register, then 0xCF9 and the i8042.
pub fn reboot() -> ! {
    crate::cpu::disable_interrupts();
    if let Some((g, v)) = acpi::fadt().and_then(|f| f.reset) {
        write_gas(g, v);
        crate::timer::busy_wait_ns(100_000_000);
    }
    crate::cpu::reset()
}
