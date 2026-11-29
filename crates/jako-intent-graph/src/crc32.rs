// SPDX-License-Identifier: GPL-2.0-only
//! CRC-32 (IEEE 802.3, reflected, polynomial 0xEDB88320), as used by zlib.

const TABLE: [u32; 256] = make_table();

// Const evaluation: an out-of-range index would fail the build, not panic at run time.
#[allow(clippy::indexing_slicing)]
const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            k += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

/// CRC-32 of `bytes`. `crc32(b"123456789") == 0xCBF4_3926`.
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32_parts(&[bytes])
}

/// CRC-32 of the concatenation of `parts`.
pub fn crc32_parts(parts: &[&[u8]]) -> u32 {
    let mut c = !0u32;
    for b in parts.iter().flat_map(|p| p.iter()) {
        let idx = ((c ^ u32::from(*b)) & 0xff) as usize;
        // `idx` is masked to 0..=255 and TABLE has 256 entries.
        let t = TABLE.get(idx).copied().unwrap_or(0);
        c = t ^ (c >> 8);
    }
    !c
}
