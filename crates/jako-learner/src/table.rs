// SPDX-License-Identifier: GPL-2.0-only
//! Bounded successor tables: a sorted `Vec` of rows, each holding at most
//! [`MAX_SUCC`] successors inline (no per-row allocation).
//!
//! When a row is full, a new successor replaces the lightest one and
//! inherits its weight (the Space-Saving heavy-hitter rule, Metwally et
//! al., ICDT 2005), so frequent successors survive while the row stays
//! bounded.

use alloc::vec::Vec;

use crate::{Oom, grow_for};

/// Successor slots per row.
pub const MAX_SUCC: usize = 8;

/// One successor and its weight.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Succ {
    /// Successor node index.
    pub node: u32,
    /// Weight.
    pub w: u32,
}

/// One context and its successors.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    /// Context key.
    pub key: u64,
    len: u8,
    s: [Succ; MAX_SUCC],
}

impl Row {
    fn new(key: u64) -> Self {
        Self {
            key,
            len: 0,
            s: [Succ::default(); MAX_SUCC],
        }
    }

    /// The live successors.
    pub fn succ(&self) -> &[Succ] {
        self.s.get(..usize::from(self.len)).unwrap_or(&[])
    }

    fn succ_mut(&mut self) -> &mut [Succ] {
        self.s.get_mut(..usize::from(self.len)).unwrap_or(&mut [])
    }

    /// Sum of the successor weights.
    pub fn total(&self) -> u32 {
        self.succ().iter().fold(0u32, |a, s| a.saturating_add(s.w))
    }

    /// Adds `inc` to `node`, using at most `slots` slots.
    fn add(&mut self, node: u32, inc: u32, slots: usize) {
        if let Some(s) = self.succ_mut().iter_mut().find(|s| s.node == node) {
            s.w = s.w.saturating_add(inc);
            return;
        }
        let len = usize::from(self.len);
        if len < slots.min(MAX_SUCC) {
            if let Some(s) = self.s.get_mut(len) {
                *s = Succ { node, w: inc };
                self.len += 1;
            }
            return;
        }
        // Full: replace the lightest (lowest node id on ties, for determinism).
        if let Some(min) = self.succ_mut().iter_mut().min_by_key(|s| (s.w, s.node)) {
            *min = Succ {
                node,
                w: min.w.saturating_add(inc),
            };
        }
    }

    /// Multiplies every weight by `num/den` and drops zeros.
    fn decay(&mut self, num: u32, den: u32) {
        let mut out = 0usize;
        for i in 0..usize::from(self.len) {
            let Some(mut s) = self.s.get(i).copied() else {
                break;
            };
            s.w = (u64::from(s.w) * u64::from(num) / u64::from(den.max(1))) as u32;
            if s.w > 0 {
                if let Some(slot) = self.s.get_mut(out) {
                    *slot = s;
                }
                out += 1;
            }
        }
        self.len = out as u8;
    }

    /// Rewrites node indices through `map`; entries mapping to `None` go.
    fn remap(&mut self, map: impl Fn(u32) -> Option<u32>) {
        let mut out = 0usize;
        for i in 0..usize::from(self.len) {
            let Some(s) = self.s.get(i).copied() else {
                break;
            };
            if let Some(node) = map(s.node) {
                if let Some(slot) = self.s.get_mut(out) {
                    *slot = Succ { node, w: s.w };
                }
                out += 1;
            }
        }
        self.len = out as u8;
    }

    /// Successors ordered by weight (descending), then node (ascending).
    pub fn ranked(&self) -> [Succ; MAX_SUCC] {
        let mut r = self.s;
        let live = r.get_mut(..usize::from(self.len)).unwrap_or(&mut []);
        live.sort_unstable_by(|a, b| b.w.cmp(&a.w).then(a.node.cmp(&b.node)));
        r
    }
}

/// A sorted table of rows.
#[derive(Debug, Default)]
pub struct Table {
    rows: Vec<Row>,
}

