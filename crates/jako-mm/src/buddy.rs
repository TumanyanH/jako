// SPDX-License-Identifier: GPL-2.0-only
//! Buddy physical frame allocator with per-frame metadata (ADR-0023).
//!
//! Every tracked frame has a 16-byte [`FrameMeta`] entry in a caller-supplied
//! table. The entry holds:
//! - the frame's state;
//! - its COW reference count (folding in the old separate refcount table);
//! - an owner tag;
//! - the free-list links.
//!
//! Free memory is kept as naturally aligned power-of-two blocks, in one
//! doubly linked list per order (0 to [`MAX_ORDER`]). The lists are
//! intrusive: their links live in the blocks' head entries.
//!
//! The interface counts frames, as the bitmap allocator did:
//! - `alloc(count, align)` takes a block of the smallest order that fits,
//!   splits larger blocks as needed, and returns the unused tail to the free
//!   lists;
//! - `free(start, count)` releases any run of allocated frames, which need
//!   not be a run that one `alloc` returned. The run is cut into maximal
//!   aligned blocks, and each block merges with its free buddies.
//!
//! Every allocated frame is marked individually, so a double free, or a free
//! of part of a free block, is detected and rejected before anything changes.
//!
//! [`BuddyFrameAllocator::check`] verifies every structural invariant in
//! O(frames). The host tests run it after every operation.

use crate::frame::{FrameError, Pfn};

/// Largest block order: 2^18 frames = 1 GiB.
pub const MAX_ORDER: u8 = 18;
const ORDERS: usize = MAX_ORDER as usize + 1;
const NIL: u32 = u32::MAX;

// Frame states (stored as `u8`, so a table over raw memory is always valid).
/// Not managed: firmware, holes, boot-time reservations.
const RESERVED: u8 = 0;
/// Handed out by `alloc`.
const ALLOCATED: u8 = 1;
/// Free, inside a free block but not its head.
const FREE: u8 = 2;
/// Free, and the head of a free block of `order`, linked into that order's list.
const FREE_HEAD: u8 = 3;

/// Who a frame was allocated for. The frame layer assigns the values,
/// e.g. the speculative pool tags its frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Owner(pub u16);

impl Owner {
    /// The default owner of a new allocation.
    pub const KERNEL: Owner = Owner(0);
}

/// Metadata of one physical frame. All fields are plain integers, so a table
/// over raw memory is valid before [`BuddyFrameAllocator::new`] initializes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    next: u32,
    prev: u32,
    refcount: u16,
    owner: u16,
    state: u8,
    order: u8,
    _reserved: u16,
}

impl FrameMeta {
    /// An unmanaged frame.
    pub const RESERVED: FrameMeta = FrameMeta {
        next: NIL,
        prev: NIL,
        refcount: 0,
        owner: 0,
        state: RESERVED,
        order: 0,
        _reserved: 0,
    };
}

/// Bytes of metadata per frame.
pub const META_BYTES: usize = core::mem::size_of::<FrameMeta>();

/// Errors from the reference-count operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefcountError {
    /// The frame is outside the table.
    OutOfRange,
    /// The frame is not allocated, so it cannot be referenced.
    NotAllocated,
    /// The count would exceed `u16::MAX`.
    Overflow,
    /// The count is already 0.
    Underflow,
}

/// Buddy allocator over frames `0..frames`. All frames start reserved; the
/// caller frees the ranges that the firmware memory map reports as usable.
#[derive(Debug)]
pub struct BuddyFrameAllocator<'a> {
    meta: &'a mut [FrameMeta],
    frames: u64,
    free: u64,
    referenced: u64,
    heads: [u32; ORDERS],
    blocks: [u64; ORDERS],
}

/// Largest order of an aligned block that starts at `s` and ends at or before `end`.
fn block_order(s: u64, end: u64) -> u8 {
    let align = if s == 0 {
        u32::from(MAX_ORDER)
    } else {
        s.trailing_zeros()
    };
    let size = 63 - (end - s).leading_zeros();
    // Both are at most 63, and the result is capped at MAX_ORDER.
    align.min(size).min(u32::from(MAX_ORDER)) as u8
}

