// SPDX-License-Identifier: GPL-2.0-only
//! Intent graphs: operation templates as nodes, weighted first- and
//! second-order successor edges, per-trigger roots, and a bounded binary
//! encoding (DECISIONS OPEN-05).
//!
//! A graph is the learner's exported model for one app. The speculation
//! engine walks it to propose likely next operations, and the per-user
//! trace store persists it with [`IntentGraph::encode`]/[`IntentGraph::decode`].
//!
//! The graph is a Markov graph, so it may contain cycles. Probabilities
//! are not stored. They follow from the integer weights: the probability
//! of an edge is its weight divided by the summed weights of the edges
//! that share its source (or source pair, for second-order edges).
//!
//! # Trust
//!
//! A decoded graph is untrusted input. [`IntentGraph::decode`] checks the
//! magic, version, length and CRC-32, checks every count against
//! [`Limits`] *before* allocating, and then runs [`IntentGraph::validate`].
//! Validation also guarantees that a persisted graph can never make an
//! operation cheaper than its kind allows (ARCHITECTURE §7): a node's
//! class must be at least as conservative as [`OpKind::default_class`].
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

mod codec;
mod crc32;

use alloc::string::String;
use alloc::vec::Vec;

pub use codec::{DecodeError, EncodeError, HEADER_LEN, MAGIC, VERSION};
/// CRC-32 (IEEE), shared with other on-disk formats (the analyzer manifest).
pub use crc32::{crc32, crc32_parts};

/// Kinds of operation the learner observes. The numeric values are part
/// of the persistence format and of the trace fixture format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum OpKind {
    /// Open for reading only.
    Open = 1,
    /// Open with write access, `O_CREAT` or `O_TRUNC`.
    OpenWrite = 2,
    /// Metadata lookup by path (`stat`, `statx`, …).
    Stat = 3,
    /// Permission probe by path (`access`, `faccessat`).
    Access = 4,
    /// Read a symbolic link.
    ReadLink = 5,
    /// Read directory entries.
    ReadDir = 6,
    /// Read file data.
    Read = 7,
    /// Write file data.
    Write = 8,
    /// Execute a program.
    Exec = 9,
    /// Create a directory.
    Mkdir = 10,
    /// Remove a file or directory.
    Remove = 11,
    /// Rename (the template is the old path).
    Rename = 12,
}

impl OpKind {
    /// Every kind, in numeric order.
    pub const ALL: [OpKind; 12] = [
        OpKind::Open,
        OpKind::OpenWrite,
        OpKind::Stat,
        OpKind::Access,
        OpKind::ReadLink,
        OpKind::ReadDir,
        OpKind::Read,
        OpKind::Write,
        OpKind::Exec,
        OpKind::Mkdir,
        OpKind::Remove,
        OpKind::Rename,
    ];

    /// Decodes the numeric value.
    pub fn from_u8(v: u8) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| *k as u8 == v)
    }

    /// The short name used in trace fixtures.
    pub const fn name(self) -> &'static str {
        match self {
            OpKind::Open => "open",
            OpKind::OpenWrite => "openw",
            OpKind::Stat => "stat",
            OpKind::Access => "access",
            OpKind::ReadLink => "readlink",
            OpKind::ReadDir => "readdir",
            OpKind::Read => "read",
            OpKind::Write => "write",
            OpKind::Exec => "exec",
            OpKind::Mkdir => "mkdir",
            OpKind::Remove => "remove",
            OpKind::Rename => "rename",
        }
    }

    /// Parses a name produced by [`OpKind::name`].
    pub fn from_name(s: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|k| k.name() == s)
    }

    /// The cheapest class an observation of this kind may carry without
    /// proof from the analyzer. Anything that mutates or executes is
    /// `EffectfulSkip` (ARCHITECTURE §7: the default is Skip).
    pub const fn default_class(self) -> OpClass {
        match self {
            OpKind::Open
            | OpKind::Stat
            | OpKind::Access
            | OpKind::ReadLink
            | OpKind::ReadDir
            | OpKind::Read => OpClass::ReadOnly,
            OpKind::OpenWrite
            | OpKind::Write
            | OpKind::Exec
            | OpKind::Mkdir
            | OpKind::Remove
            | OpKind::Rename => OpClass::EffectfulSkip,
        }
    }
}

