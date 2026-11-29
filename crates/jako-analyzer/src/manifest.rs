// SPDX-License-Identifier: GPL-2.0-only
//! The intent manifest: what the analyzer proved about one module, keyed by
//! the module's SHA-256 (ADR-0019).
//!
//! # Binary format (version 1, little-endian)
//!
//! ```text
//! header (16 bytes): "JKMF" | u16 version | u16 flags (bit 0: complete)
//!                    | u32 payload length
//!                    | u32 CRC-32 of the header's first 12 bytes and the payload
//! payload: [u8; 32] module SHA-256 | u64 module length
//!          | u32 functions total | u32 functions analyzed
//!          | u32 imports, each: u8 class | u16 len, module | u16 len, name
//!          | u32 sites, each: u32 function | u32 offset
//!              | u8 kind: 0 = import (u32 index), 1 = indirect (u16 n, n × u32)
//!              | u8 class | u8 flags (bit 0: analyzed) | u8 contexts, each:
//!                  u32 root (u32::MAX: unresolved)
//!                  | u8 path: 0 none | 1 bytes (u16 len, bytes)
//!                           | 2 mem (u8 exact, slice ptr, slice len)
//! slice: u8 flags (bit 0: exact) | u8 tokens, each: u8 tag
//!        0 const (u64) | 1 param (u32) | 2 global (u32)
//!        | 3 load (u8 width, u8 flags: bit 0 signed, bit 1 wide, u64 offset) | 4 op (u8)
//! ```
//!
//! # What decoding checks
//!
//! The kernel trusts a decoded manifest only as far as these checks go:
//! - every count is checked against the bytes left before anything is
//!   allocated;
//! - every slice is well-formed;
//! - every import's class equals the class the WASI table gives its name,
//!   so the analyzer's table is the authority, not the manifest;
//! - every site's class is at least its targets' floor;
//! - sites are sorted by offset;
//! - targets are valid import indices;
//! - nothing trails the payload.

use alloc::string::String;
use alloc::vec::Vec;
use jako_intent_graph::{OpClass, crc32_parts};

use crate::slice::{MAX_TOKS, Op, Slice, Tok};
use crate::wasi;

/// File magic.
pub const MAGIC: [u8; 4] = *b"JKMF";
/// Format version.
pub const VERSION: u16 = 1;
/// Header length.
pub const HEADER_LEN: usize = 16;
/// Most function imports.
pub const MAX_IMPORTS: usize = 1 << 12;
/// Most sites.
pub const MAX_SITES: usize = 1 << 16;
/// Most contexts per site.
pub const MAX_CONTEXTS: usize = 64;
/// Longest import module or field name.
pub const MAX_NAME: usize = 1 << 10;
/// Longest literal path.
pub const MAX_PATH: usize = 4096;

/// A function import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// Module name.
    pub module: String,
    /// Field name.
    pub name: String,
    /// Class with unknown arguments (from the WASI table).
    pub class: OpClass,
}

/// What a site calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A direct call of this import.
    Import(u32),
    /// An indirect call that may reach these imports.
    Indirect(Vec<u32>),
}

/// How to compute a site's path argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Path {
    /// Known bytes.
    Bytes(Vec<u8>),
    /// `len` bytes of memory at `ptr`, evaluated in the root's entry state.
    Mem {
        /// Address slice.
        ptr: Slice,
        /// Length slice.
        len: Slice,
        /// Nothing writes memory between the root's entry and the call, so
        /// the bytes at entry are the bytes passed. If false, the path is a
        /// hint to check against the real call.
        exact: bool,
    },
}

/// One calling context of a site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// The function whose entry state the slices refer to; `None` if
    /// resolution was cut off.
    pub root: Option<u32>,
    /// The path argument, if the import takes one and it was resolved.
    pub path: Option<Path>,
}