impl<'a> BuddyFrameAllocator<'a> {
    /// Create an allocator over `frames` frames, every one reserved. `meta`
    /// needs at least `frames` entries; its contents are overwritten.
    pub fn new(meta: &'a mut [FrameMeta], frames: u64) -> Result<Self, FrameError> {
        if frames >= u64::from(NIL) {
            return Err(FrameError::OutOfRange);
        }
        let meta = meta
            .get_mut(..frames as usize)
            .ok_or(FrameError::TableTooSmall)?;
        meta.fill(FrameMeta::RESERVED);
        Ok(Self {
            meta,
            frames,
            free: 0,
            referenced: 0,
            heads: [NIL; ORDERS],
            blocks: [0; ORDERS],
        })
    }

    /// Frames managed (free, allocated or reserved).
    pub fn total_frames(&self) -> u64 {
        self.frames
    }

    /// Frames currently free.
    pub fn free_frames(&self) -> u64 {
        self.free
    }

    /// Frames with a non-zero reference count. O(1).
    pub fn referenced_frames(&self) -> u64 {
        self.referenced
    }

    /// Free blocks of `order`.
    pub fn free_blocks(&self, order: u8) -> u64 {
        self.blocks.get(usize::from(order)).copied().unwrap_or(0)
    }

    fn get(&self, pfn: u64) -> FrameMeta {
        self.meta
            .get(pfn as usize)
            .copied()
            .unwrap_or(FrameMeta::RESERVED)
    }

    fn at(&mut self, pfn: u64) -> Option<&mut FrameMeta> {
        self.meta.get_mut(pfn as usize)
    }

    fn set_state(&mut self, pfn: u64, state: u8) {
        if let Some(m) = self.at(pfn) {
            m.state = state;
        }
    }

    fn check_range(&self, start: Pfn, count: u64) -> Result<(), FrameError> {
        match start.0.checked_add(count) {
            Some(end) if end <= self.frames => Ok(()),
            _ => Err(FrameError::OutOfRange),
        }
    }

    /// Link the free block at `pfn` into the list of `order`.
    fn push(&mut self, pfn: u64, order: u8) {
        let o = usize::from(order);
        let next = self.heads.get(o).copied().unwrap_or(NIL);
        if let Some(m) = self.at(pfn) {
            m.state = FREE_HEAD;
            m.order = order;
            m.prev = NIL;
            m.next = next;
        }
        if next != NIL
            && let Some(n) = self.at(u64::from(next))
        {
            n.prev = pfn as u32;
        }
        if let Some(h) = self.heads.get_mut(o) {
            *h = pfn as u32;
        }
        if let Some(b) = self.blocks.get_mut(o) {
            *b += 1;
        }
    }

    /// Unlink the free block whose head is `pfn`. Its head becomes an
    /// interior free frame.
    fn unlink(&mut self, pfn: u64) {
        let m = self.get(pfn);
        let o = usize::from(m.order);
        if m.prev == NIL {
            if let Some(h) = self.heads.get_mut(o) {
                *h = m.next;
            }
        } else if let Some(p) = self.at(u64::from(m.prev)) {
            p.next = m.next;
        }
        if m.next != NIL
            && let Some(n) = self.at(u64::from(m.next))
        {
            n.prev = m.prev;
        }
        if let Some(b) = self.blocks.get_mut(o) {
            *b -= 1;
        }
        if let Some(m) = self.at(pfn) {
            m.state = FREE;
            m.next = NIL;
            m.prev = NIL;
            m.order = 0;
        }
    }

    /// Insert the block `pfn` of `order` (its frames already marked free),
    /// merging it with free buddies.
    fn insert_block(&mut self, mut pfn: u64, mut order: u8) {
        while order < MAX_ORDER {
            let buddy = pfn ^ (1 << order);
            let b = self.get(buddy);
            if b.state != FREE_HEAD || b.order != order {
                break;
            }
            self.unlink(buddy);
            if let Some(m) = self.at(pfn) {
                m.state = FREE;
            }
            pfn = pfn.min(buddy);
            order += 1;
        }
        self.push(pfn, order);
    }

    /// Insert frames `start..end` (already marked free) as maximal aligned blocks.
    fn insert_range(&mut self, start: u64, end: u64) {
        let mut s = start;
        while s < end {
            let order = block_order(s, end);
            self.insert_block(s, order);
            s += 1 << order;
        }
    }

