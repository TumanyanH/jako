// SPDX-License-Identifier: GPL-2.0-only
//! ACPI tables (U2, M13a): the RSDP, the root table (XSDT or RSDT), the
//! MADT (interrupt controllers), the FADT (power-off and reset), the
//! `\_S5` sleep values from the DSDT's AML, the MCFG (PCIe ECAM) and the
//! HPET. Everything here works on byte slices the
//! frame layer copied out of physical memory, so it is portable and
//! host-tested; every length and checksum is checked before it is used.
#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

fn u8_at(b: &[u8], at: usize) -> Option<u8> {
    b.get(at).copied()
}
fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}
fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Whether `b` sums to zero (ACPI's checksum rule).
pub fn checksum_ok(b: &[u8]) -> bool {
    b.iter().fold(0u8, |s, &x| s.wrapping_add(x)) == 0
}

/// The root pointer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rsdp {
    /// 0 for ACPI 1.0, 2 and up for the XSDT.
    pub revision: u8,
    /// Physical address of the RSDT.
    pub rsdt: u32,
    /// Physical address of the XSDT (revision 2+), else 0.
    pub xsdt: u64,
}

/// Parse an RSDP (at least 20 bytes; 36 for revision 2+).
pub fn rsdp(b: &[u8]) -> Option<Rsdp> {
    if b.get(..8)? != b"RSD PTR " || !checksum_ok(b.get(..20)?) {
        return None;
    }
    let revision = u8_at(b, 15)?;
    let xsdt = if revision >= 2 {
        let len = u32_at(b, 20)? as usize;
        if len < 36 || !checksum_ok(b.get(..len.min(b.len()))?) {
            return None;
        }
        u64_at(b, 24)?
    } else {
        0
    };
    Some(Rsdp {
        revision,
        rsdt: u32_at(b, 16)?,
        xsdt,
    })
}

/// A table's signature and length, from its 36-byte header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The 4-byte signature (`b"APIC"` for the MADT).
    pub signature: [u8; 4],
    /// Length of the whole table.
    pub length: u32,
}

/// Size of the standard table header.
pub const HEADER: usize = 36;

/// Parse a table header.
pub fn header(b: &[u8]) -> Option<Header> {
    Some(Header {
        signature: b.get(..4)?.try_into().ok()?,
        length: u32_at(b, 4)?,
    })
}

/// The whole table `b` (its header's length), if its checksum holds.
pub fn table(b: &[u8]) -> Option<&[u8]> {
    let len = header(b)?.length as usize;
    let t = b.get(..len)?;
    (len >= HEADER && checksum_ok(t)).then_some(t)
}

/// The physical addresses a root table lists: 8 bytes each in an XSDT, 4
/// in an RSDT.
pub fn root_entries(t: &[u8], xsdt: bool) -> Vec<u64> {
    let body = t.get(HEADER..).unwrap_or(&[]);
    if xsdt {
        body.as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect()
    } else {
        body.as_chunks::<4>()
            .0
            .iter()
            .map(|c| u64::from(u32::from_le_bytes(*c)))
            .collect()
    }
}

/// An I/O APIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IoApic {
    /// Its APIC id.
    pub id: u8,
    /// Physical address of its registers.
    pub address: u32,
    /// The first global system interrupt it handles.
    pub gsi_base: u32,
}

/// An ISA interrupt that is wired to another global system interrupt, or
/// with another polarity or trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Override {
    /// The ISA IRQ.
    pub irq: u8,
    /// The global system interrupt it arrives on.
    pub gsi: u32,
    /// Active low (else the ISA default, active high).
    pub active_low: bool,
    /// Level-triggered (else the ISA default, edge).
    pub level: bool,
}

/// A processor's local APIC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalApic {
    /// Its APIC id.
    pub apic_id: u32,
    /// Usable (enabled, or online-capable).
    pub usable: bool,
}

/// What the MADT says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Madt {
    /// Physical address of the local APICs.
    pub local_apic: u64,
    /// The I/O APICs.
    pub ioapics: Vec<IoApic>,
    /// The ISA overrides.
    pub overrides: Vec<Override>,
    /// The processors.
    pub cpus: Vec<LocalApic>,
    /// The machine also has the legacy 8259 PICs (`PCAT_COMPAT`).
    pub pcat: bool,
}

