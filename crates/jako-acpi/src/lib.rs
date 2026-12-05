// SPDX-License-Identifier: GPL-2.0-only
//! ACPI tables (U2, M13a): the RSDP, the root table (XSDT or RSDT) and the
//! MADT (interrupt controllers). Everything here works on byte slices the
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
