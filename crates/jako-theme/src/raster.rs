// SPDX-License-Identifier: MIT OR Apache-2.0
//! A glyph rasterizer: outlines (lines, quadratic and cubic curves) to an
//! 8-bit coverage map, with the non-zero winding rule.
//!
//! Each line adds its signed area to the cells it crosses, and a running
//! sum along each row turns those into coverage (the accumulation method
//! of font-rs and stb_truetype's v2 rasterizer). Curves are flattened into
//! lines. It uses only `+ - * /` on `f32`, so it needs no math library and
//! runs in `no_std` user programs as well as in `cargo xtask`.

use alloc::vec;
use alloc::vec::Vec;

/// A point in pixels, y down.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    /// x.
    pub x: f32,
    /// y (down).
    pub y: f32,
}

/// Shorthand for a [`Point`].
pub const fn pt(x: f32, y: f32) -> Point {
    Point { x, y }
}

fn floor(x: f32) -> i32 {
    let i = x as i32;
    if (i as f32) > x { i - 1 } else { i }
}

fn ceil(x: f32) -> i32 {
    let i = x as i32;
    if (i as f32) < x { i + 1 } else { i }
}

fn abs(x: f32) -> f32 {
    if x < 0.0 { -x } else { x }
}

/// An accumulation buffer for one glyph.
#[derive(Debug, Clone)]
pub struct Raster {
    w: usize,
    h: usize,
    acc: Vec<f32>,
}

impl Raster {
    /// A `w` x `h` raster (both at most 1024).
    pub fn new(w: usize, h: usize) -> Self {
        let (w, h) = (w.min(1024), h.min(1024));
        Self {
            w,
            h,
            acc: vec![0.0; w * h + 4],
        }
    }

    fn add(&mut self, i: i64, v: f32) {
        if let Some(a) = usize::try_from(i).ok().and_then(|i| self.acc.get_mut(i)) {
            *a += v;
        }
    }

    /// A straight edge from `p0` to `p1`.
    pub fn line(&mut self, p0: Point, p1: Point) {
        if abs(p0.y - p1.y) <= f32::EPSILON {
            return;
        }
        let (dir, p0, p1) = if p0.y < p1.y {
            (1.0, p0, p1)
        } else {
            (-1.0, p1, p0)
        };
        let dxdy = (p1.x - p0.x) / (p1.y - p0.y);
        let mut x = p0.x;
        if p0.y < 0.0 {
            x -= p0.y * dxdy;
        }
        let y_start = floor(p0.y).max(0) as usize;
        let y_end = (ceil(p1.y).max(0) as usize).min(self.h);
        let w = self.w as i64;
        for y in y_start..y_end {
            let line = y as i64 * w;
            let top = (y as f32).max(p0.y);
            let bottom = ((y + 1) as f32).min(p1.y);
            let dy = bottom - top;
            let xnext = x + dxdy * dy;
            let d = dy * dir;
            let (x0, x1) = if x < xnext { (x, xnext) } else { (xnext, x) };
            // Clamp to the raster: coverage left of 0 lands in column 0.
            let (x0, x1) = (x0.max(0.0), x1.max(0.0));
            let x0f = floor(x0);
            let x1c = ceil(x1);
            let (x0i, x1i) = (i64::from(x0f), i64::from(x1c));
            if x1i <= x0i + 1 {
                let xmf = 0.5 * (x0 + x1) - x0f as f32;
                self.add(line + x0i, d - d * xmf);
                self.add(line + x0i + 1, d * xmf);
            } else {
                let s = 1.0 / (x1 - x0);
                let x0frac = x0 - x0f as f32;
                let a0 = 0.5 * s * (1.0 - x0frac) * (1.0 - x0frac);
                let x1frac = x1 - x1c as f32 + 1.0;
                let am = 0.5 * s * x1frac * x1frac;
                self.add(line + x0i, d * a0);
                if x1i == x0i + 2 {
                    self.add(line + x0i + 1, d * (1.0 - a0 - am));
                } else {
                    let a1 = s * (1.5 - x0frac);
                    self.add(line + x0i + 1, d * (a1 - a0));
                    for xi in x0i + 2..x1i - 1 {
                        self.add(line + xi, d * s);
                    }
                    let a2 = a1 + (x1i - x0i - 3) as f32 * s;
                    self.add(line + x1i - 1, d * (1.0 - a2 - am));
                }
                self.add(line + x1i, d * am);
            }
            x = xnext;
        }
    }

    /// A quadratic Bézier from `p0` through control `c` to `p1`.
    pub fn quad(&mut self, p0: Point, c: Point, p1: Point) {
        let n = segments(abs(p0.x - 2.0 * c.x + p1.x) + abs(p0.y - 2.0 * c.y + p1.y));
        let mut prev = p0;
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let p = pt(
                u * u * p0.x + 2.0 * u * t * c.x + t * t * p1.x,
                u * u * p0.y + 2.0 * u * t * c.y + t * t * p1.y,
            );
            self.line(prev, p);
            prev = p;
        }
    }

    /// A cubic Bézier from `p0` through controls `c0`, `c1` to `p1`.
    pub fn cubic(&mut self, p0: Point, c0: Point, c1: Point, p1: Point) {
        let dev = abs(p0.x - 2.0 * c0.x + c1.x)
            + abs(p0.y - 2.0 * c0.y + c1.y)
            + abs(c0.x - 2.0 * c1.x + p1.x)
            + abs(c0.y - 2.0 * c1.y + p1.y);
        let n = segments(dev);
        let mut prev = p0;
        for i in 1..=n {
            let t = i as f32 / n as f32;
            let u = 1.0 - t;
            let (a, b, c, d) = (u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t);
            let p = pt(
                a * p0.x + b * c0.x + c * c1.x + d * p1.x,
                a * p0.y + b * c0.y + c * c1.y + d * p1.y,
            );
            self.line(prev, p);
            prev = p;
        }
    }

    /// Coverage, row by row, 0 (empty) to 255 (full).
    pub fn coverage(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.w * self.h);
        let mut sum = 0.0f32;
        for a in self.acc.iter().take(self.w * self.h) {
            sum += a;
            let v = abs(sum).min(1.0);
            out.push((v * 255.0 + 0.5) as u8);
        }
        out
    }
}

/// How many lines a curve becomes: more for curves that bend more.
fn segments(deviation: f32) -> usize {
    // About one segment per 0.35 px of control-point deviation, which keeps
    // the flattening error well under a tenth of a pixel.
    let n = ceil(deviation / 0.35);
    n.clamp(1, 64) as usize
}