    /// Mark `start..end` free and insert it.
    fn free_run(&mut self, start: u64, end: u64) {
        for pfn in start..end {
            if let Some(m) = self.at(pfn) {
                *m = FrameMeta {
                    state: FREE,
                    ..FrameMeta::RESERVED
                };
            }
        }
        self.insert_range(start, end);
        self.free += end - start;
    }

    /// Take the single free frame `pfn` out of its free block, splitting the
    /// block around it. The frame is left in state `FREE`, unlinked.
    fn carve(&mut self, pfn: u64) {
        let mut found = None;
        for order in 0..=MAX_ORDER {
            let head = pfn & !((1u64 << order) - 1);
            let m = self.get(head);
            if m.state == FREE_HEAD && m.order == order {
                found = Some((head, order));
                break;
            }
        }
        let Some((mut head, mut order)) = found else {
            return;
        };
        self.unlink(head);
        while order > 0 {
            order -= 1;
            let half = 1u64 << order;
            if pfn < head + half {
                self.push(head + half, order);
            } else {
                self.push(head, order);
                head += half;
            }
        }
    }

    /// Make reserved frames in `count` frames from `start` free (boot-time
    /// setup). Frames that are already free are left alone. Fails, changing
    /// nothing, if any frame in the range is allocated.
    pub fn add_free_range(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        self.check_range(start, count)?;
        let end = start.0 + count;
        if (start.0..end).any(|p| self.get(p).state == ALLOCATED) {
            return Err(FrameError::InUse);
        }
        let mut p = start.0;
        while p < end {
            if self.get(p).state != RESERVED {
                p += 1;
                continue;
            }
            let run = p;
            while p < end && self.get(p).state == RESERVED {
                p += 1;
            }
            self.free_run(run, p);
        }
        Ok(())
    }

    /// Mark `count` frames from `start` as reserved if they are free
    /// (boot-time setup, e.g. the metadata table's own frames). Allocated
    /// and reserved frames are left as they are.
    pub fn reserve_range(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        self.check_range(start, count)?;
        for pfn in start.0..start.0 + count {
            if matches!(self.get(pfn).state, FREE | FREE_HEAD) {
                self.carve(pfn);
                self.set_state(pfn, RESERVED);
                self.free -= 1;
            }
        }
        Ok(())
    }

    /// Allocate `count` physically contiguous frames whose first frame number
    /// is a multiple of `align` (in frames). Returns `None` when no such run
    /// exists. The frames get refcount 0 and owner [`Owner::KERNEL`].
    pub fn alloc(&mut self, count: u64, align: u64) -> Option<Pfn> {
        if count == 0 || align == 0 || !align.is_power_of_two() || count > self.free {
            return None;
        }
        let need = count.checked_next_power_of_two()?.max(align);
        let k = need.trailing_zeros();
        if k > u32::from(MAX_ORDER) {
            return None;
        }
        let k = k as u8;
        let mut j = (k..=MAX_ORDER).find(|&o| self.heads.get(usize::from(o)) != Some(&NIL))?;
        let pfn = u64::from(*self.heads.get(usize::from(j))?);
        self.unlink(pfn);
        while j > k {
            j -= 1;
            self.push(pfn + (1 << j), j);
        }
        for f in pfn..pfn + count {
            if let Some(m) = self.at(f) {
                *m = FrameMeta {
                    state: ALLOCATED,
                    ..FrameMeta::RESERVED
                };
            }
        }
        self.free -= count;
        // The unused tail stays free; its frames are still in state FREE.
        self.insert_range(pfn + count, pfn + (1 << k));
        Some(Pfn(pfn))
    }

    /// Free `count` frames from `start`. Fails without changing anything if
    /// any of them is not allocated (`NotAllocated`) or is still referenced
    /// (`InUse`).
    pub fn free(&mut self, start: Pfn, count: u64) -> Result<(), FrameError> {
        if count == 0 {
            return Err(FrameError::InvalidArgument);
        }
        self.check_range(start, count)?;
        let end = start.0 + count;
        for p in start.0..end {
            let m = self.get(p);
            if m.state != ALLOCATED {
                return Err(FrameError::NotAllocated);
            }
            if m.refcount != 0 {
                return Err(FrameError::InUse);
            }
        }
        self.free_run(start.0, end);
        Ok(())
    }

