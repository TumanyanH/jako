// SPDX-License-Identifier: GPL-2.0-only
//! Versioned, length-prefixed, checksummed binary encoding (OPEN-05).
//!
//! All integers are little-endian.
//!
//! ```text
//! header (16 bytes)
//!   magic        4   b"JKIG"
//!   version      2   VERSION
//!   flags        2   0 (reserved)
//!   payload_len  4   bytes after the header
//!   crc32        4   CRC-32 of the payload
//! payload
//!   app          8
//!   n_nodes, n_roots, n_edges, n_edges2   4 each
//!   nodes        op:1 class:1 path_len:2 weight:4 path:path_len (UTF-8)
//!   roots        kind:1 0:1 code:2 node:4 weight:4
//!   edges        from:4 to:4 weight:4
//!   edges2       prev:4 cur:4 next:4 weight:4
//! ```
//!
//! Decoding allocates only after the counts have been checked against
//! [`Limits`] and against the bytes actually present, so a hostile input
//! cannot make the decoder reserve more than `Limits::max_bytes` worth of
//! entries.

use alloc::string::String;
use alloc::vec::Vec;

use crate::{
    AppId, Edge, Edge2, GraphError, IntentGraph, Limits, Node, NodeId, OpClass, OpKind, Root,
    Trigger, crc32,
};

/// File magic.
pub const MAGIC: [u8; 4] = *b"JKIG";
/// Format version written by this crate.
pub const VERSION: u16 = 1;
/// Header size in bytes.
pub const HEADER_LEN: usize = 16;

const COUNTS_LEN: usize = 8 + 4 * 4;
const NODE_MIN: usize = 8;
const ROOT_LEN: usize = 12;
const EDGE_LEN: usize = 12;
const EDGE2_LEN: usize = 16;

/// Why a graph could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// The graph is not valid under the given limits.
    Invalid(GraphError),
    /// The encoding would exceed `Limits::max_bytes`.
    TooLarge,
    /// The output buffer could not grow.
    OutOfMemory,
}

/// Why bytes could not be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Shorter than its header or than a declared table.
    Truncated,
    /// Longer than `Limits::max_bytes`, or a count over its limit.
    TooLarge,
    /// Wrong magic.
    BadMagic,
    /// Unknown version.
    BadVersion(u16),
    /// Reserved flags or padding are not zero.
    Reserved,
    /// `payload_len` disagrees with the input length.
    BadLength,
    /// The CRC-32 does not match.
    BadChecksum,
    /// Unknown op kind, class or trigger.
    BadEnum,
    /// A path is not UTF-8.
    BadUtf8,
    /// Bytes remain after the last table.
    TrailingBytes,
    /// The decoded graph is not well formed.
    Invalid(GraphError),
    /// An allocation failed.
    OutOfMemory,
}

impl IntentGraph {
    /// The exact encoded size, or `None` if it overflows.
    pub fn encoded_len(&self) -> Option<usize> {
        let mut len = HEADER_LEN.checked_add(COUNTS_LEN)?;
        for node in &self.nodes {
            len = len.checked_add(NODE_MIN)?.checked_add(node.path.len())?;
        }
        len = len.checked_add(self.roots.len().checked_mul(ROOT_LEN)?)?;
        len = len.checked_add(self.edges.len().checked_mul(EDGE_LEN)?)?;
        len.checked_add(self.edges2.len().checked_mul(EDGE2_LEN)?)
    }

