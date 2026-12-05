// SPDX-License-Identifier: GPL-2.0-only
//! The memory map of a Linux process: which ranges are reserved, with what
//! protection.
//!
//! Mapping is lazy. A region only reserves addresses; the kernel maps a
//! zeroed page when the program first touches it (a not-present fault
//! inside a region whose protection allows the access). So `mmap` of a
//! large region, or the 8 MiB stack, costs nothing until it is used.
//!
//! Every operation returns the [`Change`]s the kernel must apply to pages
//! that may already be present: unmap them, or change their protection.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::PAGE;

/// Page protection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct Prot {
    /// Readable.
    pub read: bool,
    /// Writable.
    pub write: bool,
    /// Executable.
    pub exec: bool,
}

impl Prot {
    /// From `PROT_*` bits.
    pub const fn from_bits(bits: u64) -> Self {
        Self {
            read: bits & crate::abi::mm::PROT_READ != 0,
            write: bits & crate::abi::mm::PROT_WRITE != 0,
            exec: bits & crate::abi::mm::PROT_EXEC != 0,
        }
    }

    /// No access.
    pub const NONE: Self = Self {
        read: false,
        write: false,
        exec: false,
    };

    /// Read and write.
    pub const RW: Self = Self {
        read: true,
        write: true,
        exec: false,
    };

    /// Whether an access is allowed. On x86_64 every mapped page is
    /// readable, so any access needs at least one bit.
    pub fn allows(self, write: bool, exec: bool) -> bool {
        (self.read || self.write || self.exec) && (!write || self.write) && (!exec || self.exec)
    }
}

/// What a region holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// An ELF segment (mapped eagerly at load).
    Image,
    /// The `brk` heap.
    Heap,
    /// The main thread's stack.
    Stack,
    /// An anonymous `mmap`.
    Anon,
}

/// A reserved range `[start, end)`, page-aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Region {
    /// First address.
    pub start: u64,
    /// One past the last address.
    pub end: u64,
    /// Protection.
    pub prot: Prot,
    /// What it holds.
    pub kind: Kind,
}

/// A change the kernel applies to present pages in `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Unmap them (and free their frames).
    Unmap {
        /// First address.
        start: u64,
        /// One past the last.
        end: u64,
    },
    /// Give them this protection.
    Protect {
        /// First address.
        start: u64,
        /// One past the last.
        end: u64,
        /// New protection.
        prot: Prot,
    },
}

/// Why a memory-map operation failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmError {
    /// No room, or the range is not (fully) mapped (`ENOMEM`).
    NoMem,
    /// Bad alignment, length or address (`EINVAL`).
    Inval,
    /// `MAP_FIXED_NOREPLACE` over an existing mapping (`EEXIST`).
    Exist,
}

/// How `mmap` treats `addr`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// A hint: used if the range is free.
    Hint,
    /// `MAP_FIXED`: exactly there, replacing what is there.
    Fixed,
    /// `MAP_FIXED_NOREPLACE`: exactly there, or `Exist`.
    FixedNoReplace,
}

/// Where `mmap` may place regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    /// Lowest address `mmap` picks.
    pub mmap_floor: u64,
    /// `mmap` picks addresses below this, top-down.
    pub mmap_top: u64,
    /// Highest user address + 1.
    pub user_end: u64,
    /// Largest heap (`brk`) size.
    pub max_heap: u64,
}

/// The memory map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vm {
    regions: BTreeMap<u64, Region>,
    layout: Layout,
    brk_start: u64,
    brk: u64,
}

fn page_up(x: u64) -> Option<u64> {
    x.checked_next_multiple_of(PAGE)
}

impl Vm {
    /// An empty map.
    pub fn new(layout: Layout) -> Self {
        Self {
            regions: BTreeMap::new(),
            layout,
            brk_start: 0,
            brk: 0,
        }
    }

    /// Every region, ascending.
    pub fn regions(&self) -> impl Iterator<Item = &Region> {
        self.regions.values()
    }

