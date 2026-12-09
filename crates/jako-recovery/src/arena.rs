// SPDX-License-Identifier: GPL-2.0-only
//! A bump arena of bytes with a hard cap.
//!
//! Speculative branches keep their memoized results and predicted syscall
//! arguments here. Every allocation is checked against the cap and reserved
//! with `try_reserve`, so exhaustion is an error value. [`Arena::reset`]
//! returns all memory at once, when the branch ends.

use alloc::vec::Vec;

/// A region of an arena.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    off: u32,
    len: u32,
}

impl Span {
    /// Length in bytes.
    pub const fn len(self) -> usize {
        self.len as usize
    }

    /// Whether the span is empty.
    pub const fn is_empty(self) -> bool {
        self.len == 0
    }
}

/// Why an allocation failed. The arena is unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArenaError {
    /// The allocation would exceed the arena's cap.
    Full,
    /// The memory allocator refused.
    Oom,
}

/// A byte arena of at most `cap` bytes.
#[derive(Debug)]
pub struct Arena {
    buf: Vec<u8>,
    cap: usize,
}

impl Arena {
    /// An empty arena of at most `cap` bytes (capped at `u32::MAX`). Nothing
    /// is allocated until the first [`Arena::alloc`].
    pub const fn new(cap: usize) -> Self {
        Self {
            buf: Vec::new(),
            cap: if cap > u32::MAX as usize {
                u32::MAX as usize
            } else {
                cap
            },
        }
    }

    /// Bytes in use.
    pub fn used(&self) -> usize {
        self.buf.len()
    }

    /// The cap.
    pub fn cap(&self) -> usize {
        self.cap
    }

    /// Copy `data` into the arena.
    pub fn alloc(&mut self, data: &[u8]) -> Result<Span, ArenaError> {
        let end = self
            .buf
            .len()
            .checked_add(data.len())
            .ok_or(ArenaError::Full)?;
        if end > self.cap {
            return Err(ArenaError::Full);
        }
        self.buf
            .try_reserve(data.len())
            .map_err(|_| ArenaError::Oom)?;
        let off = self.buf.len() as u32;
        self.buf.extend_from_slice(data);
        Ok(Span {
            off,
            len: data.len() as u32,
        })
    }

    /// The bytes of `span`, or `None` if it lies outside the arena's
    /// current contents (for example, after a reset).
    pub fn get(&self, span: Span) -> Option<&[u8]> {
        let start = span.off as usize;
        self.buf.get(start..start.checked_add(span.len())?)
    }

    /// Drop every allocation and give the memory back.
    pub fn reset(&mut self) {
        self.buf = Vec::new();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn alloc_get_and_cap() {
        let mut a = Arena::new(10);
        let x = a.alloc(b"hello").unwrap();
        let y = a.alloc(b"wor").unwrap();
        assert_eq!(a.get(x), Some(&b"hello"[..]));
        assert_eq!(a.get(y), Some(&b"wor"[..]));
        assert_eq!(a.alloc(b"ldx"), Err(ArenaError::Full));
        assert_eq!(a.used(), 8, "a failed allocation changes nothing");
        let z = a.alloc(b"!!").unwrap();
        assert_eq!(a.get(z), Some(&b"!!"[..]));
        assert_eq!(a.used(), a.cap());
    }

    #[test]
    fn reset_frees_everything() {
        let mut a = Arena::new(4);
        let x = a.alloc(b"abcd").unwrap();
        a.reset();
        assert_eq!(a.used(), 0);
        assert_eq!(a.get(x), None);
        assert!(a.alloc(b"wxyz").is_ok());
    }

    #[test]
    fn empty_allocations() {
        let mut a = Arena::new(0);
        let e = a.alloc(b"").unwrap();
        assert!(e.is_empty());
        assert_eq!(a.get(e), Some(&b""[..]));
        assert_eq!(a.alloc(b"x"), Err(ArenaError::Full));
    }
}
