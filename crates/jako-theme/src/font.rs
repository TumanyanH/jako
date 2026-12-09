// SPDX-License-Identifier: MIT OR Apache-2.0
//! Font atlases (`.jfa`): glyphs pre-rasterized at one pixel size.
//!
//! `cargo xtask` bakes a theme's TrueType fonts into atlases on the host
//! (ARCHITECTURE §16), so the desktop draws text by blending coverage maps
//! and needs no font parser.
//!
//! Format, little-endian:
//! ```text
//! "JFA1"  size_px:u16  line_height:u16  ascent:i16  count:u16
//! count × { char:u32  advance:i32 (26.6 fixed)  x:i16  y:i16  w:u16  h:u16  offset:u32 }
//! coverage bytes (w×h per glyph, row by row)
//! ```
//! `x`/`y` place the coverage map's top-left corner relative to the pen
//! on the baseline (y down). Records are sorted by `char`.

use alloc::vec::Vec;

/// Magic bytes.
pub const MAGIC: &[u8; 4] = b"JFA1";
const HEADER: usize = 12;
const RECORD: usize = 20;
/// Largest glyph count an atlas may have.
pub const MAX_GLYPHS: usize = 4096;

/// One glyph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Glyph {
    /// The character.
    pub ch: char,
    /// Pen advance in 1/64 px.
    pub advance: i32,
    /// Left of the coverage map relative to the pen.
    pub x: i16,
    /// Top of the coverage map relative to the baseline (negative is up).
    pub y: i16,
    /// Coverage map width.
    pub w: u16,
    /// Coverage map height.
    pub h: u16,
    /// Coverage, `w * h` bytes.
    pub coverage: Vec<u8>,
}

/// An atlas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Atlas {
    /// The pixel size it was baked at.
    pub size: u16,
    /// Distance between baselines.
    pub line_height: u16,
    /// Baseline below the top of a line.
    pub ascent: i16,
    /// Sorted by `ch` ([`Atlas::parse`] guarantees it; lookups assume it).
    pub glyphs: Vec<Glyph>,
}

/// Why an atlas did not parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtlasError {
    /// Wrong magic.
    Magic,
    /// Shorter than its header or records say.
    Truncated,
    /// Too many glyphs, unsorted, or not a character.
    Invalid,
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

impl Atlas {
    /// Parse an atlas, checking every bound.
    pub fn parse(b: &[u8]) -> Result<Atlas, AtlasError> {
        if b.get(..4) != Some(&MAGIC[..]) {
            return Err(AtlasError::Magic);
        }
        let t = AtlasError::Truncated;
        let size = u16_at(b, 4).ok_or(t)?;
        let line_height = u16_at(b, 6).ok_or(t)?;
        let ascent = u16_at(b, 8).ok_or(t)? as i16;
        let count = usize::from(u16_at(b, 10).ok_or(t)?);
        if count > MAX_GLYPHS {
            return Err(AtlasError::Invalid);
        }
        let data = HEADER + count * RECORD;
        let mut glyphs: Vec<Glyph> = Vec::with_capacity(count);
        for i in 0..count {
            let r = HEADER + i * RECORD;
            let ch = char::from_u32(u32_at(b, r).ok_or(t)?).ok_or(AtlasError::Invalid)?;
            if glyphs.last().is_some_and(|g| g.ch >= ch) {
                return Err(AtlasError::Invalid);
            }
            let w = u16_at(b, r + 12).ok_or(t)?;
            let h = u16_at(b, r + 14).ok_or(t)?;
            let off = u32_at(b, r + 16).ok_or(t)? as usize;
            let len = usize::from(w) * usize::from(h);
            let start = data.checked_add(off).ok_or(t)?;
            let coverage = b.get(start..start.checked_add(len).ok_or(t)?).ok_or(t)?;
            glyphs.push(Glyph {
                ch,
                advance: u32_at(b, r + 4).ok_or(t)? as i32,
                x: u16_at(b, r + 8).ok_or(t)? as i16,
                y: u16_at(b, r + 10).ok_or(t)? as i16,
                w,
                h,
                coverage: coverage.to_vec(),
            });
        }
        Ok(Atlas {
            size,
            line_height,
            ascent,
            glyphs,
        })
    }

    /// The bytes of this atlas. Glyphs are sorted first.
    pub fn encode(&self) -> Vec<u8> {
        let mut glyphs: Vec<&Glyph> = self.glyphs.iter().take(MAX_GLYPHS).collect();
        glyphs.sort_by_key(|g| g.ch);
        glyphs.dedup_by_key(|g| g.ch);
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.line_height.to_le_bytes());
        out.extend_from_slice(&self.ascent.to_le_bytes());
        out.extend_from_slice(&(glyphs.len() as u16).to_le_bytes());
        let mut off = 0u32;
        for g in &glyphs {
            out.extend_from_slice(&(g.ch as u32).to_le_bytes());
            out.extend_from_slice(&g.advance.to_le_bytes());
            out.extend_from_slice(&g.x.to_le_bytes());
            out.extend_from_slice(&g.y.to_le_bytes());
            out.extend_from_slice(&g.w.to_le_bytes());
            out.extend_from_slice(&g.h.to_le_bytes());
            out.extend_from_slice(&off.to_le_bytes());
            off += u32::from(g.w) * u32::from(g.h);
        }
        for g in &glyphs {
            let len = usize::from(g.w) * usize::from(g.h);
            let mut cov = g.coverage.clone();
            cov.resize(len, 0);
            out.extend_from_slice(&cov);
        }
        out
    }

    /// The glyph for `c`, else `?`'s, else none.
    pub fn glyph(&self, c: char) -> Option<&Glyph> {
        let find = |c: char| {
            self.glyphs
                .binary_search_by_key(&c, |g| g.ch)
                .ok()
                .and_then(|i| self.glyphs.get(i))
        };
        find(c).or_else(|| find('?'))
    }
}

/// The characters `cargo xtask` bakes: printable ASCII, Latin-1, and the
/// punctuation, arrows and box-drawing a desktop and a terminal use.
pub fn baked_chars() -> impl Iterator<Item = char> {
    let ranges: [(u32, u32); 7] = [
        (0x20, 0x7E),
        (0xA0, 0xFF),
        (0x2010, 0x2027),
        (0x2030, 0x203A),
        (0x2190, 0x2199),
        (0x2500, 0x257F),
        (0x25A0, 0x25CF),
    ];
    ranges
        .into_iter()
        .flat_map(|(a, b)| a..=b)
        .filter_map(char::from_u32)
}