    /// Reference count of `pfn` (0 for frames that are not allocated).
    pub fn refcount(&self, pfn: Pfn) -> Result<u16, RefcountError> {
        self.meta
            .get(pfn.0 as usize)
            .map(|m| m.refcount)
            .ok_or(RefcountError::OutOfRange)
    }

    fn allocated_mut(&mut self, pfn: Pfn) -> Result<&mut FrameMeta, RefcountError> {
        let m = self
            .meta
            .get_mut(pfn.0 as usize)
            .ok_or(RefcountError::OutOfRange)?;
        if m.state != ALLOCATED {
            return Err(RefcountError::NotAllocated);
        }
        Ok(m)
    }

    /// Increment the reference count of an allocated frame; returns the new count.
    pub fn ref_inc(&mut self, pfn: Pfn) -> Result<u16, RefcountError> {
        let m = self.allocated_mut(pfn)?;
        let old = m.refcount;
        m.refcount = old.checked_add(1).ok_or(RefcountError::Overflow)?;
        let new = m.refcount;
        if old == 0 {
            self.referenced += 1;
        }
        Ok(new)
    }

    /// Decrement the reference count; returns the new count (0 means "free
    /// the frame now").
    pub fn ref_dec(&mut self, pfn: Pfn) -> Result<u16, RefcountError> {
        let m = self.allocated_mut(pfn)?;
        m.refcount = m.refcount.checked_sub(1).ok_or(RefcountError::Underflow)?;
        let new = m.refcount;
        if new == 0 {
            self.referenced -= 1;
        }
        Ok(new)
    }

    /// Owner of an allocated frame.
    pub fn owner(&self, pfn: Pfn) -> Option<Owner> {
        let m = self.meta.get(pfn.0 as usize)?;
        (m.state == ALLOCATED).then_some(Owner(m.owner))
    }

    /// Tag an allocated frame with `owner`.
    pub fn set_owner(&mut self, pfn: Pfn, owner: Owner) -> Result<(), RefcountError> {
        self.allocated_mut(pfn)?.owner = owner.0;
        Ok(())
    }

    /// Verify every structural invariant. This is O(frames), for tests and
    /// debugging. The invariants:
    /// - each order's list is well-linked, and its length matches its count;
    /// - every listed block is aligned, in range, and headed by a `FREE_HEAD`
    ///   of its order, and every other frame in it is `FREE`;
    /// - no two free buddies of the same order coexist (blocks are fully
    ///   merged);
    /// - the listed blocks cover exactly the free frames, and their total
    ///   size equals `free_frames()`;
    /// - only allocated frames have a non-zero refcount, and
    ///   `referenced_frames()` is exact.
    pub fn check(&self) -> Result<(), &'static str> {
        let mut listed = 0u64;
        for order in 0..=MAX_ORDER {
            let size = 1u64 << order;
            let mut n = 0u64;
            let mut prev = NIL;
            let mut cur = self.heads.get(usize::from(order)).copied().unwrap_or(NIL);
            while cur != NIL {
                n += 1;
                if n > self.frames {
                    return Err("free list has a cycle");
                }
                let pfn = u64::from(cur);
                let m = self
                    .meta
                    .get(pfn as usize)
                    .ok_or("list entry out of range")?;
                if m.state != FREE_HEAD || m.order != order {
                    return Err("list entry is not a free head of this order");
                }
                if m.prev != prev {
                    return Err("broken prev link");
                }
                if pfn % size != 0 || pfn + size > self.frames {
                    return Err("misaligned or out-of-range block");
                }
                if (pfn + 1..pfn + size).any(|p| self.get(p).state != FREE) {
                    return Err("block interior is not free");
                }
                if order < MAX_ORDER {
                    let b = self.get(pfn ^ size);
                    if b.state == FREE_HEAD && b.order == order {
                        return Err("unmerged buddies");
                    }
                }
                listed += size;
                prev = cur;
                cur = m.next;
            }
            if self.blocks.get(usize::from(order)) != Some(&n) {
                return Err("block count mismatch");
            }
        }
        let mut free = 0u64;
        let mut referenced = 0u64;
        for m in self.meta.iter() {
            if matches!(m.state, FREE | FREE_HEAD) {
                free += 1;
            }
            if m.refcount != 0 {
                if m.state != ALLOCATED {
                    return Err("refcount on a frame that is not allocated");
                }
                referenced += 1;
            }
        }
        if free != self.free || listed != self.free {
            return Err("free frame count mismatch");
        }
        if referenced != self.referenced {
            return Err("referenced count mismatch");
        }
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

