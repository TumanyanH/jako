// SPDX-License-Identifier: MIT OR Apache-2.0
//! A canvas over a pixel buffer, and fonts that draw on it.
//!
//! Pixels are `0x00RRGGBB`, the display's format.

use crate::bitmap;
use crate::font::Atlas;
use crate::image::Image;

/// A rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    /// Left.
    pub x: u32,
    /// Top.
    pub y: u32,
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

impl Rect {
    /// A rectangle.
    pub const fn new(x: u32, y: u32, w: u32, h: u32) -> Self {
        Self { x, y, w, h }
    }

    /// Shrunk by `d` on every side.
    pub fn inset(self, d: u32) -> Rect {
        Rect {
            x: self.x + d,
            y: self.y + d,
            w: self.w.saturating_sub(2 * d),
            h: self.h.saturating_sub(2 * d),
        }
    }

    fn right(self) -> u32 {
        self.x.saturating_add(self.w)
    }

    fn bottom(self) -> u32 {
        self.y.saturating_add(self.h)
    }
}

/// Mix `fg` over `bg` with coverage `a` (0..=255).
pub fn blend(bg: u32, fg: u32, a: u8) -> u32 {
    let a = u32::from(a);
    let mix = |shift: u32| {
        let b = (bg >> shift) & 0xFF;
        let f = (fg >> shift) & 0xFF;
        ((f * a + b * (255 - a) + 127) / 255) << shift
    };
    mix(16) | mix(8) | mix(0)
}

/// Interpolate between two colors, `t` of `n` of the way.
pub fn lerp(a: u32, b: u32, t: u32, n: u32) -> u32 {
    let n = n.max(1);
    let t = t.min(n);
    let mix = |shift: u32| {
        let x = (a >> shift) & 0xFF;
        let y = (b >> shift) & 0xFF;
        ((x * (n - t) + y * t + n / 2) / n) << shift
    };
    mix(16) | mix(8) | mix(0)
}

/// A pixel buffer `w` pixels wide.
#[derive(Debug)]
pub struct Canvas<'a> {
    /// The pixels, row by row.
    pub px: &'a mut [u32],
    /// Width.
    pub w: u32,
    /// Height.
    pub h: u32,
}

impl<'a> Canvas<'a> {
    /// A canvas over `px` (`w * h` pixels; a shorter buffer is clipped).
    pub fn new(px: &'a mut [u32], w: u32, h: u32) -> Self {
        let h = h.min(px.len() as u32 / w.max(1));
        Self { px, w, h }
    }

    fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }

    fn clip(&self, r: Rect) -> Rect {
        let b = self.bounds();
        let x0 = r.x.min(b.w);
        let y0 = r.y.min(b.h);
        let x1 = r.right().min(b.w);
        let y1 = r.bottom().min(b.h);
        Rect::new(x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
    }

    /// Fill `r` with `color`.
    pub fn fill(&mut self, r: Rect, color: u32) {
        let r = self.clip(r);
        for y in r.y..r.bottom() {
            let start = (y * self.w + r.x) as usize;
            if let Some(row) = self.px.get_mut(start..start + r.w as usize) {
                row.fill(color);
            }
        }
    }

    /// Fill `r` with a vertical gradient from `top` to `bottom`.
    pub fn gradient(&mut self, r: Rect, top: u32, bottom: u32) {
        let r = self.clip(r);
        let n = r.h.saturating_sub(1);
        for (i, y) in (r.y..r.bottom()).enumerate() {
            let c = lerp(top, bottom, i as u32, n);
            self.fill(Rect::new(r.x, y, r.w, 1), c);
        }
    }

    /// Blend `color` into one pixel with coverage `a`, if inside `clip`.
    pub fn blend_px(&mut self, x: i32, y: i32, color: u32, a: u8, clip: Rect) {
        if a == 0 || x < 0 || y < 0 {
            return;
        }
        let (x, y) = (x as u32, y as u32);
        if x < clip.x || y < clip.y || x >= clip.right() || y >= clip.bottom() {
            return;
        }
        if x >= self.w || y >= self.h {
            return;
        }
        if let Some(p) = self.px.get_mut((y * self.w + x) as usize) {
            *p = if a == 255 { color } else { blend(*p, color, a) };
        }
    }

    /// Draw `img` with its top-left corner at (`x`, `y`), using its alpha.
    pub fn image(&mut self, img: &Image, x: u32, y: u32, clip: Rect) {
        let clip = self.clip(clip);
        for iy in 0..img.h {
            for ix in 0..img.w {
                let p = img.at(ix, iy);
                self.blend_px(
                    (x + ix) as i32,
                    (y + iy) as i32,
                    p & 0x00FF_FFFF,
                    (p >> 24) as u8,
                    clip,
                );
            }
        }
    }
}

