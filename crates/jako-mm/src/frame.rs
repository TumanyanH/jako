// SPDX-License-Identifier: GPL-2.0-only
//! Bitmap physical frame allocator.
//!
//! One bit per 4 KiB frame (set = used). It is simple and easy to verify,
//! but contiguous searches are O(n). A buddy allocator may replace it (OPEN-11).

use core::fmt;

/// Physical frame number (physical address / 4096).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Pfn(pub u64);

impl Pfn {
    /// Frame containing physical address `addr`.
    pub const fn containing(addr: u64) -> Self {
        Self(addr / crate::PAGE_SIZE)
    }

    /// Physical address of the first byte of this frame.
    pub const fn addr(self) -> u64 {
        self.0 * crate::PAGE_SIZE
    }
}

impl fmt::Debug for Pfn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pfn({:#x})", self.addr())
    }
}

/// Errors from [`BitmapFrameAllocator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The range extends past the frames this allocator manages.
    OutOfRange,
    /// A frame being freed was already free (double free).
    NotAllocated,
    /// `count` or `align` was zero, or `align` is not a power of two.
    InvalidArgument,
    /// The bitmap slice is too small for the requested frame count.
    BitmapTooSmall,
}

/// Number of `u64` words needed to track `frames` frames.
pub const fn words_for(frames: u64) -> usize {
    frames.div_ceil(64) as usize
}

/// Bitmap allocator over frames `0..frames`. All frames start *used*; the
/// caller frees the ranges that the firmware memory map reports as usable.
#[derive(Debug)]
pub struct BitmapFrameAllocator<'a> {
    words: &'a mut [u64],
    frames: u64,
    free: u64,
    /// Where the next search starts (next-fit), to avoid rescanning low memory.
    hint: u64,
}

impl<'a> BitmapFrameAllocator<'a> {
    /// Create an allocator with every frame marked used.
    pub fn new(words: &'a mut [u64], frames: u64) -> Result<Self, FrameError> {
        let needed = words_for(frames);
        let words = words.get_mut(..needed).ok_or(FrameError::BitmapTooSmall)?;
        words.fill(u64::MAX);
        Ok(Self {
            words,
            frames,
            free: 0,
            hint: 0,
        })
    }

    /// Frames managed (free or used).
    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    /// Frames currently free.
    pub fn free_frames(&self) -> u64 {
        self.free
    }

    fn is_used(&self, pfn: u64) -> bool {
        // Out-of-range frames count as used, so searches never return them.
        self.words
            .get((pfn / 64) as usize)
            .is_none_or(|w| w & (1 << (pfn % 64)) != 0)
    }

    fn set(&mut self, pfn: u64, used: bool) {
        if let Some(w) = self.words.get_mut((pfn / 64) as usize) {
            let bit = 1 << (pfn % 64);
            if used {
                *w |= bit;
            } else {
                *w &= !bit;
            }
        }
    }

    fn check_range(&self, start: Pfn, count: u64) -> Result<(), FrameError> {
        match start.0.checked_add(count) {
            Some(end) if end <= self.frames => Ok(()),
            _ => Err(FrameError::OutOfRange),
        }
    }

    /// Mark `count` frames starting at `start` as free (boot-time setup).
    /// Frames that are already free are left alone.
    pub fn add_free_range(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        self.check_range(start, count)?;
        for pfn in start.0..start.0 + count {
            if self.is_used(pfn) {
                self.set(pfn, false);
                self.free += 1;
            }
        }
        Ok(())
    }

    /// Mark `count` frames starting at `start` as used, whether or not they
    /// were free (boot-time setup, e.g. the bitmap's own frames).
    pub fn reserve_range(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        self.check_range(start, count)?;
        for pfn in start.0..start.0 + count {
            if !self.is_used(pfn) {
                self.set(pfn, true);
                self.free -= 1;
            }
        }
        Ok(())
    }

    /// Allocate `count` physically contiguous frames whose first frame number
    /// is a multiple of `align` (in frames). Returns `None` when no such run exists.
    pub fn alloc(&mut self, count: u64, align: u64) -> Option<Pfn> {
        if count == 0 || align == 0 || !align.is_power_of_two() || count > self.free {
            return None;
        }
        let found = self
            .search(self.hint, self.frames, count, align)
            .or_else(|| self.search(0, self.hint.saturating_add(count), count, align))?;
        for pfn in found..found + count {
            self.set(pfn, true);
        }
        self.free -= count;
        self.hint = found + count;
        Some(Pfn(found))
    }

    /// First-fit search for an aligned free run starting in `[from, until)`.
    fn search(&self, from: u64, until: u64, count: u64, align: u64) -> Option<u64> {
        let until = until.min(self.frames);
        let mut start = from.next_multiple_of(align);
        while start.checked_add(count)? <= self.frames && start < until {
            // Skip fully used 64-frame words quickly.
            if start.is_multiple_of(64) && self.words.get((start / 64) as usize) == Some(&u64::MAX)
            {
                start = (start + 64).next_multiple_of(align);
                continue;
            }
            match (start..start + count).find(|&pfn| self.is_used(pfn)) {
                None => return Some(start),
                Some(used) => start = (used + 1).next_multiple_of(align),
            }
        }
        None
    }