/// Speculative treatment of an operation (ARCHITECTURE §7), ordered from
/// least to most conservative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum OpClass {
    /// Computation only.
    Pure = 0,
    /// Idempotent read of versioned objects.
    ReadOnly = 1,
    /// Non-repeatable value (clock, randomness).
    Volatile = 2,
    /// A write local to the app's own domain, captured in the branch.
    EffectfulBuffer = 3,
    /// Anything else effectful: the branch parks before it.
    EffectfulSkip = 4,
}

impl OpClass {
    /// Decodes the numeric value.
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Pure),
            1 => Some(Self::ReadOnly),
            2 => Some(Self::Volatile),
            3 => Some(Self::EffectfulBuffer),
            4 => Some(Self::EffectfulSkip),
            _ => None,
        }
    }
}

/// What starts an episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Trigger {
    /// The app was started.
    AppStart,
    /// Activity resumed after an idle gap with no explicit trigger.
    IdleResume,
    /// An input event of the given class (keys, clicks, …).
    Input(u16),
}

impl Trigger {
    /// `(kind, code)` as stored in the encoding.
    pub const fn to_parts(self) -> (u8, u16) {
        match self {
            Trigger::AppStart => (0, 0),
            Trigger::IdleResume => (1, 0),
            Trigger::Input(c) => (2, c),
        }
    }

    /// Inverse of [`Trigger::to_parts`]. Unused codes must be zero.
    pub fn from_parts(kind: u8, code: u16) -> Option<Self> {
        match (kind, code) {
            (0, 0) => Some(Trigger::AppStart),
            (1, 0) => Some(Trigger::IdleResume),
            (2, c) => Some(Trigger::Input(c)),
            _ => None,
        }
    }

    /// A dense 32-bit key, ordered like `Trigger`.
    pub const fn key(self) -> u32 {
        let (k, c) = self.to_parts();
        ((k as u32) << 16) | c as u32
    }
}

/// Index of a node in [`IntentGraph::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct NodeId(pub u32);

/// An operation template.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// The kind of operation.
    pub op: OpKind,
    /// Its class; never cheaper than `op.default_class()`.
    pub class: OpClass,
    /// The templated path, for example `/home/<user>/notes/<date>.md`.
    pub path: String,
    /// How often the operation was seen (decayed). Zero is allowed: a
    /// node may be kept only because edges reference it.
    pub weight: u32,
}

/// Trigger → first operation of an episode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Root {
    /// The trigger.
    pub trigger: Trigger,
    /// The first operation after it.
    pub node: NodeId,
    /// Observation weight.
    pub weight: u32,
}

/// First-order successor edge: after `from`, `to` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge {
    /// Source node.
    pub from: NodeId,
    /// Successor node.
    pub to: NodeId,
    /// Observation weight.
    pub weight: u32,
}

/// Second-order successor edge: after `prev` then `cur`, `next` follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Edge2 {
    /// The operation before `cur`.
    pub prev: NodeId,
    /// The current operation.
    pub cur: NodeId,
    /// Successor node.
    pub next: NodeId,
    /// Observation weight.
    pub weight: u32,
}

/// Identity of an app: a hash of its module or binary name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AppId(pub u64);

impl AppId {
    /// FNV-1a over `name`. Stable across builds; used by the learner and
    /// the trace fixtures.
    pub fn from_name(name: &str) -> Self {
        Self(fnv1a64(name.as_bytes()))
    }
}

/// 64-bit FNV-1a.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// One app's intent graph.
///
/// Canonical form (checked by [`IntentGraph::validate`]): `roots` sorted
/// by `(trigger, node)`, `edges` by `(from, to)`, `edges2` by
/// `(prev, cur, next)`, with no duplicate keys and no zero weights.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentGraph {
    /// The app this graph describes.
    pub app: AppId,
    /// Operation templates.
    pub nodes: Vec<Node>,
    /// Episode starts.
    pub roots: Vec<Root>,
    /// First-order edges.
    pub edges: Vec<Edge>,
    /// Second-order edges.
    pub edges2: Vec<Edge2>,
}

/// Size limits applied when decoding (and checked by `validate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Maximum number of nodes.
    pub max_nodes: u32,
    /// Maximum number of roots.
    pub max_roots: u32,
    /// Maximum number of first-order edges.
    pub max_edges: u32,
    /// Maximum number of second-order edges.
    pub max_edges2: u32,
    /// Maximum path length in bytes.
    pub max_path: u16,
    /// Maximum encoded size in bytes, header included.
    pub max_bytes: u32,
}