/// Parse a MADT (`b"APIC"`), checksum included.
pub fn madt(b: &[u8]) -> Option<Madt> {
    let t = table(b)?;
    if t.get(..4)? != b"APIC" {
        return None;
    }
    let mut m = Madt {
        local_apic: u64::from(u32_at(t, HEADER)?),
        pcat: u32_at(t, HEADER + 4)? & 1 != 0,
        ..Madt::default()
    };
    let mut at = HEADER + 8;
    while at + 2 <= t.len() {
        let kind = u8_at(t, at)?;
        let len = usize::from(u8_at(t, at + 1)?);
        if len < 2 || at + len > t.len() {
            return None;
        }
        let e = t.get(at..at + len)?;
        match (kind, len) {
            (0, 8) => m.cpus.push(LocalApic {
                apic_id: u32::from(u8_at(e, 3)?),
                usable: u32_at(e, 4)? & 3 != 0,
            }),
            (1, 12) => m.ioapics.push(IoApic {
                id: u8_at(e, 2)?,
                address: u32_at(e, 4)?,
                gsi_base: u32_at(e, 8)?,
            }),
            (2, 10) => {
                let flags = u16_at(e, 8)?;
                m.overrides.push(Override {
                    irq: u8_at(e, 3)?,
                    gsi: u32_at(e, 4)?,
                    active_low: flags & 3 == 3,
                    level: (flags >> 2) & 3 == 3,
                });
            }
            (5, 12) => m.local_apic = u64_at(e, 4)?,
            (9, 16) => m.cpus.push(LocalApic {
                apic_id: u32_at(e, 4)?,
                usable: u32_at(e, 8)? & 3 != 0,
            }),
            _ => {}
        }
        at += len;
    }
    Some(m)
}

impl Madt {
    /// Where ISA IRQ `irq` arrives: `(gsi, active_low, level)`.
    pub fn isa(&self, irq: u8) -> (u32, bool, bool) {
        self.overrides
            .iter()
            .find(|o| o.irq == irq)
            .map_or((u32::from(irq), false, false), |o| {
                (o.gsi, o.active_low, o.level)
            })
    }

    /// The I/O APIC that handles `gsi`, and the pin on it.
    pub fn ioapic_for(&self, gsi: u32) -> Option<(IoApic, u32)> {
        self.ioapics
            .iter()
            .filter(|a| a.gsi_base <= gsi)
            .max_by_key(|a| a.gsi_base)
            .map(|a| (*a, gsi - a.gsi_base))
    }
}

/// A Generic Address Structure: a register in some address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Gas {
    /// 0 system memory, 1 system I/O, 2 PCI configuration space.
    pub space: u8,
    /// Register width in bits.
    pub bits: u8,
    /// Its address (for PCI: device << 32 | function << 16 | offset).
    pub address: u64,
}

/// Address spaces of a [`Gas`].
pub mod space {
    /// Memory-mapped.
    pub const MEMORY: u8 = 0;
    /// I/O ports.
    pub const IO: u8 = 1;
    /// PCI configuration space of bus 0.
    pub const PCI: u8 = 2;
}

fn gas_at(b: &[u8], at: usize) -> Option<Gas> {
    Some(Gas {
        space: u8_at(b, at)?,
        bits: u8_at(b, at + 1)?,
        address: u64_at(b, at + 4)?,
    })
}

/// What the kernel uses of the FADT.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Fadt {
    /// Physical address of the DSDT.
    pub dsdt: u64,
    /// The SCI's interrupt.
    pub sci: u16,
    /// Port to write `acpi_enable` to, to enter ACPI mode (0: always on).
    pub smi_cmd: u32,
    /// The value that enables ACPI mode.
    pub acpi_enable: u8,
    /// The PM1a control register (I/O port).
    pub pm1a_cnt: u32,
    /// The PM1b control register, or 0.
    pub pm1b_cnt: u32,
    /// The reset register, if the platform has one.
    pub reset: Option<(Gas, u8)>,
    /// The CMOS index of the RTC's century register, or 0.
    pub century: u8,
    /// Whether an 8042 (PS/2 controller) is present
    /// (`IAPC_BOOT_ARCH`); revision 1 tables don't say, and count as yes.
    pub i8042: bool,
}