    /// Free `count` frames starting at `start`. Fails without changing
    /// anything if any of them is not currently allocated.
    pub fn free(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        if count == 0 {
            return Err(FrameError::InvalidArgument);
        }
        self.check_range(start, count)?;
        if (start.0..start.0 + count).any(|pfn| !self.is_used(pfn)) {
            return Err(FrameError::NotAllocated);
        }
        for pfn in start.0..start.0 + count {
            self.set(pfn, false);
        }
        self.free += count;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec;
    use std::vec::Vec;

    fn allocator(words: &mut [u64], frames: u64) -> BitmapFrameAllocator<'_> {
        let mut a = BitmapFrameAllocator::new(words, frames).unwrap();
        a.add_free_range(Pfn(0), frames).unwrap();
        a
    }

    #[test]
    fn starts_fully_used() {
        let mut w = vec![0; 2];
        let mut a = BitmapFrameAllocator::new(&mut w, 100).unwrap();
        assert_eq!(a.free_frames(), 0);
        assert_eq!(a.alloc(1, 1), None);
    }

    #[test]
    fn bitmap_too_small() {
        let mut w = vec![0; 1];
        assert_eq!(
            BitmapFrameAllocator::new(&mut w, 65).unwrap_err(),
            FrameError::BitmapTooSmall
        );
    }

    #[test]
    fn alloc_free_roundtrip() {
        let mut w = vec![0; 2];
        let mut a = allocator(&mut w, 128);
        let p = a.alloc(3, 1).unwrap();
        assert_eq!(a.free_frames(), 125);
        a.free(p, 3).unwrap();
        assert_eq!(a.free_frames(), 128);
    }

    #[test]
    fn double_free_is_rejected_atomically() {
        let mut w = vec![0; 1];
        let mut a = allocator(&mut w, 64);
        let p = a.alloc(2, 1).unwrap();
        a.free(Pfn(p.0 + 1), 1).unwrap();
        // Frame p is used, frame p+1 is free: the whole free must fail.
        assert_eq!(a.free(p, 2), Err(FrameError::NotAllocated));
        assert_eq!(a.free_frames(), 63);
        a.free(p, 1).unwrap();
        assert_eq!(a.free_frames(), 64);
    }

    #[test]
    fn respects_alignment_and_holes() {
        let mut w = vec![0; 4];
        let mut a = allocator(&mut w, 256);
        a.reserve_range(Pfn(0), 1).unwrap(); // frame 0 used
        // Frame 0 is taken, so the first 16-aligned run starts at 16.
        assert_eq!(a.alloc(4, 16), Some(Pfn(16)));
    }

    #[test]
    fn out_of_range() {
        let mut w = vec![0; 1];
        let mut a = allocator(&mut w, 64);
        assert_eq!(a.free(Pfn(63), 2), Err(FrameError::OutOfRange));
        assert_eq!(
            a.add_free_range(Pfn(u64::MAX), 2),
            Err(FrameError::OutOfRange)
        );
        assert_eq!(a.alloc(65, 1), None);
    }

    #[test]
    fn wraps_around_to_low_memory() {
        let mut w = vec![0; 1];
        let mut a = allocator(&mut w, 64);
        let first = a.alloc(60, 1).unwrap();
        a.free(first, 60).unwrap();
        // Hint now sits at 60; a 10-frame run only fits after wrapping.
        assert_eq!(a.alloc(10, 1), Some(Pfn(0)));
    }

    /// Deterministic pseudo-random stress test against a simple model.
    #[test]
    fn randomized_against_model() {
        const FRAMES: u64 = 1000;
        let mut w = vec![0; words_for(FRAMES)];
        let mut a = allocator(&mut w, FRAMES);
        let mut model = vec![false; FRAMES as usize]; // true = used
        let mut live: Vec<(Pfn, u64)> = Vec::new();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..20_000 {
            if next() % 3 != 0 || live.is_empty() {
                let count = 1 + next() % 8;
                let align = 1 << (next() % 4);
                if let Some(p) = a.alloc(count, align) {
                    assert_eq!(p.0 % align, 0);
                    for f in p.0..p.0 + count {
                        assert!(!model[f as usize], "frame {f} handed out twice");
                        model[f as usize] = true;
                    }
                    live.push((p, count));
                }
            } else {
                let (p, count) = live.swap_remove((next() % live.len() as u64) as usize);
                a.free(p, count).unwrap();
                for f in p.0..p.0 + count {
                    model[f as usize] = false;
                }
            }
            let used = model.iter().filter(|&&u| u).count() as u64;
            assert_eq!(a.free_frames(), FRAMES - used);
        }
    }
}
