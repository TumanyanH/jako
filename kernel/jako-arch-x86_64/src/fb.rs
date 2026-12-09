// SPDX-License-Identifier: GPL-2.0-only
//! The boot framebuffer (Limine's framebuffer request), as a safe pixel
//! device for the kernel's display service (M8c).
//!
//! Only 32-bit-per-pixel framebuffers are used; anything else is reported
//! as no framebuffer. Pixels cross this API as `0x00RRGGBB` and are
//! converted to the framebuffer's channel layout. All access is volatile
//! and bounds-checked, so a bad rectangle can never touch memory outside
//! the framebuffer.

use crate::sync::Once;
use limine::request::FramebufferRequest;

#[used]
#[unsafe(link_section = ".requests")]
static FRAMEBUFFER: FramebufferRequest = FramebufferRequest::new();

/// Size of the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FbInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

#[derive(Debug, Clone, Copy)]
struct Fb {
    /// HHDM virtual address of pixel (0, 0).
    base: usize,
    width: u32,
    height: u32,
    /// Bytes per row.
    pitch: usize,
    shifts: [u8; 3],
}

static FB: Once<Fb> = Once::new();

/// Read Limine's answer. Called once from `boot::init`.
pub(crate) fn init() {
    let Some(r) = FRAMEBUFFER.get_response() else {
        return;
    };
    let Some(fb) = r.framebuffers().next() else {
        return;
    };
    let (Ok(width), Ok(height), Ok(pitch)) = (
        u32::try_from(fb.width()),
        u32::try_from(fb.height()),
        usize::try_from(fb.pitch()),
    ) else {
        return;
    };
    let eight = |size: u8| size == 8;
    if fb.bpp() != 32
        || !eight(fb.red_mask_size())
        || !eight(fb.green_mask_size())
        || !eight(fb.blue_mask_size())
        || pitch < width as usize * 4
    {
        return;
    }
    FB.set(Fb {
        base: fb.addr() as usize,
        width,
        height,
        pitch,
        shifts: [
            fb.red_mask_shift(),
            fb.green_mask_shift(),
            fb.blue_mask_shift(),
        ],
    });
}

/// The framebuffer's size, if the bootloader set one up.
pub fn info() -> Option<FbInfo> {
    FB.get().map(|f| FbInfo {
        width: f.width,
        height: f.height,
    })
}

impl Fb {
    fn encode(&self, rgb: u32) -> u32 {
        let [r, g, b] = self.shifts;
        ((rgb >> 16) & 0xFF) << r | ((rgb >> 8) & 0xFF) << g | (rgb & 0xFF) << b
    }

    fn decode(&self, px: u32) -> u32 {
        let [r, g, b] = self.shifts;
        ((px >> r) & 0xFF) << 16 | ((px >> g) & 0xFF) << 8 | ((px >> b) & 0xFF)
    }

    /// Address of pixel (`x`, `y`) and how many pixels from there fit in the
    /// row, or `None` if (`x`, `y`) is off screen.
    fn at(&self, x: u32, y: u32) -> Option<(*mut u32, usize)> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let offset = y as usize * self.pitch + x as usize * 4;
        Some(((self.base + offset) as *mut u32, (self.width - x) as usize))
    }
}

/// Write `pixels` (`0x00RRGGBB`) to row `y` from column `x`, clipped to the
/// screen. Returns the number of pixels written.
pub fn write_row(x: u32, y: u32, pixels: &[u32]) -> usize {
    let Some(fb) = FB.get() else { return 0 };
    let Some((ptr, room)) = fb.at(x, y) else {
        return 0;
    };
    let n = pixels.len().min(room);
    for (i, &p) in pixels.iter().take(n).enumerate() {
        // SAFETY: `at` checked that (x, y) is on screen and `room` pixels
        // follow it in the row, so `ptr + i` (i < room) stays inside the
        // framebuffer Limine mapped in the HHDM. Volatile, because it is
        // device memory.
        unsafe { ptr.wrapping_add(i).write_volatile(fb.encode(p)) };
    }
    n
}

/// Convert little-endian pixels as user space sends them to `0x00RRGGBB`,
/// ignoring the top byte. Pure computation; it lives here so it is compiled
/// optimized with the rest of the frame layer (see `Cargo.toml`): unoptimized,
/// this loop alone kept a CPU busy while a window was dragged.
pub fn pixels_from_le(bytes: &[u8], out: &mut [u32]) {
    for (px, b) in out.iter_mut().zip(bytes.as_chunks::<4>().0) {
        *px = u32::from_le_bytes(*b) & 0x00FF_FFFF;
    }
}

/// Read row `y` from column `x` into `out` (`0x00RRGGBB`), clipped to the
/// screen. Returns the number of pixels read.
pub fn read_row(x: u32, y: u32, out: &mut [u32]) -> usize {
    let Some(fb) = FB.get() else { return 0 };
    let Some((ptr, room)) = fb.at(x, y) else {
        return 0;
    };
    let n = out.len().min(room);
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        // SAFETY: as in `write_row`, reading instead of writing.
        *slot = fb.decode(unsafe { ptr.wrapping_add(i).read_volatile() });
    }
    n
}

/// Digest one row of pixels for a screen comparison, skipping the columns
/// in `skip` (half-open `[from, to)` ranges). Returns the digest and the
/// pixels counted. Pure computation; it lives here so it is compiled
/// optimized with the rest of the frame layer (see `Cargo.toml`).
pub fn digest_row(seed: u64, pixels: &[u32], skip: &[(u32, u32)]) -> (u64, u64) {
    let mut h = seed;
    let mut n = 0;
    for (x, &p) in pixels.iter().enumerate() {
        let x = x as u32;
        if skip.iter().any(|&(a, b)| x >= a && x < b) {
            continue;
        }
        h = (h ^ (u64::from(p) | u64::from(x) << 32))
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .rotate_left(31);
        n += 1;
    }
    (h, n)
}