    /// The region containing `addr`.
    pub fn find(&self, addr: u64) -> Option<&Region> {
        self.regions
            .range(..=addr)
            .next_back()
            .map(|(_, r)| r)
            .filter(|r| addr < r.end)
    }

    fn overlaps(&self, start: u64, end: u64) -> bool {
        self.regions
            .range(..end)
            .next_back()
            .is_some_and(|(_, r)| r.end > start)
    }

    /// Reserve `[start, end)` (page-aligned, free).
    pub fn add(&mut self, start: u64, end: u64, prot: Prot, kind: Kind) -> Result<(), VmError> {
        if !start.is_multiple_of(PAGE)
            || !end.is_multiple_of(PAGE)
            || start >= end
            || end > self.layout.user_end
        {
            return Err(VmError::Inval);
        }
        if self.overlaps(start, end) {
            return Err(VmError::Exist);
        }
        self.regions.insert(
            start,
            Region {
                start,
                end,
                prot,
                kind,
            },
        );
        Ok(())
    }

    /// Cut `[start, end)` out of every region (splitting at the edges).
    /// Returns the cut-out pieces.
    fn cut(&mut self, start: u64, end: u64) -> Vec<Region> {
        let keys: Vec<u64> = self
            .regions
            .range(..end)
            .filter(|(_, r)| r.end > start)
            .map(|(&k, _)| k)
            .collect();
        let mut removed = Vec::new();
        for k in keys {
            let Some(r) = self.regions.remove(&k) else {
                continue;
            };
            if r.start < start {
                self.regions.insert(r.start, Region { end: start, ..r });
            }
            if r.end > end {
                self.regions.insert(end, Region { start: end, ..r });
            }
            removed.push(Region {
                start: r.start.max(start),
                end: r.end.min(end),
                ..r
            });
        }
        removed
    }

    /// Set where the heap starts: just past the executable's last segment.
    pub fn set_brk_start(&mut self, end_of_image: u64) -> Result<(), VmError> {
        let at = page_up(end_of_image).ok_or(VmError::Inval)?;
        self.brk_start = at;
        self.brk = at;
        Ok(())
    }

    /// The current program break.
    pub fn brk(&self) -> u64 {
        self.brk
    }

    /// `brk(req)`: move the break. Returns the new break, which is the old
    /// one if the request is refused (Linux reports failure that way).
    pub fn set_brk(&mut self, req: u64) -> (u64, Vec<Change>) {
        if req < self.brk_start || req - self.brk_start > self.layout.max_heap {
            return (self.brk, Vec::new());
        }
        let (Some(old_end), Some(new_end)) = (page_up(self.brk), page_up(req)) else {
            return (self.brk, Vec::new());
        };
        let mut changes = Vec::new();
        if new_end > old_end {
            if self.overlaps(old_end, new_end) || new_end > self.layout.user_end {
                return (self.brk, Vec::new());
            }
            // Grow the heap region (or start it).
            let heap = self
                .regions
                .range(..old_end)
                .next_back()
                .map(|(_, r)| *r)
                .filter(|r| r.kind == Kind::Heap && r.end == old_end);
            match heap {
                Some(r) => {
                    self.regions.insert(r.start, Region { end: new_end, ..r });
                }
                None => {
                    self.regions.insert(
                        old_end,
                        Region {
                            start: old_end,
                            end: new_end,
                            prot: Prot::RW,
                            kind: Kind::Heap,
                        },
                    );
                }
            }
        } else if new_end < old_end {
            self.cut(new_end, old_end);
            changes.push(Change::Unmap {
                start: new_end,
                end: old_end,
            });
        }
        self.brk = req;
        (req, changes)
    }

    /// A free range of `len` bytes, top-down below `mmap_top`.
    fn find_free(&self, len: u64) -> Option<u64> {
        let mut top = self.layout.mmap_top;
        for r in self.regions.range(..self.layout.mmap_top).rev() {
            let r = r.1;
            if r.end <= top && top - r.end >= len {
                return Some(top - len).filter(|&a| a >= self.layout.mmap_floor);
            }
            top = top.min(r.start);
        }
        top.checked_sub(len)
            .filter(|&a| a >= self.layout.mmap_floor)
    }