    fn table(frames: u64) -> Vec<FrameMeta> {
        vec![FrameMeta::RESERVED; frames as usize]
    }

    fn allocator(meta: &mut [FrameMeta], frames: u64) -> BuddyFrameAllocator<'_> {
        let mut a = BuddyFrameAllocator::new(meta, frames).unwrap();
        a.add_free_range(Pfn(0), frames).unwrap();
        a.check().unwrap();
        a
    }

    #[test]
    fn meta_is_16_bytes() {
        assert_eq!(META_BYTES, 16);
    }

    #[test]
    fn starts_fully_reserved() {
        let mut t = table(100);
        let mut a = BuddyFrameAllocator::new(&mut t, 100).unwrap();
        assert_eq!(a.free_frames(), 0);
        assert_eq!(a.alloc(1, 1), None);
        a.check().unwrap();
    }

    #[test]
    fn table_too_small() {
        let mut t = table(64);
        assert_eq!(
            BuddyFrameAllocator::new(&mut t, 65).unwrap_err(),
            FrameError::TableTooSmall
        );
    }

    #[test]
    fn free_memory_is_maximal_blocks() {
        let mut t = table(100);
        let a = allocator(&mut t, 100);
        // 100 = 64 + 32 + 4.
        assert_eq!(a.free_blocks(6), 1);
        assert_eq!(a.free_blocks(5), 1);
        assert_eq!(a.free_blocks(2), 1);
        assert_eq!(a.free_frames(), 100);
    }

    #[test]
    fn alloc_free_roundtrip_merges_back() {
        let mut t = table(128);
        let mut a = allocator(&mut t, 128);
        let p = a.alloc(3, 1).unwrap();
        assert_eq!(a.free_frames(), 125);
        a.check().unwrap();
        a.free(p, 3).unwrap();
        a.check().unwrap();
        assert_eq!(a.free_frames(), 128);
        assert_eq!(a.free_blocks(7), 1);
    }

    #[test]
    fn non_power_of_two_returns_the_tail() {
        let mut t = table(4);
        let mut a = allocator(&mut t, 4);
        assert_eq!(a.alloc(3, 1), Some(Pfn(0)));
        assert_eq!(a.free_frames(), 1);
        assert_eq!(a.alloc(1, 1), Some(Pfn(3)));
        assert_eq!(a.alloc(1, 1), None);
        a.check().unwrap();
    }

    #[test]
    fn partial_frees_are_allowed() {
        let mut t = table(16);
        let mut a = allocator(&mut t, 16);
        let p = a.alloc(8, 8).unwrap();
        a.free(Pfn(p.0 + 2), 3).unwrap();
        a.check().unwrap();
        a.free(p, 2).unwrap();
        a.free(Pfn(p.0 + 5), 3).unwrap();
        a.check().unwrap();
        assert_eq!(a.free_blocks(4), 1);
    }

    #[test]
    fn double_free_is_rejected_atomically() {
        let mut t = table(64);
        let mut a = allocator(&mut t, 64);
        let p = a.alloc(2, 1).unwrap();
        a.free(Pfn(p.0 + 1), 1).unwrap();
        // Frame p is allocated, frame p+1 is free: the whole free must fail.
        assert_eq!(a.free(p, 2), Err(FrameError::NotAllocated));
        assert_eq!(a.free_frames(), 63);
        a.free(p, 1).unwrap();
        assert_eq!(a.free_frames(), 64);
        a.check().unwrap();
    }

    #[test]
    fn respects_alignment_and_holes() {
        let mut t = table(256);
        let mut a = allocator(&mut t, 256);
        a.reserve_range(Pfn(0), 1).unwrap();
        a.check().unwrap();
        let p = a.alloc(4, 16).unwrap();
        assert_eq!(p.0 % 16, 0);
        assert_ne!(p.0, 0);
    }

    #[test]
    fn reserve_carves_and_add_free_merges() {
        let mut t = table(64);
        let mut a = allocator(&mut t, 64);
        a.reserve_range(Pfn(21), 5).unwrap();
        a.check().unwrap();
        assert_eq!(a.free_frames(), 59);
        // No allocation can overlap the reservation.
        while let Some(p) = a.alloc(1, 1) {
            assert!(!(21..26).contains(&p.0));
        }
        let mut t = table(64);
        let mut a = allocator(&mut t, 64);
        a.reserve_range(Pfn(21), 5).unwrap();
        a.add_free_range(Pfn(0), 64).unwrap();
        a.check().unwrap();
        assert_eq!(a.free_blocks(6), 1);
    }

    #[test]
    fn add_free_range_refuses_allocated_frames() {
        let mut t = table(8);
        let mut a = allocator(&mut t, 8);
        let p = a.alloc(1, 1).unwrap();
        assert_eq!(a.add_free_range(Pfn(0), 8), Err(FrameError::InUse));
        a.free(p, 1).unwrap();
        a.check().unwrap();
    }

    #[test]
    fn out_of_range() {
        let mut t = table(64);
        let mut a = allocator(&mut t, 64);
        assert_eq!(a.free(Pfn(63), 2), Err(FrameError::OutOfRange));
        assert_eq!(
            a.add_free_range(Pfn(u64::MAX), 2),
            Err(FrameError::OutOfRange)
        );
        assert_eq!(a.alloc(65, 1), None);
        assert_eq!(a.alloc(1, 3), None);
        assert_eq!(a.alloc(0, 1), None);
        assert_eq!(a.refcount(Pfn(64)), Err(RefcountError::OutOfRange));
    }

    #[test]
    fn refcounts_live_in_the_metadata() {
        let mut t = table(8);
        let mut a = allocator(&mut t, 8);
        let p = a.alloc(1, 1).unwrap();
        assert_eq!(a.ref_inc(Pfn(p.0 + 1)), Err(RefcountError::NotAllocated));
        assert_eq!(a.ref_inc(p), Ok(1));
        assert_eq!(a.ref_inc(p), Ok(2));
        assert_eq!(a.referenced_frames(), 1);
        // A referenced frame cannot be freed.
        assert_eq!(a.free(p, 1), Err(FrameError::InUse));
        assert_eq!(a.ref_dec(p), Ok(1));
        assert_eq!(a.ref_dec(p), Ok(0));
        assert_eq!(a.ref_dec(p), Err(RefcountError::Underflow));
        assert_eq!(a.referenced_frames(), 0);
        a.check().unwrap();
        a.free(p, 1).unwrap();
        assert_eq!(a.refcount(p), Ok(0));
    }

    #[test]
    fn refcount_overflow_is_reported() {
        let mut t = table(1);
        let mut a = allocator(&mut t, 1);
        let p = a.alloc(1, 1).unwrap();
        for _ in 0..u16::MAX {
            a.ref_inc(p).unwrap();
        }
        assert_eq!(a.ref_inc(p), Err(RefcountError::Overflow));
        assert_eq!(a.refcount(p), Ok(u16::MAX));
    }

    #[test]
    fn owners_are_per_allocation() {
        let mut t = table(4);
        let mut a = allocator(&mut t, 4);
        let p = a.alloc(1, 1).unwrap();
        assert_eq!(a.owner(p), Some(Owner::KERNEL));
        a.set_owner(p, Owner(7)).unwrap();
        assert_eq!(a.owner(p), Some(Owner(7)));
        a.free(p, 1).unwrap();
        assert_eq!(a.owner(p), None);
        let q = a.alloc(1, 1).unwrap();
        assert_eq!(a.owner(q), Some(Owner::KERNEL));
    }

    #[test]
    fn drain_and_refill() {
        const FRAMES: u64 = 777;
        let mut t = table(FRAMES);
        let mut a = allocator(&mut t, FRAMES);
        let mut got = Vec::new();
        while let Some(p) = a.alloc(1, 1) {
            got.push(p);
        }
        assert_eq!(got.len() as u64, FRAMES);
        a.check().unwrap();
        for p in got {
            a.free(p, 1).unwrap();
        }
        a.check().unwrap();
        // 777 = 512 + 256 + 8 + 1.
        assert_eq!(
            (0..=MAX_ORDER).map(|o| a.free_blocks(o)).sum::<u64>(),
            4,
            "fully merged"
        );
    }

    /// Deterministic pseudo-random stress test against a simple model, with
    /// every invariant checked after every operation.
    #[test]
    fn randomized_against_model() {
        const FRAMES: u64 = 1500;
        // Model states: 0 reserved, 1 allocated, 2 free.
        let mut model = vec![0u8; FRAMES as usize];
        let mut refs = vec![0u16; FRAMES as usize];
        let mut t = table(FRAMES);
        let mut a = BuddyFrameAllocator::new(&mut t, FRAMES).unwrap();
        // Usable memory with holes, like a firmware memory map.
        for (s, n) in [(1u64, 300u64), (333, 600), (1000, 499)] {
            a.add_free_range(Pfn(s), n).unwrap();
            for f in s..s + n {
                model[f as usize] = 2;
            }
        }
        a.check().unwrap();
        let mut live: Vec<(Pfn, u64)> = Vec::new();
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..20_000 {
            match next() % 8 {
                0..=3 => {
                    let count = 1 + next() % if next() % 4 == 0 { 70 } else { 6 };
                    let align = 1 << (next() % 5);
                    if let Some(p) = a.alloc(count, align) {
                        assert_eq!(p.0 % align, 0);
                        for f in p.0..p.0 + count {
                            assert_eq!(model[f as usize], 2, "frame {f} not free (step {step})");
                            model[f as usize] = 1;
                        }
                        live.push((p, count));
                    }
                }
                4 | 5 if !live.is_empty() => {
                    let i = (next() % live.len() as u64) as usize;
                    let (p, count) = live[i];
                    // Sometimes free only a sub-range.
                    let (s, n) = if count > 2 && next() % 3 == 0 {
                        let off = 1 + next() % (count - 2);
                        let n = 1 + next() % (count - off - 1);
                        (p.0 + off, n)
                    } else {
                        (p.0, count)
                    };
                    let referenced = (s..s + n).any(|f| refs[f as usize] != 0);
                    let r = a.free(Pfn(s), n);
                    if referenced {
                        assert_eq!(r, Err(FrameError::InUse));
                        continue;
                    }
                    r.unwrap();
                    for f in s..s + n {
                        model[f as usize] = 2;
                    }
                    live.swap_remove(i);
                    if s > p.0 {
                        live.push((p, s - p.0));
                    }
                    if s + n < p.0 + count {
                        live.push((Pfn(s + n), p.0 + count - s - n));
                    }
                }
                6 if !live.is_empty() => {
                    let (p, count) = live[(next() % live.len() as u64) as usize];
                    let f = p.0 + next() % count;
                    if next() % 2 == 0 {
                        assert_eq!(a.ref_inc(Pfn(f)).unwrap(), refs[f as usize] + 1);
                        refs[f as usize] += 1;
                    } else if refs[f as usize] > 0 {
                        assert_eq!(a.ref_dec(Pfn(f)).unwrap(), refs[f as usize] - 1);
                        refs[f as usize] -= 1;
                    } else {
                        assert_eq!(a.ref_dec(Pfn(f)), Err(RefcountError::Underflow));
                    }
                }
                _ => {
                    // A free of a random range that is not entirely allocated fails atomically.
                    let s = next() % FRAMES;
                    let n = 1 + next() % 16;
                    if s + n <= FRAMES && (s..s + n).any(|f| model[f as usize] != 1) {
                        let before = a.free_frames();
                        assert!(a.free(Pfn(s), n).is_err());
                        assert_eq!(a.free_frames(), before);
                    }
                }
            }
            if let Err(e) = a.check() {
                panic!("step {step}: {e}");
            }
            let free = model.iter().filter(|&&s| s == 2).count() as u64;
            assert_eq!(a.free_frames(), free);
            let referenced = refs.iter().filter(|&&r| r != 0).count() as u64;
            assert_eq!(a.referenced_frames(), referenced);
        }
    }
}