/// Parse a FADT (`FACP`).
pub fn fadt(b: &[u8]) -> Option<Fadt> {
    let t = table(b)?;
    if t.get(..4)? != b"FACP" {
        return None;
    }
    let revision = u8_at(t, 8)?;
    let long = t.len() >= 244;
    let mut dsdt = u64::from(u32_at(t, 40)?);
    if long && let Some(x) = u64_at(t, 140).filter(|&x| x != 0) {
        dsdt = x;
    }
    let pick = |legacy: usize, x: usize| -> Option<u32> {
        let l = u32_at(t, legacy)?;
        if l == 0 && long {
            let g = gas_at(t, x)?;
            if g.space == space::IO {
                return u32::try_from(g.address).ok();
            }
        }
        Some(l)
    };
    let flags = u32_at(t, 112).unwrap_or(0);
    let reset = if t.len() >= 129 && flags & (1 << 10) != 0 {
        Some((gas_at(t, 116)?, u8_at(t, 128)?))
    } else {
        None
    };
    let boot_arch = u16_at(t, 109).unwrap_or(0);
    Some(Fadt {
        dsdt,
        sci: u16_at(t, 46)?,
        smi_cmd: u32_at(t, 48)?,
        acpi_enable: u8_at(t, 52)?,
        pm1a_cnt: pick(64, 172)?,
        pm1b_cnt: pick(68, 184)?,
        reset,
        century: u8_at(t, 108).unwrap_or(0),
        i8042: revision < 2 || boot_arch & 2 != 0,
    })
}

/// One AML data object of a package: `ZeroOp`, `OneOp`, `OnesOp`, or a
/// byte, word or dword constant. Its value and length.
fn aml_int(b: &[u8]) -> Option<(u64, usize)> {
    match *b.first()? {
        0x00 => Some((0, 1)),
        0x01 => Some((1, 1)),
        0xFF => Some((u64::MAX, 1)),
        0x0A => Some((u64::from(u8_at(b, 1)?), 2)),
        0x0B => Some((u64::from(u16_at(b, 1)?), 3)),
        0x0C => Some((u64::from(u32_at(b, 1)?), 5)),
        _ => None,
    }
}

/// `SLP_TYPa` and `SLP_TYPb` for S5 (soft off): the first two elements of
/// `Name (_S5, Package () {...})` in a DSDT or SSDT. Only that one
/// definition is decoded; the rest of the AML is not interpreted.
pub fn s5(aml: &[u8]) -> Option<(u8, u8)> {
    let mut from = 0;
    while let Some(i) = aml
        .get(from..)?
        .windows(4)
        .position(|w| w == b"_S5_")
        .map(|i| i + from)
    {
        from = i + 4;
        // NameOp, optionally with a root prefix, right before the name.
        let named =
            (i >= 1 && aml[i - 1] == 0x08) || (i >= 2 && aml[i - 1] == b'\\' && aml[i - 2] == 0x08);
        if !named || u8_at(aml, i + 4)? != 0x12 {
            continue;
        }
        // PkgLength: bits 6-7 of the lead byte say how many bytes follow.
        let lead = u8_at(aml, i + 5)?;
        let mut at = i + 6 + usize::from(lead >> 6);
        let _count = u8_at(aml, at)?;
        at += 1;
        let (a, n) = aml_int(aml.get(at..)?)?;
        let (b, _) = aml_int(aml.get(at + n..)?)?;
        return Some((a as u8, b as u8));
    }
    None
}

/// One PCIe configuration space window (MCFG).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ecam {
    /// Physical base address (of bus 0, even if `start_bus` is higher).
    pub base: u64,
    /// PCI segment group.
    pub segment: u16,
    /// First bus decoded.
    pub start_bus: u8,
    /// Last bus decoded.
    pub end_bus: u8,
}