/// A syscall site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// Containing function (absolute index).
    pub func: u32,
    /// Byte offset of the call instruction in the module.
    pub offset: u32,
    /// What it calls.
    pub target: Target,
    /// Speculative treatment.
    pub class: OpClass,
    /// Arguments were analyzed. If false, `class` is the unknown-arguments
    /// class and there are no contexts.
    pub analyzed: bool,
    /// Calling contexts.
    pub contexts: Vec<Context>,
}

/// The manifest of one module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// SHA-256 of the module bytes.
    pub module_hash: [u8; 32],
    /// Module length in bytes.
    pub module_len: u64,
    /// The analysis finished. A partial manifest lists only the sites found
    /// so far, and every site it does not list is `EffectfulSkip`.
    pub complete: bool,
    /// Defined functions in the module.
    pub funcs_total: u32,
    /// Defined functions analyzed.
    pub funcs_done: u32,
    /// Function imports, in index order.
    pub imports: Vec<Import>,
    /// Sites, sorted by offset.
    pub sites: Vec<Site>,
}

/// Why a manifest could not be encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    /// A count or length exceeds the format's limits.
    TooLarge,
    /// Allocation failed.
    Oom,
}

/// Why a manifest was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// Bad magic.
    Magic,
    /// Unknown version.
    Version,
    /// Payload length disagrees with the input.
    Length,
    /// CRC mismatch.
    Checksum,
    /// The payload ended early.
    Truncated,
    /// Bytes after the payload's end.
    Trailing,
    /// A limit was exceeded.
    TooLarge,
    /// A field is invalid (class, slice, order, index, UTF-8).
    Invalid,
    /// The manifest belongs to a different module.
    WrongModule,
    /// Allocation failed.
    Oom,
}

impl Manifest {
    /// True if this manifest describes exactly `module`.
    pub fn matches(&self, module: &[u8]) -> bool {
        self.module_len == module.len() as u64 && self.module_hash == crate::sha256(module)
    }

    /// Encodes the manifest.
    pub fn encode(&self) -> Result<Vec<u8>, EncodeError> {
        let mut w = W(Vec::new());
        w.bytes(&[0; HEADER_LEN])?;
        w.bytes(&self.module_hash)?;
        w.u64(self.module_len)?;
        w.u32(self.funcs_total)?;
        w.u32(self.funcs_done)?;
        w.count(self.imports.len(), MAX_IMPORTS)?;
        for i in &self.imports {
            w.u8(i.class as u8)?;
            w.str(&i.module)?;
            w.str(&i.name)?;
        }
        w.count(self.sites.len(), MAX_SITES)?;
        for s in &self.sites {
            w.u32(s.func)?;
            w.u32(s.offset)?;
            match &s.target {
                Target::Import(i) => {
                    w.u8(0)?;
                    w.u32(*i)?;
                }
                Target::Indirect(c) => {
                    w.u8(1)?;
                    if c.len() > MAX_IMPORTS {
                        return Err(EncodeError::TooLarge);
                    }
                    w.u16(c.len() as u16)?;
                    for &i in c {
                        w.u32(i)?;
                    }
                }
            }
            w.u8(s.class as u8)?;
            w.u8(u8::from(s.analyzed))?;
            if s.contexts.len() > MAX_CONTEXTS {
                return Err(EncodeError::TooLarge);
            }
            w.u8(s.contexts.len() as u8)?;
            for c in &s.contexts {
                w.u32(c.root.unwrap_or(u32::MAX))?;
                match &c.path {
                    None => w.u8(0)?,
                    Some(Path::Bytes(b)) => {
                        w.u8(1)?;
                        if b.len() > MAX_PATH {
                            return Err(EncodeError::TooLarge);
                        }
                        w.u16(b.len() as u16)?;
                        w.bytes(b)?;
                    }
                    Some(Path::Mem { ptr, len, exact }) => {
                        w.u8(2)?;
                        w.u8(u8::from(*exact))?;
                        w.slice(ptr)?;
                        w.slice(len)?;
                    }
                }
            }
        }
        let mut out = w.0;
        let payload_len = out.len() - HEADER_LEN;
        let payload_len32 = u32::try_from(payload_len).map_err(|_| EncodeError::TooLarge)?;
        let flags: u16 = u16::from(self.complete);
        let mut head = [0u8; 12];
        let fields: [&[u8]; 4] = [
            &MAGIC,
            &VERSION.to_le_bytes(),
            &flags.to_le_bytes(),
            &payload_len32.to_le_bytes(),
        ];
        let mut at = 0;
        for f in fields {
            if let Some(dst) = head.get_mut(at..at + f.len()) {
                dst.copy_from_slice(f);
            }
            at += f.len();
        }
        let crc = crc32_parts(&[&head, out.get(HEADER_LEN..).unwrap_or(&[])]);
        let mut header = [0u8; HEADER_LEN];
        let fields: [&[u8]; 2] = [&head, &crc.to_le_bytes()];
        let mut at = 0;
        for f in fields {
            if let Some(dst) = header.get_mut(at..at + f.len()) {
                dst.copy_from_slice(f);
            }
            at += f.len();
        }
        if let Some(dst) = out.get_mut(..HEADER_LEN) {
            dst.copy_from_slice(&header);
        }
        Ok(out)
    }