impl Table {
    /// Heap bytes held.
    pub fn heap_bytes(&self) -> usize {
        self.rows.capacity() * core::mem::size_of::<Row>()
    }

    /// Number of rows.
    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// Whether there are no rows.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    /// All rows, sorted by key.
    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    /// The row for `key`.
    pub fn get(&self, key: u64) -> Option<&Row> {
        self.rows
            .binary_search_by_key(&key, |r| r.key)
            .ok()
            .and_then(|i| self.rows.get(i))
    }

    /// Adds `inc` to successor `node` of context `key`.
    pub fn add(&mut self, key: u64, node: u32, inc: u32, slots: usize) -> Result<(), Oom> {
        let i = match self.rows.binary_search_by_key(&key, |r| r.key) {
            Ok(i) => i,
            Err(i) => {
                grow_for(&mut self.rows, 1)?;
                self.rows.insert(i, Row::new(key));
                i
            }
        };
        if let Some(row) = self.rows.get_mut(i) {
            row.add(node, inc, slots);
        }
        Ok(())
    }

    /// Sets a successor's weight outright (used when importing a graph).
    pub fn set(&mut self, key: u64, node: u32, w: u32, slots: usize) -> Result<(), Oom> {
        self.add(key, node, w, slots)
    }

    /// Decays every row and drops empty ones.
    pub fn decay(&mut self, num: u32, den: u32) {
        for r in &mut self.rows {
            r.decay(num, den);
        }
        self.rows.retain(|r| r.len > 0);
    }

    /// Rewrites node indices in keys (via `key_map`) and successors.
    /// Rows whose key maps to `None` are dropped. The table is re-sorted.
    pub fn remap(
        &mut self,
        key_map: impl Fn(u64) -> Option<u64>,
        node_map: impl Fn(u32) -> Option<u32> + Copy,
    ) {
        self.rows.retain_mut(|r| match key_map(r.key) {
            Some(k) => {
                r.key = k;
                r.remap(node_map);
                r.len > 0
            }
            None => false,
        });
        self.rows.sort_unstable_by_key(|r| r.key);
    }

    /// Releases spare capacity.
    pub fn shrink(&mut self) {
        self.rows.shrink_to_fit();
    }

    /// Drops everything.
    pub fn clear(&mut self) {
        self.rows = Vec::new();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn space_saving_keeps_heavy_hitters() {
        let mut t = Table::default();
        // Space-Saving keeps any item seen more than N/k times (N = 150,
        // k = 4 slots, so above 37.5); node 7 is seen 50 times.
        for _ in 0..50 {
            t.add(1, 7, 16, 4).unwrap();
        }
        for n in 100..200 {
            t.add(1, n, 16, 4).unwrap();
        }
        let r = t.get(1).unwrap();
        assert_eq!(r.succ().len(), 4);
        assert_eq!(r.ranked()[0].node, 7);
    }

    #[test]
    fn decay_drops_zeros_and_rows() {
        let mut t = Table::default();
        t.add(3, 1, 1, 8).unwrap();
        t.add(3, 2, 100, 8).unwrap();
        t.add(5, 1, 1, 8).unwrap();
        t.decay(7, 8);
        assert_eq!(t.len(), 1);
        assert_eq!(t.get(3).unwrap().succ(), &[Succ { node: 2, w: 87 }]);
    }

    #[test]
    fn remap_resorts() {
        let mut t = Table::default();
        t.add(1, 1, 1, 8).unwrap();
        t.add(2, 2, 1, 8).unwrap();
        t.add(3, 3, 1, 8).unwrap();
        t.remap(
            |k| (k != 2).then_some(10 - k),
            |n| (n != 3).then_some(n + 1),
        );
        let keys: Vec<u64> = t.rows().iter().map(|r| r.key).collect();
        assert_eq!(keys, [9]); // key 3 → 7 lost its only successor
        assert_eq!(t.get(9).unwrap().succ()[0].node, 2);
    }
}
