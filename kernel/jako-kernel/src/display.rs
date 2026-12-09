// SPDX-License-Identifier: GPL-2.0-only
//! The screen (M8c).
//!
//! The compositor draws into its own memory and `present`s rectangles of it
//! here (`sys::DISPLAY`); this copies them to the boot framebuffer. Without
//! a framebuffer (no display device), a screen of [`VIRTUAL`] size lives in
//! kernel memory instead, so the desktop and its tests still run.
//!
//! The display is a device: undo never restores it (ARCHITECTURE §14 rule
//! 3). After a restore the compositor redraws it from its restored state.
//! [`capture`] reads back what is on the screen, the way a screenshot
//! would, skipping the rectangles the compositor declared volatile (the
//! clock and the undo status). Undo keeps one capture per step, and the
//! M8c test compares the screen after a restore against it.

use crate::arch;
use crate::arch::mm::space::AddressSpace;
use crate::arch::sync::IrqSpinLock;
use alloc::vec;
use alloc::vec::Vec;
use jako_abi::{Errno, display};

/// The screen size without a framebuffer.
pub const VIRTUAL: (u32, u32) = (640, 400);
/// Volatile rectangles at most.
const MAX_VOLATILE: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Rect {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

struct Display {
    width: u32,
    height: u32,
    /// The screen when there is no framebuffer.
    memory: Option<Vec<u32>>,
    volatile: Vec<Rect>,
    presents: u64,
    pixels: u64,
}

static DISPLAY: IrqSpinLock<Option<Display>> = IrqSpinLock::new(None);

/// A screenshot, reduced to digests: one per row and one for the whole
/// screen, each skipping volatile pixels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Screenshot {
    /// Of every row, in order.
    pub hash: u64,
    /// Per row.
    pub rows: Vec<u64>,
    /// Pixels compared (the screen minus the volatile rectangles).
    pub pixels: u64,
}

impl Screenshot {
    /// Rows that differ from `other`.
    #[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
    pub fn differing_rows(&self, other: &Screenshot) -> usize {
        self.rows
            .iter()
            .zip(&other.rows)
            .filter(|(a, b)| a != b)
            .count()
            + self.rows.len().abs_diff(other.rows.len())
    }
}

/// Set up the screen: the framebuffer, or memory. Returns its size and
/// whether it is a real framebuffer.
pub fn init() -> (u32, u32, bool) {
    let (width, height, memory) = match arch::fb::info() {
        Some(i) => (i.width, i.height, None),
        None => (
            VIRTUAL.0,
            VIRTUAL.1,
            Some(vec![0u32; (VIRTUAL.0 * VIRTUAL.1) as usize]),
        ),
    };
    let real = memory.is_none();
    *DISPLAY.lock() = Some(Display {
        width,
        height,
        memory,
        volatile: Vec::new(),
        presents: 0,
        pixels: 0,
    });
    (width, height, real)
}

/// The screen size.
pub fn size() -> Option<(u32, u32)> {
    DISPLAY.lock().as_ref().map(|d| (d.width, d.height))
}

fn clip(d: &Display, r: u64) -> Rect {
    let (x, y, w, h) = display::unrect(r);
    let (x, y) = (u32::from(x).min(d.width), u32::from(y).min(d.height));
    Rect {
        x,
        y,
        w: u32::from(w).min(d.width - x),
        h: u32::from(h).min(d.height - y),
    }
}

/// `display(VOLATILE, rect)`.
pub fn set_volatile(r: u64) -> Result<(), Errno> {
    let mut g = DISPLAY.lock();
    let d = g.as_mut().ok_or(Errno::NoEnt)?;
    let rect = clip(d, r);
    if d.volatile.contains(&rect) {
        return Ok(());
    }
    if d.volatile.len() >= MAX_VOLATILE {
        return Err(Errno::NoSpace);
    }
    d.volatile.push(rect);
    Ok(())
}

