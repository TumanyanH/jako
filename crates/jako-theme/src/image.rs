// SPDX-License-Identifier: MIT OR Apache-2.0
//! Images (`.jim`): raw pixels, so the desktop needs no image decoder.
//! `cargo xtask` converts PNGs into this form.
//!
//! Format, little-endian: `"JIM1" width:u32 height:u32`, then
//! `width × height` pixels `0xAARRGGBB` row by row. Alpha 0 is transparent
//! and 255 opaque (icons and cursors use it; wallpapers are opaque).

use alloc::vec::Vec;

/// Magic bytes.
pub const MAGIC: &[u8; 4] = b"JIM1";
/// Largest width or height.
pub const MAX_SIDE: u32 = 8192;

/// An image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
    /// `0xAARRGGBB`, row by row.
    pub px: Vec<u32>,
}

impl Image {
    /// Parse an image, checking its size.
    pub fn parse(b: &[u8]) -> Option<Image> {
        if b.get(..4)? != MAGIC {
            return None;
        }
        let w = u32::from_le_bytes(b.get(4..8)?.try_into().ok()?);
        let h = u32::from_le_bytes(b.get(8..12)?.try_into().ok()?);
        if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE {
            return None;
        }
        let n = (w as usize) * (h as usize);
        let data = b.get(12..12 + n * 4)?;
        let px = data
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| u32::from_le_bytes(*c))
            .collect();
        Some(Image { w, h, px })
    }

    /// The bytes of this image.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + self.px.len() * 4);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.w.to_le_bytes());
        out.extend_from_slice(&self.h.to_le_bytes());
        for p in &self.px {
            out.extend_from_slice(&p.to_le_bytes());
        }
        out
    }

    /// The pixel at (`x`, `y`), or transparent outside.
    pub fn at(&self, x: u32, y: u32) -> u32 {
        if x >= self.w || y >= self.h {
            return 0;
        }
        self.px.get((y * self.w + x) as usize).copied().unwrap_or(0)
    }

    /// Scale to cover `w` x `h` (keeping the aspect ratio, centred and
    /// cropped), nearest neighbour.
    pub fn cover(&self, w: u32, h: u32) -> Image {
        let (sw, sh) = (u64::from(self.w), u64::from(self.h));
        let (dw, dh) = (u64::from(w.max(1)), u64::from(h.max(1)));
        // The source rectangle with the target's aspect ratio.
        let (cw, ch) = if sw * dh > sh * dw {
            (sh * dw / dh, sh)
        } else {
            (sw, sw * dh / dw)
        };
        let (ox, oy) = ((sw - cw) / 2, (sh - ch) / 2);
        let mut px = Vec::with_capacity((dw * dh) as usize);
        for y in 0..dh {
            let sy = oy + y * ch / dh;
            for x in 0..dw {
                let sx = ox + x * cw / dw;
                px.push(self.at(sx as u32, sy as u32));
            }
        }
        Image {
            w: dw as u32,
            h: dh as u32,
            px,
        }
    }
}