    /// `mmap` of an anonymous region. Returns its address.
    pub fn map(
        &mut self,
        addr: u64,
        len: u64,
        prot: Prot,
        placement: Placement,
    ) -> Result<(u64, Vec<Change>), VmError> {
        let len = page_up(len).filter(|&l| l > 0).ok_or(VmError::Inval)?;
        let fits = |a: u64| {
            a.is_multiple_of(PAGE)
                && a > 0
                && a.checked_add(len)
                    .is_some_and(|e| e <= self.layout.user_end)
        };
        let mut changes = Vec::new();
        let at = match placement {
            Placement::Fixed | Placement::FixedNoReplace => {
                if !fits(addr) {
                    return Err(VmError::Inval);
                }
                if self.overlaps(addr, addr + len) {
                    if placement == Placement::FixedNoReplace {
                        return Err(VmError::Exist);
                    }
                    self.cut(addr, addr + len);
                    changes.push(Change::Unmap {
                        start: addr,
                        end: addr + len,
                    });
                }
                addr
            }
            Placement::Hint if addr != 0 && fits(addr) && !self.overlaps(addr, addr + len) => addr,
            Placement::Hint => self.find_free(len).ok_or(VmError::NoMem)?,
        };
        self.add(at, at + len, prot, Kind::Anon)?;
        Ok((at, changes))
    }

    /// `munmap`: unreserve `[addr, addr + len)` (holes are fine).
    pub fn unmap(&mut self, addr: u64, len: u64) -> Result<Vec<Change>, VmError> {
        let len = page_up(len).filter(|&l| l > 0).ok_or(VmError::Inval)?;
        let end = addr.checked_add(len).ok_or(VmError::Inval)?;
        if !addr.is_multiple_of(PAGE) || end > self.layout.user_end {
            return Err(VmError::Inval);
        }
        self.cut(addr, end);
        Ok(alloc::vec![Change::Unmap { start: addr, end }])
    }