    /// Decodes and validates a manifest for `module`.
    pub fn decode_for(bytes: &[u8], module: &[u8]) -> Result<Self, DecodeError> {
        let m = Self::decode(bytes)?;
        if !m.matches(module) {
            return Err(DecodeError::WrongModule);
        }
        Ok(m)
    }

    /// Decodes and validates a manifest (without checking which module it
    /// is for; see [`Self::decode_for`]).
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let header = bytes.get(..HEADER_LEN).ok_or(DecodeError::Truncated)?;
        let mut h = R(header);
        if h.take(4)? != MAGIC {
            return Err(DecodeError::Magic);
        }
        if h.u16()? != VERSION {
            return Err(DecodeError::Version);
        }
        let flags = h.u16()?;
        if flags & !1 != 0 {
            return Err(DecodeError::Invalid);
        }
        let len = h.u32()? as usize;
        let crc = h.u32()?;
        let payload = bytes.get(HEADER_LEN..).ok_or(DecodeError::Truncated)?;
        if payload.len() != len {
            return Err(DecodeError::Length);
        }
        let head = header.get(..12).ok_or(DecodeError::Truncated)?;
        if crc32_parts(&[head, payload]) != crc {
            return Err(DecodeError::Checksum);
        }
        let mut r = R(payload);
        let mut module_hash = [0u8; 32];
        module_hash.copy_from_slice(r.take(32)?);
        let module_len = r.u64()?;
        let funcs_total = r.u32()?;
        let funcs_done = r.u32()?;
        let complete = flags & 1 == 1;
        if funcs_done > funcs_total || (complete && funcs_done != funcs_total) {
            return Err(DecodeError::Invalid);
        }
        let n = r.count(MAX_IMPORTS, 5)?;
        let mut imports = Vec::new();
        imports.try_reserve(n).map_err(|_| DecodeError::Oom)?;
        let mut floors = Vec::new();
        floors.try_reserve(n).map_err(|_| DecodeError::Oom)?;
        for _ in 0..n {
            let class = OpClass::from_u8(r.u8()?).ok_or(DecodeError::Invalid)?;
            let module = r.str()?;
            let name = r.str()?;
            let spec = wasi::lookup(&module, &name);
            if class != wasi::base_class(spec) {
                return Err(DecodeError::Invalid);
            }
            floors.push(wasi::floor_class(spec));
            imports.push(Import {
                module,
                name,
                class,
            });
        }
        let n = r.count(MAX_SITES, 14)?;
        let mut sites = Vec::new();
        sites.try_reserve(n).map_err(|_| DecodeError::Oom)?;
        let mut last: Option<u32> = None;
        for _ in 0..n {
            let func = r.u32()?;
            let offset = r.u32()?;
            if last.is_some_and(|l| offset <= l) {
                return Err(DecodeError::Invalid);
            }
            last = Some(offset);
            let floor_of = |i: u32| floors.get(i as usize).copied().ok_or(DecodeError::Invalid);
            let (target, floor) = match r.u8()? {
                0 => {
                    let i = r.u32()?;
                    (Target::Import(i), floor_of(i)?)
                }
                1 => {
                    let k = usize::from(r.u16()?);
                    if k == 0 || k > MAX_IMPORTS || k.saturating_mul(4) > r.0.len() {
                        return Err(DecodeError::TooLarge);
                    }
                    let mut c = Vec::new();
                    c.try_reserve(k).map_err(|_| DecodeError::Oom)?;
                    let mut floor = OpClass::Pure;
                    for _ in 0..k {
                        let i = r.u32()?;
                        if c.last().is_some_and(|&l| i <= l) {
                            return Err(DecodeError::Invalid);
                        }
                        floor = floor.max(floor_of(i)?);
                        c.push(i);
                    }
                    (Target::Indirect(c), floor)
                }
                _ => return Err(DecodeError::Invalid),
            };
            let class = OpClass::from_u8(r.u8()?).ok_or(DecodeError::Invalid)?;
            if class < floor {
                return Err(DecodeError::Invalid);
            }
            let analyzed = match r.u8()? {
                0 => false,
                1 => true,
                _ => return Err(DecodeError::Invalid),
            };
            let k = usize::from(r.u8()?);
            if k > MAX_CONTEXTS || k.saturating_mul(5) > r.0.len() {
                return Err(DecodeError::TooLarge);
            }
            let mut contexts = Vec::new();
            contexts.try_reserve(k).map_err(|_| DecodeError::Oom)?;
            for _ in 0..k {
                let root = match r.u32()? {
                    u32::MAX => None,
                    f => Some(f),
                };
                let path = match r.u8()? {
                    0 => None,
                    1 => {
                        let len = usize::from(r.u16()?);
                        if len > MAX_PATH {
                            return Err(DecodeError::TooLarge);
                        }
                        let mut b = Vec::new();
                        b.try_reserve(len).map_err(|_| DecodeError::Oom)?;
                        b.extend_from_slice(r.take(len)?);
                        Some(Path::Bytes(b))
                    }
                    2 => {
                        let exact = match r.u8()? {
                            0 => false,
                            1 => true,
                            _ => return Err(DecodeError::Invalid),
                        };
                        let ptr = r.slice()?;
                        let len = r.slice()?;
                        Some(Path::Mem { ptr, len, exact })
                    }
                    _ => return Err(DecodeError::Invalid),
                };
                contexts.push(Context { root, path });
            }
            sites.push(Site {
                func,
                offset,
                target,
                class,
                analyzed,
                contexts,
            });
        }
        if !r.0.is_empty() {
            return Err(DecodeError::Trailing);
        }
        Ok(Self {
            module_hash,
            module_len,
            complete,
            funcs_total,
            funcs_done,
            imports,
            sites,
        })
    }
}