    /// Validates the graph against `limits` and appends its encoding to `out`.
    pub fn encode(&self, limits: &Limits, out: &mut Vec<u8>) -> Result<(), EncodeError> {
        self.validate(limits).map_err(EncodeError::Invalid)?;
        let total = self.encoded_len().ok_or(EncodeError::TooLarge)?;
        if total > limits.max_bytes as usize {
            return Err(EncodeError::TooLarge);
        }
        let payload_len = u32::try_from(total - HEADER_LEN).map_err(|_| EncodeError::TooLarge)?;
        out.try_reserve(total)
            .map_err(|_| EncodeError::OutOfMemory)?;

        let start = out.len();
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&payload_len.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // CRC, patched below
        let payload_start = out.len();

        out.extend_from_slice(&self.app.0.to_le_bytes());
        // `validate` bounded every count by a u32 limit.
        for n in [
            self.nodes.len(),
            self.roots.len(),
            self.edges.len(),
            self.edges2.len(),
        ] {
            out.extend_from_slice(&(n as u32).to_le_bytes());
        }
        for node in &self.nodes {
            out.push(node.op as u8);
            out.push(node.class as u8);
            // `validate` bounded the length by `max_path: u16`.
            out.extend_from_slice(&(node.path.len() as u16).to_le_bytes());
            out.extend_from_slice(&node.weight.to_le_bytes());
            out.extend_from_slice(node.path.as_bytes());
        }
        for r in &self.roots {
            let (kind, code) = r.trigger.to_parts();
            out.push(kind);
            out.push(0);
            out.extend_from_slice(&code.to_le_bytes());
            out.extend_from_slice(&r.node.0.to_le_bytes());
            out.extend_from_slice(&r.weight.to_le_bytes());
        }
        for e in &self.edges {
            for v in [e.from.0, e.to.0, e.weight] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        for e in &self.edges2 {
            for v in [e.prev.0, e.cur.0, e.next.0, e.weight] {
                out.extend_from_slice(&v.to_le_bytes());
            }
        }

        let crc = crc32(out.get(payload_start..).unwrap_or(&[]));
        if let Some(slot) = out.get_mut(start + 12..start + 16) {
            slot.copy_from_slice(&crc.to_le_bytes());
        }
        debug_assert_eq!(out.len() - start, total);
        Ok(())
    }

    /// Decodes and validates a graph.
    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<Self, DecodeError> {
        if bytes.len() > limits.max_bytes as usize {
            return Err(DecodeError::TooLarge);
        }
        let mut r = Reader { bytes, pos: 0 };
        if r.take(4)? != MAGIC {
            return Err(DecodeError::BadMagic);
        }
        let version = r.u16()?;
        if version != VERSION {
            return Err(DecodeError::BadVersion(version));
        }
        if r.u16()? != 0 {
            return Err(DecodeError::Reserved);
        }
        let payload_len = r.u32()? as usize;
        let crc = r.u32()?;
        if payload_len != bytes.len() - HEADER_LEN {
            return Err(DecodeError::BadLength);
        }
        if crc32(bytes.get(HEADER_LEN..).unwrap_or(&[])) != crc {
            return Err(DecodeError::BadChecksum);
        }

        let app = AppId(r.u64()?);
        let n_nodes = r.u32()?;
        let n_roots = r.u32()?;
        let n_edges = r.u32()?;
        let n_edges2 = r.u32()?;
        if n_nodes > limits.max_nodes
            || n_roots > limits.max_roots
            || n_edges > limits.max_edges
            || n_edges2 > limits.max_edges2
        {
            return Err(DecodeError::TooLarge);
        }
        // Every table must fit in what is left before anything is reserved.
        let need = [
            (n_nodes, NODE_MIN),
            (n_roots, ROOT_LEN),
            (n_edges, EDGE_LEN),
            (n_edges2, EDGE2_LEN),
        ]
        .iter()
        .try_fold(0usize, |acc, (n, size)| {
            (*n as usize).checked_mul(*size)?.checked_add(acc)
        })
        .ok_or(DecodeError::TooLarge)?;
        if need > r.remaining() {
            return Err(DecodeError::Truncated);
        }

        let mut g = IntentGraph::new(app);
        reserve(&mut g.nodes, n_nodes)?;
        reserve(&mut g.roots, n_roots)?;
        reserve(&mut g.edges, n_edges)?;
        reserve(&mut g.edges2, n_edges2)?;

        for _ in 0..n_nodes {
            let op = OpKind::from_u8(r.u8()?).ok_or(DecodeError::BadEnum)?;
            let class = OpClass::from_u8(r.u8()?).ok_or(DecodeError::BadEnum)?;
            let len = r.u16()?;
            let weight = r.u32()?;
            if len > limits.max_path {
                return Err(DecodeError::Invalid(GraphError::PathTooLong));
            }
            let raw = r.take(usize::from(len))?;
            let s = core::str::from_utf8(raw).map_err(|_| DecodeError::BadUtf8)?;
            let mut path = String::new();
            path.try_reserve_exact(s.len())
                .map_err(|_| DecodeError::OutOfMemory)?;
            path.push_str(s);
            g.nodes.push(Node {
                op,
                class,
                path,
                weight,
            });
        }
        for _ in 0..n_roots {
            let kind = r.u8()?;
            if r.u8()? != 0 {
                return Err(DecodeError::Reserved);
            }
            let code = r.u16()?;
            let trigger = Trigger::from_parts(kind, code).ok_or(DecodeError::BadEnum)?;
            let node = NodeId(r.u32()?);
            let weight = r.u32()?;
            g.roots.push(Root {
                trigger,
                node,
                weight,
            });
        }
        for _ in 0..n_edges {
            let from = NodeId(r.u32()?);
            let to = NodeId(r.u32()?);
            let weight = r.u32()?;
            g.edges.push(Edge { from, to, weight });
        }
        for _ in 0..n_edges2 {
            let prev = NodeId(r.u32()?);
            let cur = NodeId(r.u32()?);
            let next = NodeId(r.u32()?);
            let weight = r.u32()?;
            g.edges2.push(Edge2 {
                prev,
                cur,
                next,
                weight,
            });
        }
        if r.remaining() != 0 {
            return Err(DecodeError::TrailingBytes);
        }
        g.validate(limits).map_err(DecodeError::Invalid)?;
        Ok(g)
    }
}

fn reserve<T>(v: &mut Vec<T>, n: u32) -> Result<(), DecodeError> {
    v.try_reserve_exact(n as usize)
        .map_err(|_| DecodeError::OutOfMemory)
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        let s = self
            .bytes
            .get(self.pos..end)
            .ok_or(DecodeError::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.array()?))
    }
}