/// `display(PRESENT, ptr, stride, rect)`: copy pixels from the caller's
/// memory to the screen rectangle `rect`. `ptr` is the rectangle's top-left
/// pixel; rows are `stride` pixels apart, or 0 to repeat the first row.
/// The rectangle is clipped to the screen, keeping its top-left corner.
pub fn present(space: &AddressSpace, ptr: u64, stride: u64, r: u64) -> Result<(), Errno> {
    let rect = {
        let g = DISPLAY.lock();
        let d = g.as_ref().ok_or(Errno::NoEnt)?;
        clip(d, r)
    };
    let (_, _, want_w, _) = display::unrect(r);
    if (stride != 0 && stride < u64::from(want_w)) || stride > 1 << 16 {
        return Err(Errno::Inval);
    }
    let mut row = vec![0u32; rect.w as usize];
    let mut bytes = vec![0u8; rect.w as usize * 4];
    for y in rect.y..rect.y + rect.h {
        // Stride 0 repeats the first row: copy and convert it only once.
        if stride != 0 || y == rect.y {
            let at = u64::from(y - rect.y) * stride * 4;
            let addr = ptr.checked_add(at).ok_or(Errno::Fault)?;
            space
                .copy_from_user(addr, &mut bytes)
                .map_err(|_| Errno::Fault)?;
            arch::fb::pixels_from_le(&bytes, &mut row);
        }
        let mut g = DISPLAY.lock();
        let d = g.as_mut().ok_or(Errno::NoEnt)?;
        match &mut d.memory {
            Some(mem) => {
                let start = (y * d.width + rect.x) as usize;
                if let Some(dst) = mem.get_mut(start..start + row.len()) {
                    dst.copy_from_slice(&row);
                }
            }
            None => {
                arch::fb::write_row(rect.x, y, &row);
            }
        }
    }
    let mut g = DISPLAY.lock();
    if let Some(d) = g.as_mut() {
        d.presents += 1;
        d.pixels += u64::from(rect.w) * u64::from(rect.h);
    }
    Ok(())
}

/// One pixel of the screen (tests read theme colors back).
#[cfg_attr(not(feature = "test-boot"), allow(dead_code))]
pub fn pixel(x: u32, y: u32) -> Option<u32> {
    let g = DISPLAY.lock();
    let d = g.as_ref()?;
    if x >= d.width || y >= d.height {
        return None;
    }
    match &d.memory {
        Some(mem) => mem.get((y * d.width + x) as usize).copied(),
        None => {
            let mut px = [0u32; 1];
            arch::fb::read_row(x, y, &mut px);
            Some(px[0])
        }
    }
}

fn mix(h: u64, w: u64) -> u64 {
    (h ^ w).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(31)
}

/// Read the screen back and digest it, skipping volatile pixels.
pub fn capture() -> Option<Screenshot> {
    let (width, height, volatile) = {
        let g = DISPLAY.lock();
        let d = g.as_ref()?;
        (d.width, d.height, d.volatile.clone())
    };
    let mut row = vec![0u32; width as usize];
    let mut rows = Vec::with_capacity(height as usize);
    let mut hash = 0x5EED_u64;
    let mut pixels = 0;
    for y in 0..height {
        {
            let g = DISPLAY.lock();
            let d = g.as_ref()?;
            match &d.memory {
                Some(mem) => {
                    let start = (y * width) as usize;
                    row.copy_from_slice(mem.get(start..start + width as usize)?);
                }
                None => {
                    arch::fb::read_row(0, y, &mut row);
                }
            }
        }
        let skip: Vec<(u32, u32)> = volatile
            .iter()
            .filter(|r| y >= r.y && y < r.y + r.h)
            .map(|r| (r.x, r.x + r.w))
            .collect();
        let (h, n) = arch::fb::digest_row(u64::from(y), &row, &skip);
        pixels += n;
        rows.push(h);
        hash = mix(hash, h);
    }
    Some(Screenshot { hash, rows, pixels })
}