struct W(Vec<u8>);

impl W {
    fn bytes(&mut self, b: &[u8]) -> Result<(), EncodeError> {
        self.0.try_reserve(b.len()).map_err(|_| EncodeError::Oom)?;
        self.0.extend_from_slice(b);
        Ok(())
    }
    fn u8(&mut self, v: u8) -> Result<(), EncodeError> {
        self.bytes(&[v])
    }
    fn u16(&mut self, v: u16) -> Result<(), EncodeError> {
        self.bytes(&v.to_le_bytes())
    }
    fn u32(&mut self, v: u32) -> Result<(), EncodeError> {
        self.bytes(&v.to_le_bytes())
    }
    fn u64(&mut self, v: u64) -> Result<(), EncodeError> {
        self.bytes(&v.to_le_bytes())
    }
    fn count(&mut self, n: usize, max: usize) -> Result<(), EncodeError> {
        if n > max {
            return Err(EncodeError::TooLarge);
        }
        self.u32(n as u32)
    }
    fn str(&mut self, s: &str) -> Result<(), EncodeError> {
        if s.len() > MAX_NAME {
            return Err(EncodeError::TooLarge);
        }
        self.u16(s.len() as u16)?;
        self.bytes(s.as_bytes())
    }
    fn slice(&mut self, s: &Slice) -> Result<(), EncodeError> {
        if !Slice::well_formed(&s.toks) {
            return Err(EncodeError::TooLarge);
        }
        self.u8(u8::from(s.exact))?;
        self.u8(s.toks.len() as u8)?;
        for t in &s.toks {
            match *t {
                Tok::Const(c) => {
                    self.u8(0)?;
                    self.u64(c)?;
                }
                Tok::Param(i) => {
                    self.u8(1)?;
                    self.u32(i)?;
                }
                Tok::Global(i) => {
                    self.u8(2)?;
                    self.u32(i)?;
                }
                Tok::Load {
                    width,
                    signed,
                    wide,
                    offset,
                } => {
                    self.u8(3)?;
                    self.u8(width)?;
                    self.u8(u8::from(signed) | u8::from(wide) << 1)?;
                    self.u64(offset)?;
                }
                Tok::Op(op) => {
                    self.u8(4)?;
                    self.u8(op as u8)?;
                }
            }
        }
        Ok(())
    }
}