    /// `mprotect`: every page of `[addr, addr + len)` must be reserved.
    pub fn protect(&mut self, addr: u64, len: u64, prot: Prot) -> Result<Vec<Change>, VmError> {
        if !addr.is_multiple_of(PAGE) {
            return Err(VmError::Inval);
        }
        let len = page_up(len).ok_or(VmError::NoMem)?;
        if len == 0 {
            return Ok(Vec::new());
        }
        let end = addr.checked_add(len).ok_or(VmError::NoMem)?;
        // Fully covered?
        let mut at = addr;
        for r in self.regions.range(..end).map(|(_, r)| r) {
            if r.end <= at {
                continue;
            }
            if r.start > at {
                return Err(VmError::NoMem);
            }
            at = r.end;
            if at >= end {
                break;
            }
        }
        if at < end {
            return Err(VmError::NoMem);
        }
        for r in self.cut(addr, end) {
            self.regions.insert(r.start, Region { prot, ..r });
        }
        Ok(alloc::vec![Change::Protect {
            start: addr,
            end,
            prot
        }])
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const LAYOUT: Layout = Layout {
        mmap_floor: 0x1000_0000,
        mmap_top: 0x7000_0000,
        user_end: 0x8000_0000,
        max_heap: 0x100_0000,
    };

    fn vm() -> Vm {
        let mut v = Vm::new(LAYOUT);
        v.add(0x40_0000, 0x41_0000, Prot::from_bits(5), Kind::Image)
            .unwrap();
        v.set_brk_start(0x40_f123).unwrap();
        v
    }

    #[test]
    fn brk_grows_and_shrinks() {
        let mut v = vm();
        assert_eq!(v.brk(), 0x41_0000);
        assert_eq!(v.set_brk(0).0, 0x41_0000); // query
        let (b, c) = v.set_brk(0x41_2345);
        assert_eq!((b, c.len()), (0x41_2345, 0));
        assert_eq!(v.find(0x41_2000).unwrap().kind, Kind::Heap);
        assert!(v.find(0x41_3000).is_none());
        let (b, c) = v.set_brk(0x41_0800);
        assert_eq!(b, 0x41_0800);
        assert_eq!(
            c,
            [Change::Unmap {
                start: 0x41_1000,
                end: 0x41_3000
            }]
        );
        assert_eq!(v.find(0x41_0000).unwrap().end, 0x41_1000);
        // Too far: refused, break unchanged.
        assert_eq!(v.set_brk(0x41_0000 + LAYOUT.max_heap + 1).0, 0x41_0800);
    }

    #[test]
    fn mmap_top_down_and_reuse() {
        let mut v = vm();
        let (a, _) = v.map(0, 0x2000, Prot::RW, Placement::Hint).unwrap();
        assert_eq!(a, 0x7000_0000 - 0x2000);
        let (b, _) = v.map(0, 0x1000, Prot::RW, Placement::Hint).unwrap();
        assert_eq!(b, a - 0x1000);
        v.unmap(a, 0x2000).unwrap();
        let (c, _) = v.map(0, 0x1000, Prot::RW, Placement::Hint).unwrap();
        assert_eq!(c, 0x7000_0000 - 0x1000);
        // A free hint is honoured.
        let (d, _) = v.map(0x2000_0000, 10, Prot::RW, Placement::Hint).unwrap();
        assert_eq!(d, 0x2000_0000);
        assert_eq!(v.find(0x2000_0fff).unwrap().end, 0x2000_1000);
    }

    #[test]
    fn fixed_replaces_and_noreplace_refuses() {
        let mut v = vm();
        v.map(0x2000_0000, 0x3000, Prot::RW, Placement::Fixed)
            .unwrap();
        assert_eq!(
            v.map(0x2000_1000, 0x1000, Prot::RW, Placement::FixedNoReplace),
            Err(VmError::Exist)
        );
        let (a, c) = v
            .map(0x2000_1000, 0x1000, Prot::from_bits(1), Placement::Fixed)
            .unwrap();
        assert_eq!(a, 0x2000_1000);
        assert_eq!(c.len(), 1);
        assert_eq!(v.find(0x2000_0000).unwrap().end, 0x2000_1000);
        assert!(!v.find(0x2000_1000).unwrap().prot.write);
        assert_eq!(v.find(0x2000_2000).unwrap().start, 0x2000_2000);
        assert_eq!(
            v.map(0x123, 1, Prot::RW, Placement::Fixed),
            Err(VmError::Inval)
        );
    }

    #[test]
    fn munmap_splits() {
        let mut v = vm();
        v.map(0x2000_0000, 0x3000, Prot::RW, Placement::Fixed)
            .unwrap();
        v.unmap(0x2000_1000, 0x1000).unwrap();
        assert!(v.find(0x2000_1000).is_none());
        assert!(v.find(0x2000_0000).is_some());
        assert!(v.find(0x2000_2000).is_some());
        assert_eq!(v.unmap(0x2000_0001, 1), Err(VmError::Inval));
    }

    #[test]
    fn mprotect_needs_full_cover() {
        let mut v = vm();
        v.map(0x2000_0000, 0x2000, Prot::RW, Placement::Fixed)
            .unwrap();
        assert_eq!(
            v.protect(0x2000_0000, 0x3000, Prot::default()),
            Err(VmError::NoMem)
        );
        let c = v.protect(0x2000_1000, 0x1000, Prot::from_bits(1)).unwrap();
        assert_eq!(c.len(), 1);
        assert!(v.find(0x2000_0000).unwrap().prot.write);
        assert!(!v.find(0x2000_1000).unwrap().prot.write);
        assert!(!Prot::default().allows(false, false));
        assert!(Prot::from_bits(1).allows(false, false));
        assert!(!Prot::from_bits(1).allows(true, false));
    }
}