/// A font: a baked atlas, or the generated fallback (the 8x8 bitmap font
/// scaled by an integer).
#[derive(Debug, Clone)]
pub enum Font {
    /// A baked atlas.
    Atlas(Atlas),
    /// The fallback bitmap font at `scale`.
    Bitmap {
        /// Integer scale (1 = 8 px).
        scale: u32,
    },
}

impl Font {
    /// The fallback closest to `px` pixels (the 8x8 font scaled to the
    /// nearest multiple of 8).
    pub fn fallback(px: u32) -> Font {
        Font::Bitmap {
            scale: px.saturating_add(4).checked_div(8).unwrap_or(1).max(1),
        }
    }

    /// Load an atlas, or fall back.
    pub fn load(bytes: Option<&[u8]>, px: u32) -> Font {
        match bytes.map(Atlas::parse) {
            Some(Ok(a)) => Font::Atlas(a),
            _ => Font::fallback(px),
        }
    }

    /// Whether this is the generated fallback.
    pub fn is_fallback(&self) -> bool {
        matches!(self, Font::Bitmap { .. })
    }

    /// Distance between baselines.
    pub fn line_height(&self) -> u32 {
        match self {
            Font::Atlas(a) => u32::from(a.line_height),
            Font::Bitmap { scale } => 8 * scale,
        }
    }

    /// Baseline below the top of a line.
    pub fn ascent(&self) -> i32 {
        match self {
            Font::Atlas(a) => i32::from(a.ascent),
            Font::Bitmap { scale } => 8 * *scale as i32,
        }
    }

    /// Advance of `c` in 1/64 px.
    pub fn advance(&self, c: char) -> i32 {
        match self {
            Font::Atlas(a) => a.glyph(c).map_or(0, |g| g.advance),
            Font::Bitmap { scale } => 8 * *scale as i32 * 64,
        }
    }

    /// Width of `s` in pixels.
    pub fn width(&self, s: &str) -> u32 {
        let w: i64 = s.chars().map(|c| i64::from(self.advance(c))).sum();
        ((w + 63) / 64).max(0) as u32
    }

    /// A fixed cell width for grid text: the advance of `M`, rounded.
    pub fn cell(&self) -> u32 {
        ((self.advance('M') + 32) / 64).max(1) as u32
    }

    /// Draw `s` with the top of its line at (`x`, `y`), clipped to `clip`.
    /// Returns the x after the last character.
    pub fn draw(
        &self,
        cv: &mut Canvas<'_>,
        x: u32,
        y: u32,
        s: &str,
        color: u32,
        clip: Rect,
    ) -> u32 {
        let mut pen = i64::from(x) * 64;
        let base = y as i32 + self.ascent();
        for c in s.chars() {
            if pen / 64 >= i64::from(clip.right()) {
                break;
            }
            let gx = ((pen + 32) / 64) as i32;
            match self {
                Font::Atlas(a) => {
                    if let Some(g) = a.glyph(c) {
                        for row in 0..i32::from(g.h) {
                            for col in 0..i32::from(g.w) {
                                let i = (row * i32::from(g.w) + col) as usize;
                                let cov = g.coverage.get(i).copied().unwrap_or(0);
                                cv.blend_px(
                                    gx + i32::from(g.x) + col,
                                    base + i32::from(g.y) + row,
                                    color,
                                    cov,
                                    clip,
                                );
                            }
                        }
                    }
                }
                Font::Bitmap { scale } => {
                    let s = *scale as i32;
                    for (gy, bits) in bitmap::glyph(c).iter().enumerate() {
                        for bx in 0..8i32 {
                            if bits >> bx & 1 == 0 {
                                continue;
                            }
                            for sy in 0..s {
                                for sx in 0..s {
                                    cv.blend_px(
                                        gx + bx * s + sx,
                                        y as i32 + gy as i32 * s + sy,
                                        color,
                                        255,
                                        clip,
                                    );
                                }
                            }
                        }
                    }
                }
            }
            pen += i64::from(self.advance(c));
        }
        (pen.max(0) / 64) as u32
    }

    /// Draw `s` on a fixed grid of [`Font::cell`] columns, which keeps
    /// columns aligned whatever the font (terminals, the shell).
    pub fn draw_grid(&self, cv: &mut Canvas<'_>, x: u32, y: u32, s: &str, color: u32, clip: Rect) {
        let cell = self.cell();
        let mut buf = [0u8; 4];
        for (i, c) in s.chars().enumerate() {
            let cx = x + i as u32 * cell;
            if cx >= clip.right() {
                break;
            }
            self.draw(cv, cx, y, c.encode_utf8(&mut buf), color, clip);
        }
    }
}
