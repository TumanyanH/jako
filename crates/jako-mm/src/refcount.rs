// SPDX-License-Identifier: GPL-2.0-only
//! Per-frame reference counts for copy-on-write sharing.
//!
//! A count of 0 means the frame is not owned by any address space. Mapping a
//! frame into a space sets it to 1, and every COW share adds 1. The frame
//! returns to the allocator when the count drops back to 0.

use crate::Pfn;

/// Errors from [`FrameRefcounts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefcountError {
    /// The frame is outside the table.
    OutOfRange,
    /// The count would exceed `u16::MAX`.
    Overflow,
    /// The count is already 0.
    Underflow,
}

/// One `u16` count per physical frame.
#[derive(Debug)]
pub struct FrameRefcounts<'a> {
    counts: &'a mut [u16],
}

impl<'a> FrameRefcounts<'a> {
    /// Wrap `counts` (one entry per frame), zeroing it.
    pub fn new(counts: &'a mut [u16]) -> Self {
        counts.fill(0);
        Self { counts }
    }

    /// Current count of `pfn`.
    pub fn get(&self, pfn: Pfn) -> Result<u16, RefcountError> {
        self.counts
            .get(pfn.0 as usize)
            .copied()
            .ok_or(RefcountError::OutOfRange)
    }

    /// Increment and return the new count.
    pub fn inc(&mut self, pfn: Pfn) -> Result<u16, RefcountError> {
        let c = self
            .counts
            .get_mut(pfn.0 as usize)
            .ok_or(RefcountError::OutOfRange)?;
        *c = c.checked_add(1).ok_or(RefcountError::Overflow)?;
        Ok(*c)
    }

    /// Decrement and return the new count (0 means "free the frame now").
    pub fn dec(&mut self, pfn: Pfn) -> Result<u16, RefcountError> {
        let c = self
            .counts
            .get_mut(pfn.0 as usize)
            .ok_or(RefcountError::OutOfRange)?;
        *c = c.checked_sub(1).ok_or(RefcountError::Underflow)?;
        Ok(*c)
    }

    /// Number of frames with a non-zero count.
    pub fn referenced_frames(&self) -> usize {
        self.counts.iter().filter(|&&c| c != 0).count()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn inc_dec_and_errors() {
        let mut buf = [7u16; 4];
        let mut rc = FrameRefcounts::new(&mut buf);
        assert_eq!(rc.referenced_frames(), 0);
        assert_eq!(rc.inc(Pfn(1)), Ok(1));
        assert_eq!(rc.inc(Pfn(1)), Ok(2));
        assert_eq!(rc.referenced_frames(), 1);
        assert_eq!(rc.dec(Pfn(1)), Ok(1));
        assert_eq!(rc.dec(Pfn(1)), Ok(0));
        assert_eq!(rc.dec(Pfn(1)), Err(RefcountError::Underflow));
        assert_eq!(rc.inc(Pfn(4)), Err(RefcountError::OutOfRange));
    }

    #[test]
    fn overflow_is_reported() {
        let mut buf = [0u16; 1];
        let mut rc = FrameRefcounts::new(&mut buf);
        for _ in 0..u16::MAX {
            rc.inc(Pfn(0)).unwrap();
        }
        assert_eq!(rc.inc(Pfn(0)), Err(RefcountError::Overflow));
        assert_eq!(rc.get(Pfn(0)), Ok(u16::MAX));
    }
}