impl Default for Limits {
    /// Sized for the 8 MiB per-user store (ARCHITECTURE §8).
    fn default() -> Self {
        Self {
            max_nodes: 65_536,
            max_roots: 65_536,
            max_edges: 262_144,
            max_edges2: 262_144,
            max_path: 4096,
            max_bytes: 8 << 20,
        }
    }
}

/// Why a graph is not well formed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphError {
    /// A count exceeds its limit.
    TooLarge,
    /// A path is longer than `Limits::max_path`.
    PathTooLong,
    /// An edge or root names a node that does not exist.
    BadNode,
    /// A node's class is cheaper than its kind allows.
    ClassTooCheap,
    /// Entries are unsorted or duplicated.
    NotCanonical,
    /// An entry has weight zero.
    ZeroWeight,
}

impl IntentGraph {
    /// An empty graph.
    pub const fn new(app: AppId) -> Self {
        Self {
            app,
            nodes: Vec::new(),
            roots: Vec::new(),
            edges: Vec::new(),
            edges2: Vec::new(),
        }
    }

    /// Looks up a node.
    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id.0 as usize)
    }

    /// First-order successors of `from`, as a contiguous sorted slice.
    pub fn successors(&self, from: NodeId) -> &[Edge] {
        let lo = self.edges.partition_point(|e| e.from < from);
        let hi = self.edges.partition_point(|e| e.from <= from);
        self.edges.get(lo..hi).unwrap_or(&[])
    }

    /// Second-order successors of `(prev, cur)`.
    pub fn successors2(&self, prev: NodeId, cur: NodeId) -> &[Edge2] {
        let lo = self
            .edges2
            .partition_point(|e| (e.prev, e.cur) < (prev, cur));
        let hi = self
            .edges2
            .partition_point(|e| (e.prev, e.cur) <= (prev, cur));
        self.edges2.get(lo..hi).unwrap_or(&[])
    }

    /// Roots of `trigger`.
    pub fn roots_of(&self, trigger: Trigger) -> &[Root] {
        let lo = self.roots.partition_point(|r| r.trigger < trigger);
        let hi = self.roots.partition_point(|r| r.trigger <= trigger);
        self.roots.get(lo..hi).unwrap_or(&[])
    }

    /// Checks the canonical form and `limits`.
    pub fn validate(&self, limits: &Limits) -> Result<(), GraphError> {
        let n = self.nodes.len();
        if n > limits.max_nodes as usize
            || self.roots.len() > limits.max_roots as usize
            || self.edges.len() > limits.max_edges as usize
            || self.edges2.len() > limits.max_edges2 as usize
        {
            return Err(GraphError::TooLarge);
        }
        for node in &self.nodes {
            if node.path.len() > usize::from(limits.max_path) {
                return Err(GraphError::PathTooLong);
            }
            if node.class < node.op.default_class() {
                return Err(GraphError::ClassTooCheap);
            }
        }
        let ok = |id: NodeId| (id.0 as usize) < n;
        check_sorted(
            &self.roots,
            |r| (r.trigger, r.node),
            |r| ok(r.node),
            |r| r.weight,
        )?;
        check_sorted(
            &self.edges,
            |e| (e.from, e.to),
            |e| ok(e.from) && ok(e.to),
            |e| e.weight,
        )?;
        check_sorted(
            &self.edges2,
            |e| (e.prev, e.cur, e.next),
            |e| ok(e.prev) && ok(e.cur) && ok(e.next),
            |e| e.weight,
        )?;
        Ok(())
    }

    /// Sorts every table into canonical order. Duplicate keys are not
    /// merged; `validate` still rejects them.
    pub fn canonicalize(&mut self) {
        self.roots.sort_unstable_by_key(|r| (r.trigger, r.node));
        self.edges.sort_unstable_by_key(|e| (e.from, e.to));
        self.edges2
            .sort_unstable_by_key(|e| (e.prev, e.cur, e.next));
    }
}

fn check_sorted<T, K: Ord>(
    items: &[T],
    key: impl Fn(&T) -> K,
    ids_ok: impl Fn(&T) -> bool,
    weight: impl Fn(&T) -> u32,
) -> Result<(), GraphError> {
    let mut prev: Option<K> = None;
    for item in items {
        if !ids_ok(item) {
            return Err(GraphError::BadNode);
        }
        if weight(item) == 0 {
            return Err(GraphError::ZeroWeight);
        }
        let k = key(item);
        if prev.as_ref().is_some_and(|p| *p >= k) {
            return Err(GraphError::NotCanonical);
        }
        prev = Some(k);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