/// The windows an MCFG lists.
pub fn mcfg(b: &[u8]) -> Option<Vec<Ecam>> {
    let t = table(b)?;
    if t.get(..4)? != b"MCFG" {
        return None;
    }
    let mut out = Vec::new();
    let mut at = HEADER + 8;
    while at + 16 <= t.len() {
        out.push(Ecam {
            base: u64_at(t, at)?,
            segment: u16_at(t, at + 8)?,
            start_bus: u8_at(t, at + 10)?,
            end_bus: u8_at(t, at + 11)?,
        });
        at += 16;
    }
    Some(out)
}

/// The HPET's register block (physical, memory space), from its table.
pub fn hpet(b: &[u8]) -> Option<u64> {
    let t = table(b)?;
    if t.get(..4)? != b"HPET" {
        return None;
    }
    let g = gas_at(t, 40)?;
    (g.space == space::MEMORY && g.address != 0).then_some(g.address)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use alloc::vec;

    fn fix_checksum(t: &mut [u8], at: usize) {
        t[at] = 0;
        let s = t.iter().fold(0u8, |s, &x| s.wrapping_add(x));
        t[at] = 0u8.wrapping_sub(s);
    }

    fn sdt(sig: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut t = vec![0u8; HEADER];
        t[..4].copy_from_slice(sig);
        t.extend_from_slice(body);
        let len = t.len() as u32;
        t[4..8].copy_from_slice(&len.to_le_bytes());
        fix_checksum(&mut t, 9);
        t
    }

    #[test]
    fn rsdp_v1_and_v2() {
        let mut r = vec![0u8; 36];
        r[..8].copy_from_slice(b"RSD PTR ");
        r[15] = 2;
        r[16..20].copy_from_slice(&0x1234u32.to_le_bytes());
        r[20..24].copy_from_slice(&36u32.to_le_bytes());
        r[24..32].copy_from_slice(&0xABCDu64.to_le_bytes());
        fix_checksum(&mut r[..20], 8);
        fix_checksum(&mut r, 32);
        assert_eq!(
            rsdp(&r),
            Some(Rsdp {
                revision: 2,
                rsdt: 0x1234,
                xsdt: 0xABCD
            })
        );
        r[16] ^= 1;
        assert_eq!(rsdp(&r), None, "bad checksum");
        assert_eq!(rsdp(b"nope"), None);
    }

    #[test]
    fn root_tables_list_their_entries() {
        let x = sdt(b"XSDT", &[1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(root_entries(table(&x).unwrap(), true), [1, 2]);
        let r = sdt(b"RSDT", &[7, 0, 0, 0]);
        assert_eq!(root_entries(table(&r).unwrap(), false), [7]);
        let mut bad = x.clone();
        bad[40] ^= 1;
        assert_eq!(table(&bad), None);
    }

    #[test]
    fn a_fadt_with_reset_and_x_fields() {
        let mut body = vec![0u8; 276 - HEADER];
        let at = |o: usize| o - HEADER;
        body[at(40)..at(44)].copy_from_slice(&0x1000u32.to_le_bytes());
        body[at(46)..at(48)].copy_from_slice(&9u16.to_le_bytes());
        body[at(48)..at(52)].copy_from_slice(&0xB2u32.to_le_bytes());
        body[at(52)] = 0xF1;
        body[at(64)..at(68)].copy_from_slice(&0x604u32.to_le_bytes());
        body[at(109)..at(111)].copy_from_slice(&0u16.to_le_bytes()); // no 8042
        body[at(112)..at(116)].copy_from_slice(&(1u32 << 10).to_le_bytes());
        body[at(116)] = space::IO;
        body[at(117)] = 8;
        body[at(120)..at(128)].copy_from_slice(&0xCF9u64.to_le_bytes());
        body[at(128)] = 6;
        body[at(140)..at(148)].copy_from_slice(&0x2000u64.to_le_bytes());
        let mut t = sdt(b"FACP", &body);
        t[8] = 5;
        fix_checksum(&mut t, 9);
        let f = fadt(&t).unwrap();
        assert_eq!(f.dsdt, 0x2000, "X_DSDT wins");
        assert_eq!((f.sci, f.smi_cmd, f.acpi_enable), (9, 0xB2, 0xF1));
        assert_eq!((f.pm1a_cnt, f.pm1b_cnt), (0x604, 0));
        let (g, v) = f.reset.unwrap();
        assert_eq!((g.space, g.address, v), (space::IO, 0xCF9, 6));
        assert!(!f.i8042);
    }

    #[test]
    fn s5_from_aml() {
        // Name (_S5, Package (0x04) { 0x05, Zero, Zero, Zero })
        let aml = [
            0x10, 0x20, b'_', b'S', b'4', b'_', // noise: another name
            0x08, b'_', b'S', b'5', b'_', 0x12, 0x08, 0x04, 0x0A, 0x05, 0x00, 0x00, 0x00,
        ];
        assert_eq!(s5(&aml), Some((5, 0)));
        // A root-prefixed name, one-byte constants.
        let aml = [
            0x08, b'\\', b'_', b'S', b'5', b'_', 0x12, 0x06, 0x02, 0x0A, 0x07, 0x01,
        ];
        assert_eq!(s5(&aml), Some((7, 1)));
        // A reference (no NameOp) is skipped.
        assert_eq!(
            s5(&[0x70, b'_', b'S', b'5', b'_', 0x12, 0x04, 0x02, 0, 0]),
            None
        );
        assert_eq!(s5(&[]), None);
    }

    #[test]
    fn mcfg_and_hpet() {
        let mut body = vec![0u8; 8];
        body.extend_from_slice(&0xB000_0000u64.to_le_bytes());
        body.extend_from_slice(&[0, 0, 0, 0xFF, 0, 0, 0, 0]);
        let m = mcfg(&sdt(b"MCFG", &body)).unwrap();
        assert_eq!(
            m,
            [Ecam {
                base: 0xB000_0000,
                segment: 0,
                start_bus: 0,
                end_bus: 255
            }]
        );
        let mut body = vec![0u8; 20];
        body[4] = space::MEMORY;
        body[8..16].copy_from_slice(&0xFED0_0000u64.to_le_bytes());
        assert_eq!(hpet(&sdt(b"HPET", &body)), Some(0xFED0_0000));
    }

    #[test]
    fn a_qemu_like_madt() {
        let mut body = vec![];
        body.extend_from_slice(&0xFEE0_0000u32.to_le_bytes());
        body.extend_from_slice(&1u32.to_le_bytes()); // PCAT_COMPAT
        body.extend_from_slice(&[0, 8, 0, 0, 1, 0, 0, 0]); // CPU 0, enabled
        body.extend_from_slice(&[0, 8, 1, 1, 0, 0, 0, 0]); // CPU 1, disabled
        body.extend_from_slice(&[1, 12, 0, 0]);
        body.extend_from_slice(&0xFEC0_0000u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&[2, 10, 0, 0]); // IRQ 0 -> GSI 2
        body.extend_from_slice(&2u32.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&[2, 10, 0, 9]); // IRQ 9 -> GSI 9, level, active high
        body.extend_from_slice(&9u32.to_le_bytes());
        body.extend_from_slice(&0x000Du16.to_le_bytes());
        body.extend_from_slice(&[0x7F, 3, 0]); // unknown entry: skipped
        let t = sdt(b"APIC", &body);
        let m = madt(&t).unwrap();
        assert!(m.pcat);
        assert_eq!(m.local_apic, 0xFEE0_0000);
        assert_eq!(m.cpus.iter().filter(|c| c.usable).count(), 1);
        assert_eq!(m.ioapics.len(), 1);
        assert_eq!(m.isa(0), (2, false, false));
        assert_eq!(
            m.isa(1),
            (1, false, false),
            "no override: identity, edge, high"
        );
        assert_eq!(m.isa(9), (9, false, true));
        assert_eq!(m.ioapic_for(12).unwrap().1, 12);
        let mut bad = t.clone();
        bad[HEADER + 9] = 200; // an entry longer than the table
        fix_checksum(&mut bad, 9);
        assert_eq!(madt(&bad), None);
    }
}