struct R<'a>(&'a [u8]);

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        if n > self.0.len() {
            return Err(DecodeError::Truncated);
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn arr<const N: usize>(&mut self) -> Result<[u8; N], DecodeError> {
        let mut a = [0u8; N];
        a.copy_from_slice(self.take(N)?);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.arr::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.arr()?))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.arr()?))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.arr()?))
    }
    /// A `u32` count, checked against the limit and against the bytes left
    /// (each item takes at least `min` bytes).
    fn count(&mut self, max: usize, min: usize) -> Result<usize, DecodeError> {
        let n = self.u32()? as usize;
        if n > max || n.saturating_mul(min) > self.0.len() {
            return Err(DecodeError::TooLarge);
        }
        Ok(n)
    }
    fn str(&mut self) -> Result<String, DecodeError> {
        let n = usize::from(self.u16()?);
        if n > MAX_NAME {
            return Err(DecodeError::TooLarge);
        }
        let s = core::str::from_utf8(self.take(n)?).map_err(|_| DecodeError::Invalid)?;
        let mut out = String::new();
        out.try_reserve(n).map_err(|_| DecodeError::Oom)?;
        out.push_str(s);
        Ok(out)
    }
    fn slice(&mut self) -> Result<Slice, DecodeError> {
        let exact = match self.u8()? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::Invalid),
        };
        let n = usize::from(self.u8()?);
        if n > MAX_TOKS || n.saturating_mul(2) > self.0.len() {
            return Err(DecodeError::TooLarge);
        }
        let mut toks = Vec::new();
        toks.try_reserve(n).map_err(|_| DecodeError::Oom)?;
        for _ in 0..n {
            toks.push(match self.u8()? {
                0 => Tok::Const(self.u64()?),
                1 => Tok::Param(self.u32()?),
                2 => Tok::Global(self.u32()?),
                3 => {
                    let width = self.u8()?;
                    let f = self.u8()?;
                    if f & !3 != 0 {
                        return Err(DecodeError::Invalid);
                    }
                    Tok::Load {
                        width,
                        signed: f & 1 == 1,
                        wide: f & 2 == 2,
                        offset: self.u64()?,
                    }
                }
                4 => Tok::Op(Op::from_u8(self.u8()?).ok_or(DecodeError::Invalid)?),
                _ => return Err(DecodeError::Invalid),
            });
        }
        if !Slice::well_formed(&toks) {
            return Err(DecodeError::Invalid);
        }
        Ok(Slice { toks, exact })
    }
}
