// SPDX-License-Identifier: GPL-2.0-only
//! Per-function analysis (ADR-0019): syscall-site discovery and an abstract
//! interpretation that gives each call argument a backward slice.
//!
//! Each function goes through two resumable passes:
//! 1. **Prescan**: for every loop, which locals and tracked globals it
//!    writes, and whether it writes memory or calls.
//! 2. **Interpretation**: the function is validated operator by operator.
//!    Each stack slot, local and tracked global holds a symbolic
//!    expression over the function's *entry* state.
//!
//! The interpretation's rules:
//! - control-flow joins keep only values that agree;
//! - a loop header forgets whatever the loop writes;
//! - a store log remembers recent stores, so a path built on the shadow
//!   stack can be read back as constant bytes;
//! - calls forget the store log and, unless they go to an import, the
//!   tracked globals.
//!
//! Site discovery is syntactic: every `call` to an import, and every
//! indirect call that could reach an import, is recorded, including in dead
//! code. The interpretation can only add argument information. It "bails"
//! (stops tracking values, while still validating and discovering sites)
//! on:
//! - exception or stack-switching control flow;
//! - an operator whose arity it cannot compute;
//! - any mismatch between its stack height and the validator's.

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::fmt::Write as _;
use wasmparser::{
    BlockType, ContType, FrameKind, FuncToValidate, FuncType, FuncValidator,
    FuncValidatorAllocations, FunctionBody, ModuleArity, Operator, OperatorsReader, RefType,
    SubType, ValidatorResources, WasmModuleResources,
};

use crate::module::ModuleInfo;
use crate::slice::{MAX_TOKS, Op, Slice, Tok};
use crate::wasi;
use crate::{Config, Error, push};

/// Longest path, in bytes, recovered from the store log.
pub const MAX_PATH: u64 = 4096;
/// Arguments recorded per call.
pub const MAX_ARGS: usize = 16;
/// Entries in the store log.
const MAX_LOG: usize = 64;
/// Constant-address regions remembered as written.
const MAX_REGIONS: usize = 16;

/// An expression in the per-function arena.
type Id = u32;
/// The unknown value. Never equal to anything, including itself, for
/// address matching.
const UNKNOWN: Id = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Node {
    Unknown,
    Const(u64),
    Param(u32),
    Global(u32),
    Load {
        addr: Id,
        width: u8,
        signed: bool,
        wide: bool,
        offset: u64,
        exact: bool,
    },
    Un(Op, Id),
    Bin(Op, Id, Id),
}

/// Expressions created while interpreting one function.
#[derive(Debug)]
struct Arena {
    nodes: Vec<(Node, u16)>,
    cap: usize,
}

impl Arena {
    fn new(cap: usize) -> Result<Self, Error> {
        let mut nodes = Vec::new();
        push(&mut nodes, (Node::Unknown, 1))?;
        Ok(Self { nodes, cap })
    }

    fn node(&self, id: Id) -> Node {
        self.nodes.get(id as usize).map_or(Node::Unknown, |n| n.0)
    }

    fn size(&self, id: Id) -> u16 {
        self.nodes.get(id as usize).map_or(1, |n| n.1)
    }

    fn konst(&self, id: Id) -> Option<u64> {
        match self.node(id) {
            Node::Const(c) => Some(c),
            _ => None,
        }
    }

    /// Adds a node, folding constants and canonicalizing `x ± c` to
    /// `x + c`. Returns [`UNKNOWN`] when an operand is unknown, the
    /// expression grows past [`MAX_TOKS`], or the arena is full.
    fn mk(&mut self, n: Node) -> Result<Id, Error> {
        let n = match n {
            Node::Un(op, a) => {
                if a == UNKNOWN {
                    return Ok(UNKNOWN);
                }
                if let Some(c) = self.konst(a) {
                    Node::Const(op.apply(c, 0))
                } else {
                    n
                }
            }
            Node::Bin(op, a, b) => {
                if a == UNKNOWN || b == UNKNOWN {
                    return Ok(UNKNOWN);
                }
                match (self.konst(a), self.konst(b)) {
                    (Some(x), Some(y)) => Node::Const(op.apply(x, y)),
                    (Some(_), None) if matches!(op, Op::Add32 | Op::Add64) => {
                        return self.mk(Node::Bin(op, b, a));
                    }
                    (None, Some(y)) => match op {
                        Op::Sub32 => {
                            let c = self.mk(Node::Const(Op::Sub32.apply(0, y)))?;
                            return self.mk(Node::Bin(Op::Add32, a, c));
                        }
                        Op::Sub64 => {
                            let c = self.mk(Node::Const(0u64.wrapping_sub(y)))?;
                            return self.mk(Node::Bin(Op::Add64, a, c));
                        }
                        Op::Add32 | Op::Add64 => {
                            let zero = if op == Op::Add32 {
                                y as u32 == 0
                            } else {
                                y == 0
                            };
                            if zero {
                                return Ok(a);
                            }
                            if let Node::Bin(inner, x, c1) = self.node(a)
                                && inner == op
                                && let Some(c1) = self.konst(c1)
                            {
                                let c = self.mk(Node::Const(op.apply(c1, y)))?;
                                return self.mk(Node::Bin(op, x, c));
                            }
                            n
                        }
                        _ => n,
                    },
                    _ => n,
                }
            }
            Node::Load { addr, .. } if addr == UNKNOWN => return Ok(UNKNOWN),
            Node::Unknown => return Ok(UNKNOWN),
            other => other,
        };
        let size = 1 + match n {
            Node::Load { addr, .. } | Node::Un(_, addr) => self.size(addr),
            Node::Bin(_, a, b) => self.size(a).saturating_add(self.size(b)),
            _ => 0,
        };
        if usize::from(size) > MAX_TOKS || self.nodes.len() >= self.cap {
            return Ok(UNKNOWN);
        }
        let id = self.nodes.len() as Id;
        push(&mut self.nodes, (n, size))?;
        Ok(id)
    }

    /// Structural equality. Expressions are values in terms of the
    /// function's entry state, so equal expressions are equal values.
    fn eq(&self, a: Id, b: Id) -> bool {
        if a == UNKNOWN || b == UNKNOWN {
            return false;
        }
        if a == b {
            return true;
        }
        match (self.node(a), self.node(b)) {
            (Node::Const(x), Node::Const(y)) => x == y,
            (Node::Param(x), Node::Param(y)) | (Node::Global(x), Node::Global(y)) => x == y,
            (
                Node::Load {
                    addr: a1,
                    width: w1,
                    signed: s1,
                    wide: d1,
                    offset: o1,
                    exact: e1,
                },
                Node::Load {
                    addr: a2,
                    width: w2,
                    signed: s2,
                    wide: d2,
                    offset: o2,
                    exact: e2,
                },
            ) => (w1, s1, d1, o1, e1) == (w2, s2, d2, o2, e2) && e1 && self.eq(a1, a2),
            (Node::Un(o1, x1), Node::Un(o2, x2)) => o1 == o2 && self.eq(x1, x2),
            (Node::Bin(o1, x1, y1), Node::Bin(o2, x2, y2)) => {
                o1 == o2 && self.eq(x1, x2) && self.eq(y1, y2)
            }
            _ => false,
        }
    }

    /// `x + c` as `(x, c)`, anything else as `(id, 0)`.
    fn split(&self, id: Id) -> (Id, u32) {
        if let Node::Bin(Op::Add32, x, c) = self.node(id)
            && let Some(c) = self.konst(c)
        {
            return (x, c as u32);
        }
        (id, 0)
    }

    fn emit(&self, id: Id, toks: &mut Vec<Tok>, exact: &mut bool) -> Result<bool, Error> {
        let t = match self.node(id) {
            Node::Unknown => return Ok(false),
            Node::Const(c) => Tok::Const(c),
            Node::Param(i) => Tok::Param(i),
            Node::Global(g) => Tok::Global(g),
            Node::Load {
                addr,
                width,
                signed,
                wide,
                offset,
                exact: e,
            } => {
                *exact &= e;
                if !self.emit(addr, toks, exact)? {
                    return Ok(false);
                }
                Tok::Load {
                    width,
                    signed,
                    wide,
                    offset,
                }
            }
            Node::Un(op, a) => {
                if !self.emit(a, toks, exact)? {
                    return Ok(false);
                }
                Tok::Op(op)
            }
            Node::Bin(op, a, b) => {
                if !self.emit(a, toks, exact)? || !self.emit(b, toks, exact)? {
                    return Ok(false);
                }
                Tok::Op(op)
            }
        };
        push(toks, t)?;
        Ok(true)
    }

    fn slice(&self, id: Id) -> Result<Option<Slice>, Error> {
        if id == UNKNOWN || usize::from(self.size(id)) > MAX_TOKS {
            return Ok(None);
        }
        let mut toks = Vec::new();
        let mut exact = true;
        Ok(self
            .emit(id, &mut toks, &mut exact)?
            .then_some(Slice { toks, exact }))
    }
}

/// A store the interpreter remembers: `width` bytes of `value` at
/// `(base + k) mod 2^32 + off`.
#[derive(Debug, Clone, Copy)]
struct Stored {
    base: Id,
    k: u32,
    off: u64,
    width: u8,
    /// The stored value is an i64.
    wide: bool,
    value: Id,
}

/// Abstract machine state at one program point.
#[derive(Debug)]
struct State {
    stack: Vec<Id>,
    locals: Vec<Id>,
    /// Values of the tracked globals, by slot.
    globals: Vec<Id>,
    log: Vec<Stored>,
    /// Constant `[start, end)` ranges written since function entry.
    regions: Vec<(u64, u64)>,
    /// Nothing outside `regions` has been written since function entry.
    clean: bool,
}

fn copy_ids(v: &[Id]) -> Result<Vec<Id>, Error> {
    let mut out = Vec::new();
    out.try_reserve(v.len()).map_err(|_| Error::Oom)?;
    out.extend_from_slice(v);
    Ok(out)
}

impl State {
    fn try_clone(&self) -> Result<Self, Error> {
        let mut log = Vec::new();
        log.try_reserve(self.log.len()).map_err(|_| Error::Oom)?;
        log.extend_from_slice(&self.log);
        let mut regions = Vec::new();
        regions
            .try_reserve(self.regions.len())
            .map_err(|_| Error::Oom)?;
        regions.extend_from_slice(&self.regions);
        Ok(Self {
            stack: copy_ids(&self.stack)?,
            locals: copy_ids(&self.locals)?,
            globals: copy_ids(&self.globals)?,
            log,
            regions,
            clean: self.clean,
        })
    }

    /// The state as seen by a branch to a label with stack base `base` and
    /// `n` label values.
    fn snapshot(&self, base: usize, n: usize) -> Result<Self, Error> {
        let mut s = self.try_clone()?;
        let top = s.stack.len().saturating_sub(n).max(base);
        let mut stack = Vec::new();
        stack.try_reserve(base + n).map_err(|_| Error::Oom)?;
        stack.extend_from_slice(s.stack.get(..base).unwrap_or(&[]));
        stack.extend_from_slice(s.stack.get(top..).unwrap_or(&[]));
        s.stack = stack;
        Ok(s)
    }

    fn pop(&mut self) -> Id {
        self.stack.pop().unwrap_or(UNKNOWN)
    }

    /// A write to an unknown address.
    fn forget_memory(&mut self) {
        self.log.clear();
        self.clean = false;
    }

    /// A write to `[start, end)`.
    fn wrote(&mut self, start: u64, end: u64) {
        if self.regions.len() >= MAX_REGIONS || self.regions.try_reserve(1).is_err() {
            self.clean = false;
        } else if !self.regions.contains(&(start, end)) {
            self.regions.push((start, end));
        }
    }

    /// True if `[addr + off, + len)` holds what it held at function entry.
    fn untouched(&self, a: &Arena, addr: Id, off: u64, len: Option<u64>) -> bool {
        if !self.clean {
            return false;
        }
        match (a.konst(addr), len) {
            (Some(p), Some(len)) => {
                let start = (p & 0xFFFF_FFFF).saturating_add(off);
                let end = start.saturating_add(len);
                self.regions.iter().all(|&(s, e)| end <= s || start >= e)
            }
            _ => self.regions.is_empty(),
        }
    }
}

/// Work units for copying or joining a state: one per 32 slots.
fn copy_cost(s: &State) -> u32 {
    let n = s.stack.len() + s.locals.len() + s.globals.len() + s.log.len() * 4;
    u32::try_from(n / 32).unwrap_or(u32::MAX)
}

fn same_store(arena: &Arena, a: &Stored, b: &Stored) -> bool {
    a.k == b.k
        && a.off == b.off
        && a.width == b.width
        && a.wide == b.wide
        && arena.eq(a.base, b.base)
        && arena.eq(a.value, b.value)
}

/// `a ⊔ b` into `a`: values that differ become unknown.
fn join(arena: &Arena, a: &mut State, b: &State) {
    let same_shape = a.stack.len() == b.stack.len() && a.locals.len() == b.locals.len();
    for (x, y) in a
        .stack
        .iter_mut()
        .zip(&b.stack)
        .chain(a.locals.iter_mut().zip(&b.locals))
        .chain(a.globals.iter_mut().zip(&b.globals))
    {
        if !arena.eq(*x, *y) {
            *x = UNKNOWN;
        }
    }
    if !same_shape {
        a.stack.iter_mut().for_each(|v| *v = UNKNOWN);
    }
    a.log
        .retain(|e| b.log.iter().any(|f| same_store(arena, e, f)));
    a.clean &= b.clean;
    for &r in &b.regions {
        a.wrote(r.0, r.1);
    }
}

fn merge_into(arena: &Arena, target: &mut Option<State>, st: State) {
    match target {
        None => *target = Some(st),
        Some(t) => join(arena, t, &st),
    }
}

/// True if two accesses off the same base expression cannot overlap, for
/// either way the 32-bit address computation may wrap.
fn disjoint(a: &Stored, k: u32, off: u64, width: u8) -> bool {
    let d = i128::from(k.wrapping_sub(a.k));
    [d, d - (1i128 << 32)].iter().all(|&d| {
        let start = d + i128::from(off);
        let end = start + i128::from(width);
        let a_start = i128::from(a.off);
        let a_end = a_start + i128::from(a.width);
        end <= a_start || start >= a_end
    })
}

/// What a loop writes (from the prescan).
#[derive(Debug, Default)]
struct LoopFx {
    locals: Vec<u64>,
    /// Tracked-global slots set directly in the loop.
    globals: u64,
    mem: bool,
    /// Defined functions called directly in the loop.
    callees: Vec<u32>,
    /// The loop makes an indirect call.
    indirect: bool,
    /// The loop calls an import whose writes the prescan can't see.
    import_call: bool,
    /// Constant ranges the loop's import calls write.
    regions: Vec<(u64, u64)>,
}

impl LoopFx {
    fn set_local(&mut self, i: u32) {
        if let Some(w) = self.locals.get_mut(i as usize / 64) {
            *w |= 1 << (i % 64);
        }
    }

    fn has_local(&self, i: usize) -> bool {
        self.locals
            .get(i / 64)
            .is_some_and(|w| w >> (i % 64) & 1 == 1)
    }

    fn absorb(&mut self, inner: &LoopFx) -> Result<(), Error> {
        for (a, b) in self.locals.iter_mut().zip(&inner.locals) {
            *a |= b;
        }
        self.globals |= inner.globals;
        self.mem |= inner.mem;
        self.import_call |= inner.import_call;
        self.indirect |= inner.indirect;
        for r in &inner.regions {
            if !self.regions.contains(r) {
                push(&mut self.regions, *r)?;
            }
        }
        self.callees
            .try_reserve(inner.callees.len())
            .map_err(|_| Error::Oom)?;
        self.callees.extend_from_slice(&inner.callees);
        Ok(())
    }

    /// Tracked-global slots the loop may change, directly or through calls.
    fn global_mask(&self, effects: &Effects) -> u64 {
        let mut m = self.globals;
        for &f in &self.callees {
            m |= effects.direct(f);
        }
        if self.indirect {
            m |= effects.indirect;
        }
        m
    }
}

/// Interpretation order: callees before callers (depth-first post-order
/// over direct calls, from each function in index order), so memory
/// summaries are ready when a caller needs them. In a cycle, some callee
/// comes second and its summary is treated as unknown.
pub fn bottom_up(imports: u32, funcs: &[(u64, &[u32], bool)]) -> Result<Vec<usize>, Error> {
    let n = funcs.len();
    let mut seen = Vec::new();
    seen.try_reserve(n).map_err(|_| Error::Oom)?;
    seen.resize(n, false);
    let mut order = Vec::new();
    order.try_reserve(n).map_err(|_| Error::Oom)?;
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in 0..n {
        if seen.get(root).copied().unwrap_or(true) {
            continue;
        }
        if let Some(s) = seen.get_mut(root) {
            *s = true;
        }
        push(&mut stack, (root, 0))?;
        while let Some(&mut (f, ref mut next)) = stack.last_mut() {
            let callees = funcs.get(f).map_or(&[][..], |x| x.1);
            if let Some(&c) = callees.get(*next) {
                *next += 1;
                let Some(ci) = (c as usize).checked_sub(imports as usize) else {
                    continue;
                };
                if ci < n && !seen.get(ci).copied().unwrap_or(true) {
                    if let Some(s) = seen.get_mut(ci) {
                        *s = true;
                    }
                    push(&mut stack, (ci, 0))?;
                }
            } else {
                order.push(f);
                stack.pop();
            }
        }
    }
    Ok(order)
}

/// Which tracked globals each function may change, transitively through its
/// calls: computed from every function's prescan before any is interpreted.
#[derive(Debug, Default)]
pub struct Effects {
    /// Slot mask per function (absolute index; imports change nothing).
    pub may_set: Vec<u64>,
    /// Union over address-taken functions: what an indirect call may change.
    pub indirect: u64,
}

impl Effects {
    /// Slots a direct call of `f` may change.
    pub fn direct(&self, f: u32) -> u64 {
        // Unknown functions may change anything.
        self.may_set.get(f as usize).copied().unwrap_or(u64::MAX)
    }

    /// Computes the transitive closure from per-function prescans:
    /// `(own sets, direct callees, makes indirect calls)` by function index.
    pub fn compute(info: &ModuleInfo, funcs: &[(u64, &[u32], bool)]) -> Result<Self, Error> {
        let imports = info.num_imports() as usize;
        let n = imports + funcs.len();
        let mut may = Vec::new();
        may.try_reserve(n).map_err(|_| Error::Oom)?;
        may.resize(imports, 0u64);
        may.extend(funcs.iter().map(|f| f.0));
        let taken = |f: usize| info.address_taken.get(f).copied().unwrap_or(true);
        loop {
            let indirect = (imports..n)
                .filter(|&f| taken(f))
                .fold(0u64, |m, f| m | may.get(f).copied().unwrap_or(u64::MAX));
            let mut changed = false;
            for (i, (_, callees, ind)) in funcs.iter().enumerate() {
                let mut m = may.get(imports + i).copied().unwrap_or(u64::MAX);
                for &c in *callees {
                    m |= may.get(c as usize).copied().unwrap_or(u64::MAX);
                }
                if *ind {
                    m |= indirect;
                }
                if let Some(slot) = may.get_mut(imports + i)
                    && *slot != m
                {
                    *slot = m;
                    changed = true;
                }
            }
            if !changed {
                return Ok(Self {
                    may_set: may,
                    indirect,
                });
            }
        }
    }
}

/// True if `op` may write linear memory. Matched by operator name, so new
/// store-like operators (SIMD lanes, atomics) are covered without a list.
fn writes_memory(op: &Operator<'_>) -> bool {
    struct Prefix {
        buf: [u8; 32],
        len: usize,
    }
    impl core::fmt::Write for Prefix {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            for b in s.bytes() {
                let slot = self.buf.get_mut(self.len).ok_or(core::fmt::Error)?;
                *slot = b;
                self.len += 1;
            }
            Ok(())
        }
    }
    let mut p = Prefix {
        buf: [0; 32],
        len: 0,
    };
    let _ = write!(p, "{op:?}");
    let name = p.buf.get(..p.len).unwrap_or(&[]);
    let name = name
        .split(|b| !b.is_ascii_alphanumeric())
        .next()
        .unwrap_or(&[]);
    let has = |pat: &[u8]| name.windows(pat.len()).any(|w| w == pat);
    has(b"Store")
        || has(b"Atomic")
        || has(b"Rmw")
        || has(b"Cmpxchg")
        || name.starts_with(b"Memory")
            && !name.starts_with(b"MemorySize")
            && !name.starts_with(b"MemoryGrow")
        || name.starts_with(b"DataDrop")
}

/// What an import call writes, judged from the constants just before it:
/// `consts` are the top two stack values if they came from `i32.const`.
/// `None` if any output pointer is not one of those constants.
fn import_writes(
    info: &ModuleInfo,
    import: u32,
    consts: [Option<u64>; 2],
) -> Option<[Option<(u64, u64)>; 2]> {
    let im = info.imports.get(import as usize)?;
    let outs = wasi::writes(wasi::lookup(&im.module, &im.name))?;
    let params = info.fn_type(import)?.params.len();
    // Argument `i` is a known constant if it is one of the top two.
    let arg = |i: u8| -> Option<u64> {
        let from_top = params.checked_sub(usize::from(i) + 1)?;
        match from_top {
            0 => consts[1],
            1 => consts[0],
            _ => None,
        }
    };
    let mut out = [None; 2];
    if outs.len() > out.len() {
        return None;
    }
    for (slot, o) in out.iter_mut().zip(outs) {
        *slot = Some(match *o {
            wasi::Out::Fixed { ptr, size } => {
                let p = arg(ptr)?;
                (p, p + u64::from(size))
            }
            wasi::Out::Sized { ptr, len } => {
                let p = arg(ptr)?;
                (p, p + arg(len)?)
            }
        });
    }
    Some(out)
}

fn is_call(op: &Operator<'_>) -> bool {
    matches!(
        op,
        Operator::Call { .. }
            | Operator::CallIndirect { .. }
            | Operator::CallRef { .. }
            | Operator::ReturnCall { .. }
            | Operator::ReturnCallIndirect { .. }
            | Operator::ReturnCallRef { .. }
    )
}

/// Arity information for [`Operator::operator_arity`], from the validator.
struct Arity<'v>(&'v FuncValidator<ValidatorResources>);

impl ModuleArity for Arity<'_> {
    fn sub_type_at(&self, type_idx: u32) -> Option<&SubType> {
        self.0.resources().sub_type_at(type_idx)
    }
    fn tag_type_arity(&self, at: u32) -> Option<(u32, u32)> {
        let f = self.0.resources().tag_at(at)?;
        Some((f.params().len() as u32, f.results().len() as u32))
    }
    fn type_index_of_function(&self, function_idx: u32) -> Option<u32> {
        self.0.resources().type_index_of_function(function_idx)
    }
    fn func_type_of_cont_type(&self, _: &ContType) -> Option<&FuncType> {
        None
    }
    fn sub_type_of_ref_type(&self, _: &RefType) -> Option<&SubType> {
        None
    }
    fn control_stack_height(&self) -> u32 {
        self.0.control_stack_height()
    }
    fn label_block(&self, depth: u32) -> Option<(BlockType, FrameKind)> {
        let f = self.0.get_control_frame(depth as usize)?;
        Some((f.block_type, f.kind))
    }
}

/// Where a call goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Callee {
    /// A function import (a syscall).
    Import(u32),
    /// An indirect call that may reach these imports.
    Indirect(Vec<u32>),
}

/// A syscall site as found in its function.
#[derive(Debug)]
pub struct RawSite {
    /// Containing function.
    pub func: u32,
    /// Byte offset of the call instruction in the module.
    pub offset: u32,
    /// Target.
    pub callee: Callee,
    /// Argument slices in terms of the function's entry state (`None`:
    /// unknown). Empty if the function was not interpreted at this point.
    pub args: Vec<Option<Slice>>,
    /// The path argument's bytes, recovered from constant stores.
    pub bytes: Option<Vec<u8>>,
    /// No memory at an unknown address was written between function entry
    /// and the call.
    pub clean: bool,
    /// Constant ranges written between function entry and the call. A
    /// pointer argument's bytes are those at entry if they avoid these.
    pub regions: Vec<(u64, u64)>,
    /// The arguments were tracked (reachable, interpreted code).
    pub analyzed: bool,
}

/// A direct call between defined functions.
#[derive(Debug)]
pub struct Edge {
    /// Caller.
    pub caller: u32,
    /// Callee.
    pub callee: u32,
    /// Argument slices in the caller's entry terms.
    pub args: Vec<Option<Slice>>,
    /// Tracked globals at the call, in the caller's entry terms.
    pub globals: Vec<(u32, Option<Slice>)>,
    /// The caller wrote no memory at an unknown address before the call.
    pub clean: bool,
    /// Constant ranges the caller wrote before the call.
    pub regions: Vec<(u64, u64)>,
}

/// Output of function analysis.
#[derive(Debug, Default)]
pub struct Summaries {
    /// Syscall sites, in interpretation order.
    pub sites: Vec<RawSite>,
    /// Call edges, in interpretation order.
    pub edges: Vec<Edge>,
    /// Functions whose interpretation bailed.
    pub opaque: u32,
    /// Memory each function may write, by absolute index, once interpreted.
    pub mem: Vec<MemFx>,
}

/// What a function may write in linear memory (including through its calls).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum MemFx {
    /// Not interpreted yet (or in a call cycle): treated as `Unknown`.
    #[default]
    Pending,
    /// Anything.
    Unknown,
    /// Only these constant `[start, end)` ranges.
    Known(Vec<(u64, u64)>),
}

impl Summaries {
    fn mem_of(&self, f: u32) -> Option<&[(u64, u64)]> {
        match self.mem.get(f as usize) {
            Some(MemFx::Known(r)) => Some(r),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Func,
    Block,
    Loop,
    If,
    Else,
}

#[derive(Debug)]
struct Frame {
    kind: Kind,
    base: usize,
    results: usize,
    /// The state at `if`, for the `else` arm.
    entry: Option<State>,
    /// Join of the states branching to this label.
    merge: Option<State>,
}

/// Pass 1.
struct Prescan<'a> {
    reader: OperatorsReader<'a>,
    open: Vec<Option<usize>>,
    loops: Vec<LoopFx>,
    words: usize,
    /// Tracked-global slots the function sets itself.
    sets: u64,
    /// Defined functions it calls directly.
    callees: Vec<u32>,
    /// It makes an indirect call.
    indirect: bool,
    /// Values of the two most recent operators if they were `i32.const`
    /// (`[second from top, top]` of the stack); reset by anything else.
    consts: [Option<u64>; 2],
}

/// Pass 2.
struct Interp<'a> {
    reader: OperatorsReader<'a>,
    fv: FuncValidator<ValidatorResources>,
    arena: Arena,
    frames: Vec<Frame>,
    cur: Option<State>,
    loops: Vec<LoopFx>,
    next_loop: usize,
    opaque: bool,
    /// Extra work units used by the last operator (state copies).
    extra: u32,
    /// Join of the memory state at every exit: `(no unknown writes, ranges)`.
    exit: Option<(bool, Vec<(u64, u64)>)>,
}

enum Stage<'a> {
    Prescan(Prescan<'a>, FuncToValidate<ValidatorResources>),
    Interp(Box<Interp<'a>>),
    Done,
    /// Placeholder while switching stages.
    Moving,
}

/// The analysis of one function, resumable at any operator.
pub struct FuncJob<'a> {
    func: u32,
    body: FunctionBody<'a>,
    nlocals: usize,
    stage: Stage<'a>,
}

fn count_locals(body: &FunctionBody<'_>, params: usize) -> Result<usize, Error> {
    let mut n = params;
    for l in body.get_locals_reader().map_err(Error::invalid)? {
        let (count, _) = l.map_err(Error::invalid)?;
        n = n.saturating_add(count as usize);
    }
    Ok(n)
}

impl core::fmt::Debug for FuncJob<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FuncJob")
            .field("func", &self.func)
            .field("nlocals", &self.nlocals)
            .finish_non_exhaustive()
    }
}

impl<'a> FuncJob<'a> {
    /// Starts analysing function `func` (absolute index).
    pub fn new(
        func: u32,
        body: FunctionBody<'a>,
        fv: FuncToValidate<ValidatorResources>,
        info: &ModuleInfo,
        cfg: &Config,
    ) -> Result<Self, Error> {
        let params = info.fn_type(func).map_or(0, |t| t.params.len());
        let nlocals = count_locals(&body, params)?;
        let words = if nlocals > cfg.max_locals {
            0
        } else {
            nlocals.div_ceil(64)
        };
        let reader = body.get_operators_reader().map_err(Error::invalid)?;
        Ok(Self {
            func,
            body,
            nlocals,
            stage: Stage::Prescan(
                Prescan {
                    reader,
                    open: Vec::new(),
                    loops: Vec::new(),
                    words,
                    sets: 0,
                    callees: Vec::new(),
                    indirect: false,
                    consts: [None; 2],
                },
                fv,
            ),
        })
    }

    /// Pass 1, for up to `*budget` operators. Returns `true` once done.
    pub fn prescan(&mut self, budget: &mut u32, info: &ModuleInfo) -> Result<bool, Error> {
        match &mut self.stage {
            Stage::Prescan(p, _) => p.step(budget, info),
            _ => Ok(true),
        }
    }

    /// The prescan's summary: `(tracked slots set, direct callees, makes
    /// indirect calls)`.
    pub fn summary(&self) -> (u64, &[u32], bool) {
        match &self.stage {
            Stage::Prescan(p, _) => (p.sets, &p.callees, p.indirect),
            _ => (u64::MAX, &[], true),
        }
    }

    /// Pass 2, for up to `*budget` operators. Returns `true` when the
    /// function is finished.
    pub fn interpret(
        &mut self,
        budget: &mut u32,
        info: &ModuleInfo,
        cfg: &Config,
        effects: &Effects,
        out: &mut Summaries,
    ) -> Result<bool, Error> {
        loop {
            match &mut self.stage {
                Stage::Prescan(..) => {
                    let Stage::Prescan(p, fv) = core::mem::replace(&mut self.stage, Stage::Moving)
                    else {
                        return Err(Error::Internal);
                    };
                    let interp =
                        Interp::new(self.func, &self.body, fv, p.loops, self.nlocals, info, cfg)?;
                    if interp.opaque {
                        out.opaque += 1;
                    }
                    self.stage = Stage::Interp(Box::new(interp));
                }
                Stage::Interp(i) => {
                    let was_opaque = i.opaque;
                    let done = i.step(self.func, budget, info, effects, out)?;
                    if i.opaque && !was_opaque {
                        out.opaque += 1;
                    }
                    if done {
                        self.stage = Stage::Done;
                    }
                    return Ok(done);
                }
                Stage::Done => return Ok(true),
                Stage::Moving => return Err(Error::Internal),
            }
        }
    }
}

impl Prescan<'_> {
    fn step(&mut self, budget: &mut u32, info: &ModuleInfo) -> Result<bool, Error> {
        while *budget > 0 {
            if self.reader.eof() {
                return Ok(true);
            }
            let op = self.reader.read().map_err(Error::invalid)?;
            *budget -= 1;
            let inner = self.open.iter().rev().find_map(|o| *o);
            let consts = self.consts;
            self.consts = match op {
                Operator::I32Const { value } => [consts[1], Some(u64::from(value as u32))],
                _ => [None; 2],
            };
            match op {
                Operator::Loop { .. } => {
                    let fx = LoopFx {
                        locals: {
                            let mut v = Vec::new();
                            v.try_reserve(self.words).map_err(|_| Error::Oom)?;
                            v.resize(self.words, 0);
                            v
                        },
                        ..LoopFx::default()
                    };
                    let idx = self.loops.len();
                    push(&mut self.loops, fx)?;
                    push(&mut self.open, Some(idx))?;
                }
                Operator::Block { .. }
                | Operator::If { .. }
                | Operator::Try { .. }
                | Operator::TryTable { .. } => push(&mut self.open, None)?,
                Operator::End | Operator::Delegate { .. } => {
                    if let Some(Some(done)) = self.open.pop()
                        && let Some(outer) = self.open.iter().rev().find_map(|o| *o)
                    {
                        let (a, b) = self.loops.split_at_mut(done);
                        if let (Some(o), Some(d)) = (a.get_mut(outer), b.first()) {
                            o.absorb(d)?;
                        }
                    }
                }
                _ => {
                    // Function-level effects.
                    let mut set_slot = None;
                    let mut callee = None;
                    match op {
                        Operator::GlobalSet { global_index } => {
                            set_slot = info.tracked_slot(global_index);
                            if let Some(slot) = set_slot {
                                self.sets |= 1 << slot;
                            }
                        }
                        Operator::Call { function_index }
                        | Operator::ReturnCall { function_index }
                            if function_index >= info.num_imports() =>
                        {
                            callee = Some(function_index);
                            push(&mut self.callees, function_index)?;
                        }
                        ref o
                            if is_call(o)
                                && !matches!(
                                    o,
                                    Operator::Call { .. } | Operator::ReturnCall { .. }
                                ) =>
                        {
                            self.indirect = true;
                        }
                        _ => {}
                    }
                    let Some(fx) = inner.and_then(|i| self.loops.get_mut(i)) else {
                        continue;
                    };
                    match op {
                        Operator::LocalSet { local_index } | Operator::LocalTee { local_index } => {
                            fx.set_local(local_index);
                        }
                        Operator::GlobalSet { .. } => {
                            if let Some(slot) = set_slot {
                                fx.globals |= 1 << slot;
                            }
                        }
                        ref o if is_call(o) => {
                            if let Operator::Call { function_index }
                            | Operator::ReturnCall { function_index } = *o
                                && function_index < info.num_imports()
                            {
                                match import_writes(info, function_index, consts) {
                                    Some(ranges) => {
                                        for range in ranges.into_iter().flatten() {
                                            if !fx.regions.contains(&range) {
                                                push(&mut fx.regions, range)?;
                                            }
                                        }
                                    }
                                    None => fx.import_call = true,
                                }
                            }
                            match callee {
                                Some(c) => push(&mut fx.callees, c)?,
                                None => {
                                    if !matches!(
                                        o,
                                        Operator::Call { .. } | Operator::ReturnCall { .. }
                                    ) {
                                        fx.indirect = true;
                                    }
                                }
                            }
                        }
                        ref o if writes_memory(o) => fx.mem = true,
                        _ => {}
                    }
                }
            }
        }
        Ok(self.reader.eof())
    }
}

impl<'a> Interp<'a> {
    fn new(
        func: u32,
        body: &FunctionBody<'a>,
        fv: FuncToValidate<ValidatorResources>,
        loops: Vec<LoopFx>,
        nlocals: usize,
        info: &ModuleInfo,
        cfg: &Config,
    ) -> Result<Self, Error> {
        let mut fv = fv.into_validator(FuncValidatorAllocations::default());
        let mut lr = body.get_locals_reader().map_err(Error::invalid)?;
        for _ in 0..lr.get_count() {
            let off = lr.original_position();
            let (count, ty) = lr.read().map_err(Error::invalid)?;
            fv.define_locals(off, count, ty).map_err(Error::invalid)?;
        }
        let reader = body.get_operators_reader().map_err(Error::invalid)?;
        let mut arena = Arena::new(cfg.max_nodes)?;
        let opaque = nlocals > cfg.max_locals;
        let params = info.fn_type(func).map_or(0, |t| t.params.len());
        let mut cur = None;
        if !opaque {
            let mut locals = Vec::new();
            locals.try_reserve(nlocals).map_err(|_| Error::Oom)?;
            for i in 0..nlocals {
                let n = if i < params {
                    Node::Param(i as u32)
                } else {
                    Node::Const(0)
                };
                locals.push(arena.mk(n)?);
            }
            let mut globals = Vec::new();
            for &g in &info.tracked {
                let id = arena.mk(Node::Global(g))?;
                push(&mut globals, id)?;
            }
            cur = Some(State {
                stack: Vec::new(),
                locals,
                globals,
                log: Vec::new(),
                regions: Vec::new(),
                clean: true,
            });
        }
        let results = info.fn_type(func).map_or(0, |t| t.results.len());
        let mut frames = Vec::new();
        push(
            &mut frames,
            Frame {
                kind: Kind::Func,
                base: 0,
                results,
                entry: None,
                merge: None,
            },
        )?;
        Ok(Self {
            reader,
            fv,
            arena,
            frames,
            cur,
            loops,
            next_loop: 0,
            opaque,
            extra: 0,
            exit: None,
        })
    }

    /// Records the current state's memory effects as a function exit.
    fn exit_here(&mut self, unknown: bool) -> Result<(), Error> {
        let Some(cur) = &self.cur else {
            return Ok(());
        };
        let e = self.exit.get_or_insert((true, Vec::new()));
        e.0 &= cur.clean && !unknown;
        for &r in &cur.regions {
            if !e.1.contains(&r) {
                push(&mut e.1, r)?;
            }
        }
        Ok(())
    }

    /// The function's memory summary, once it is finished.
    fn mem_fx(&self) -> Result<MemFx, Error> {
        if self.opaque {
            return Ok(MemFx::Unknown);
        }
        Ok(match &self.exit {
            None => MemFx::Known(Vec::new()),
            Some((true, r)) if r.len() <= MAX_REGIONS => {
                let mut v = Vec::new();
                v.try_reserve(r.len()).map_err(|_| Error::Oom)?;
                v.extend_from_slice(r);
                MemFx::Known(v)
            }
            Some(_) => MemFx::Unknown,
        })
    }

    fn bail(&mut self) {
        self.opaque = true;
        self.cur = None;
        self.frames.clear();
    }

    fn step(
        &mut self,
        func: u32,
        budget: &mut u32,
        info: &ModuleInfo,
        effects: &Effects,
        out: &mut Summaries,
    ) -> Result<bool, Error> {
        while *budget > 0 {
            if self.reader.eof() {
                return self.finish(func, out);
            }
            let offset = self.reader.original_position();
            let op = self.reader.read().map_err(Error::invalid)?;
            *budget -= 1;
            let arity = if self.opaque {
                None
            } else {
                op.operator_arity(&Arity(&self.fv))
            };
            self.fv.op(offset, &op).map_err(Error::invalid)?;
            self.apply(&op, offset, arity, func, info, effects, out)?;
            *budget = budget.saturating_sub(core::mem::take(&mut self.extra));
            if let Some(cur) = &self.cur
                && cur.stack.len() != self.fv.operand_stack_height() as usize
            {
                self.bail();
            }
        }
        if self.reader.eof() {
            return self.finish(func, out);
        }
        Ok(false)
    }

    fn finish(&mut self, func: u32, out: &mut Summaries) -> Result<bool, Error> {
        self.fv
            .finish(self.reader.original_position())
            .map_err(Error::invalid)?;
        let fx = self.mem_fx()?;
        let i = func as usize;
        if out.mem.len() <= i {
            out.mem
                .try_reserve(i + 1 - out.mem.len())
                .map_err(|_| Error::Oom)?;
            out.mem.resize(i + 1, MemFx::Pending);
        }
        if let Some(m) = out.mem.get_mut(i) {
            *m = fx;
        }
        Ok(true)
    }

    fn block_arity(&self, bt: BlockType) -> Option<(usize, usize)> {
        let (p, r) = Arity(&self.fv).block_type_arity(bt)?;
        Some((p as usize, r as usize))
    }

    fn branch(&mut self, depth: u32) -> Result<(), Error> {
        let Some(cur) = &self.cur else {
            return Ok(());
        };
        let Some(i) = self.frames.len().checked_sub(1 + depth as usize) else {
            return Ok(());
        };
        let Some(f) = self.frames.get(i) else {
            return Ok(());
        };
        if f.kind == Kind::Func {
            return self.exit_here(false);
        }
        if f.kind == Kind::Loop {
            return Ok(());
        }
        let snap = cur.snapshot(f.base, f.results)?;
        self.extra = self.extra.saturating_add(copy_cost(&snap));
        if let Some(f) = self.frames.get_mut(i) {
            merge_into(&self.arena, &mut f.merge, snap);
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    fn apply(
        &mut self,
        op: &Operator<'_>,
        offset: usize,
        arity: Option<(u32, u32)>,
        func: u32,
        info: &ModuleInfo,
        effects: &Effects,
        out: &mut Summaries,
    ) -> Result<(), Error> {
        // Calls are discovered even in opaque or dead code.
        match *op {
            Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                let (p, r) = info
                    .fn_type(function_index)
                    .map_or((0, 0), |t| (t.params.len(), t.results.len()));
                let callee = if function_index < info.num_imports() {
                    Some(Callee::Import(function_index))
                } else {
                    None
                };
                let mask = effects.direct(function_index);
                self.call(
                    func,
                    offset,
                    callee,
                    Some(function_index),
                    0,
                    p,
                    r,
                    mask,
                    info,
                    out,
                )?;
                if matches!(op, Operator::ReturnCall { .. }) {
                    self.exit_here(false)?;
                    self.cur = None;
                }
                return Ok(());
            }
            Operator::CallIndirect { type_index, .. }
            | Operator::ReturnCallIndirect { type_index, .. }
            | Operator::CallRef { type_index }
            | Operator::ReturnCallRef { type_index } => {
                let (p, r) = info
                    .type_at(type_index)
                    .map_or((0, 0), |t| (t.params.len(), t.results.len()));
                let cands = info.indirect_candidates(type_index)?;
                let callee = (!cands.is_empty()).then_some(Callee::Indirect(cands));
                self.call(
                    func,
                    offset,
                    callee,
                    None,
                    1,
                    p,
                    r,
                    effects.indirect,
                    info,
                    out,
                )?;
                if matches!(
                    op,
                    Operator::ReturnCallIndirect { .. } | Operator::ReturnCallRef { .. }
                ) {
                    self.exit_here(true)?;
                    self.cur = None;
                }
                return Ok(());
            }
            _ => {}
        }
        if self.opaque {
            return Ok(());
        }
        match *op {
            Operator::Block { blockty } | Operator::Loop { blockty } | Operator::If { blockty } => {
                let Some((p, r)) = self.block_arity(blockty) else {
                    self.bail();
                    return Ok(());
                };
                let kind = match op {
                    Operator::Block { .. } => Kind::Block,
                    Operator::Loop { .. } => Kind::Loop,
                    _ => Kind::If,
                };
                let mut entry = None;
                let mut base = 0;
                let fx = if kind == Kind::Loop {
                    let fx = self.loops.get(self.next_loop);
                    self.next_loop += 1;
                    fx
                } else {
                    None
                };
                if let Some(cur) = &mut self.cur {
                    if kind == Kind::If {
                        cur.pop();
                    }
                    base = cur.stack.len().saturating_sub(p);
                    if kind == Kind::Loop {
                        let Some(fx) = fx else {
                            self.opaque = true;
                            self.cur = None;
                            self.frames.clear();
                            return Ok(());
                        };
                        for (i, l) in cur.locals.iter_mut().enumerate() {
                            if fx.has_local(i) {
                                *l = UNKNOWN;
                            }
                        }
                        let mask = fx.global_mask(effects);
                        for (slot, g) in cur.globals.iter_mut().enumerate() {
                            if mask >> slot & 1 == 1 {
                                *g = UNKNOWN;
                            }
                        }
                        // Memory: the loop's own stores and imports are
                        // unknown; defined callees add their summaries.
                        if fx.mem || fx.indirect || fx.import_call {
                            cur.forget_memory();
                        } else {
                            if !fx.regions.is_empty() {
                                cur.log.clear();
                            }
                            for &(a, b) in &fx.regions {
                                cur.wrote(a, b);
                            }
                            for &c in &fx.callees {
                                match out.mem_of(c) {
                                    Some(r) => {
                                        for &(a, b) in r {
                                            cur.wrote(a, b);
                                        }
                                    }
                                    None => cur.forget_memory(),
                                }
                            }
                            if !fx.callees.is_empty() {
                                cur.log.clear();
                            }
                        }
                        for v in cur.stack.iter_mut().skip(base) {
                            *v = UNKNOWN;
                        }
                    }
                    if kind == Kind::If {
                        let e = cur.try_clone()?;
                        self.extra = self.extra.saturating_add(copy_cost(&e));
                        entry = Some(e);
                    }
                }
                push(
                    &mut self.frames,
                    Frame {
                        kind,
                        base,
                        results: r,
                        entry,
                        merge: None,
                    },
                )?;
            }
            Operator::Else => {
                let Some(f) = self.frames.last_mut() else {
                    self.bail();
                    return Ok(());
                };
                if let Some(cur) = self.cur.take() {
                    let snap = cur.snapshot(f.base, f.results)?;
                    merge_into(&self.arena, &mut f.merge, snap);
                }
                self.cur = f.entry.take();
                f.kind = Kind::Else;
            }
            Operator::End => {
                let Some(f) = self.frames.pop() else {
                    return Ok(());
                };
                if f.kind == Kind::Func {
                    self.exit_here(false)?;
                    self.cur = None;
                    return Ok(());
                }
                if f.kind != Kind::Loop {
                    let mut res = match self.cur.take() {
                        Some(c) => Some(c.snapshot(f.base, f.results)?),
                        None => None,
                    };
                    if let Some(m) = f.merge {
                        merge_into(&self.arena, &mut res, m);
                    }
                    if f.kind == Kind::If
                        && let Some(e) = f.entry
                    {
                        let snap = e.snapshot(f.base, f.results)?;
                        merge_into(&self.arena, &mut res, snap);
                    }
                    self.cur = res;
                }
            }
            Operator::Br { relative_depth } => {
                self.branch(relative_depth)?;
                self.cur = None;
            }
            Operator::BrIf { relative_depth } => {
                if let Some(c) = &mut self.cur {
                    c.pop();
                }
                self.branch(relative_depth)?;
            }
            Operator::BrTable { ref targets } => {
                if let Some(c) = &mut self.cur {
                    c.pop();
                }
                for t in targets.targets() {
                    self.branch(t.map_err(Error::invalid)?)?;
                }
                self.branch(targets.default())?;
                self.cur = None;
            }
            Operator::Return => {
                self.exit_here(false)?;
                self.cur = None;
            }
            Operator::Unreachable => self.cur = None,
            Operator::Try { .. }
            | Operator::TryTable { .. }
            | Operator::Catch { .. }
            | Operator::CatchAll
            | Operator::Delegate { .. }
            | Operator::Throw { .. }
            | Operator::Rethrow { .. }
            | Operator::ThrowRef
            | Operator::BrOnNull { .. }
            | Operator::BrOnNonNull { .. }
            | Operator::BrOnCast { .. }
            | Operator::BrOnCastFail { .. }
            | Operator::Resume { .. }
            | Operator::ResumeThrow { .. }
            | Operator::Suspend { .. }
            | Operator::Switch { .. } => self.bail(),
            _ => {
                if !self.simple(op, arity, info)? {
                    self.bail();
                }
            }
        }
        Ok(())
    }

    /// Straight-line operators. Returns `false` to bail.
    fn simple(
        &mut self,
        op: &Operator<'_>,
        arity: Option<(u32, u32)>,
        info: &ModuleInfo,
    ) -> Result<bool, Error> {
        {
            {
                let Some(cur) = &mut self.cur else {
                    return Ok(true);
                };
                let a = &mut self.arena;
                match *op {
                    Operator::LocalGet { local_index } => {
                        let v = cur
                            .locals
                            .get(local_index as usize)
                            .copied()
                            .unwrap_or(UNKNOWN);
                        push(&mut cur.stack, v)?;
                    }
                    Operator::LocalSet { local_index } => {
                        let v = cur.pop();
                        if let Some(l) = cur.locals.get_mut(local_index as usize) {
                            *l = v;
                        }
                    }
                    Operator::LocalTee { local_index } => {
                        let v = cur.stack.last().copied().unwrap_or(UNKNOWN);
                        if let Some(l) = cur.locals.get_mut(local_index as usize) {
                            *l = v;
                        }
                    }
                    Operator::GlobalGet { global_index } => {
                        let v = match info.tracked_slot(global_index) {
                            Some(slot) => cur.globals.get(slot).copied().unwrap_or(UNKNOWN),
                            None => match info.globals.get(global_index as usize) {
                                Some(g) if !g.mutable => match g.init {
                                    Some(c) => a.mk(Node::Const(c))?,
                                    None => a.mk(Node::Global(global_index))?,
                                },
                                _ => UNKNOWN,
                            },
                        };
                        push(&mut cur.stack, v)?;
                    }
                    Operator::GlobalSet { global_index } => {
                        let v = cur.pop();
                        if let Some(slot) = info.tracked_slot(global_index)
                            && let Some(g) = cur.globals.get_mut(slot)
                        {
                            *g = v;
                        }
                    }
                    Operator::I32Const { value } => {
                        let v = a.mk(Node::Const(u64::from(value as u32)))?;
                        push(&mut cur.stack, v)?;
                    }
                    Operator::I64Const { value } => {
                        let v = a.mk(Node::Const(value as u64))?;
                        push(&mut cur.stack, v)?;
                    }
                    ref o if binop(o).is_some() => {
                        let op = binop(o).unwrap_or(Op::Add32);
                        let y = cur.pop();
                        let x = cur.pop();
                        let v = a.mk(Node::Bin(op, x, y))?;
                        push(&mut cur.stack, v)?;
                    }
                    ref o if unop(o).is_some() => {
                        let op = unop(o).unwrap_or(Op::Wrap);
                        let x = cur.pop();
                        let v = a.mk(Node::Un(op, x))?;
                        push(&mut cur.stack, v)?;
                    }
                    ref o if info.mem32 && load_kind(o).is_some() => {
                        let (memarg, width, signed, wide) = load_kind(o).unwrap_or_default();
                        let addr = cur.pop();
                        let v = load(a, cur, addr, memarg, width, signed, wide)?;
                        push(&mut cur.stack, v)?;
                    }
                    ref o if info.mem32 && store_kind(o).is_some() => {
                        let (memarg, width, wide) = store_kind(o).unwrap_or_default();
                        let value = cur.pop();
                        let addr = cur.pop();
                        store(a, cur, addr, memarg, width, wide, value)?;
                    }
                    ref o => {
                        let Some((pops, pushes)) = arity else {
                            return Ok(false);
                        };
                        for _ in 0..pops {
                            cur.pop();
                        }
                        for _ in 0..pushes {
                            push(&mut cur.stack, UNKNOWN)?;
                        }
                        if writes_memory(o) {
                            cur.forget_memory();
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// Records a call. `extra` operands (the table index or function
    /// reference) sit above the arguments.
    #[allow(clippy::too_many_arguments)]
    fn call(
        &mut self,
        func: u32,
        offset: usize,
        callee: Option<Callee>,
        direct: Option<u32>,
        extra: usize,
        p: usize,
        r: usize,
        changes: u64,
        info: &ModuleInfo,
        out: &mut Summaries,
    ) -> Result<(), Error> {
        // Recording a call copies its arguments into slices.
        self.extra = self.extra.saturating_add(1 + (p / 2) as u32);
        let mut args = Vec::new();
        let mut bytes = None;
        let analyzed = self.cur.is_some() && !self.opaque;
        let clean = self.cur.as_ref().is_some_and(|c| c.clean);
        let mut regions = Vec::new();
        if let Some(c) = &self.cur {
            regions
                .try_reserve(c.regions.len())
                .map_err(|_| Error::Oom)?;
            regions.extend_from_slice(&c.regions);
        }
        let is_import = matches!(callee, Some(Callee::Import(_)));
        let spec = match &callee {
            Some(Callee::Import(i)) => info
                .imports
                .get(*i as usize)
                .and_then(|im| wasi::lookup(&im.module, &im.name)),
            _ => None,
        };
        if let Some(cur) = &mut self.cur {
            for _ in 0..extra {
                cur.pop();
            }
            let first = cur.stack.len().saturating_sub(p);
            args.try_reserve(p.min(MAX_ARGS)).map_err(|_| Error::Oom)?;
            for &v in cur.stack.iter().skip(first).take(MAX_ARGS) {
                args.push(self.arena.slice(v)?);
            }
            if let Some((pi, li)) = spec.and_then(|s| s.path) {
                let ptr = cur.stack.get(first + usize::from(pi)).copied();
                let len = cur.stack.get(first + usize::from(li)).copied();
                if let (Some(ptr), Some(len)) = (ptr, len) {
                    bytes = path_bytes(&self.arena, cur, ptr, len)?;
                }
            }
        }
        if let Some(callee) = callee {
            push(
                &mut out.sites,
                RawSite {
                    func,
                    offset: offset as u32,
                    callee,
                    args: if analyzed { args } else { Vec::new() },
                    bytes,
                    clean,
                    regions,
                    analyzed,
                },
            )?;
        } else if let Some(callee) = direct {
            let mut globals = Vec::new();
            let mut clean = false;
            let mut edge_args = Vec::new();
            if let Some(cur) = &self.cur {
                let first = cur.stack.len().saturating_sub(p);
                edge_args
                    .try_reserve(p.min(MAX_ARGS))
                    .map_err(|_| Error::Oom)?;
                for &v in cur.stack.iter().skip(first).take(MAX_ARGS) {
                    edge_args.push(self.arena.slice(v)?);
                }
                for (slot, &g) in info.tracked.iter().enumerate() {
                    let v = cur.globals.get(slot).copied().unwrap_or(UNKNOWN);
                    push(&mut globals, (g, self.arena.slice(v)?))?;
                }
                clean = cur.clean;
            }
            push(
                &mut out.edges,
                Edge {
                    caller: func,
                    callee,
                    args: edge_args,
                    globals,
                    clean,
                    regions,
                },
            )?;
        }
        if let Some(cur) = &mut self.cur {
            // What the host writes, if the import's outputs are known and
            // their pointers are constants.
            let first = cur.stack.len().saturating_sub(p);
            let arg = |i: u8| {
                cur.stack
                    .get(first + usize::from(i))
                    .and_then(|&v| self.arena.konst(v))
                    .map(|v| v & 0xFFFF_FFFF)
            };
            let mut known = Vec::new();
            let mut unknown = !is_import;
            if let Some(f) = direct.filter(|_| !is_import) {
                // A defined callee writes what its summary says.
                match out.mem_of(f) {
                    Some(r) => {
                        unknown = false;
                        for &range in r {
                            push(&mut known, range)?;
                        }
                    }
                    None => unknown = true,
                }
            } else if !unknown {
                match wasi::writes(spec) {
                    None => unknown = true,
                    Some(outs) => {
                        for o in outs {
                            let range = match *o {
                                wasi::Out::Fixed { ptr, size } => {
                                    arg(ptr).map(|p| (p, p + u64::from(size)))
                                }
                                wasi::Out::Sized { ptr, len } => {
                                    arg(ptr).zip(arg(len)).map(|(p, l)| (p, p + l))
                                }
                            };
                            match range {
                                Some(r) => push(&mut known, r)?,
                                None => unknown = true,
                            }
                        }
                    }
                }
            }
            for _ in 0..p {
                cur.pop();
            }
            cur.log.clear();
            if unknown {
                cur.forget_memory();
            }
            for (s, e) in known {
                cur.wrote(s, e);
            }
            // Imports change no globals; other calls change what the
            // callee (transitively) may set.
            let to_import = direct.is_some_and(|f| f < info.num_imports());
            if !to_import {
                for (slot, g) in cur.globals.iter_mut().enumerate() {
                    if changes >> slot & 1 == 1 {
                        *g = UNKNOWN;
                    }
                }
            }
            for _ in 0..r {
                push(&mut cur.stack, UNKNOWN)?;
            }
        }
        Ok(())
    }
}

fn binop(op: &Operator<'_>) -> Option<Op> {
    Some(match op {
        Operator::I32Add => Op::Add32,
        Operator::I32Sub => Op::Sub32,
        Operator::I32Mul => Op::Mul32,
        Operator::I32And => Op::And32,
        Operator::I32Or => Op::Or32,
        Operator::I32Xor => Op::Xor32,
        Operator::I32Shl => Op::Shl32,
        Operator::I32ShrU => Op::ShrU32,
        Operator::I32ShrS => Op::ShrS32,
        Operator::I64Add => Op::Add64,
        Operator::I64Sub => Op::Sub64,
        Operator::I64Mul => Op::Mul64,
        Operator::I64And => Op::And64,
        Operator::I64Or => Op::Or64,
        Operator::I64Xor => Op::Xor64,
        Operator::I64Shl => Op::Shl64,
        Operator::I64ShrU => Op::ShrU64,
        Operator::I64ShrS => Op::ShrS64,
        _ => return None,
    })
}

fn unop(op: &Operator<'_>) -> Option<Op> {
    Some(match op {
        Operator::I32Eqz => Op::Eqz32,
        Operator::I64Eqz => Op::Eqz64,
        Operator::I32WrapI64 => Op::Wrap,
        Operator::I64ExtendI32U => Op::ExtendU,
        Operator::I64ExtendI32S => Op::ExtendS,
        _ => return None,
    })
}

/// `(offset, width, signed, wide)` of an integer load from memory 0.
fn load_kind(op: &Operator<'_>) -> Option<(u64, u8, bool, bool)> {
    let (m, w, s, d) = match op {
        Operator::I32Load { memarg } => (memarg, 4, false, false),
        Operator::I64Load { memarg } => (memarg, 8, false, true),
        Operator::I32Load8S { memarg } => (memarg, 1, true, false),
        Operator::I32Load8U { memarg } => (memarg, 1, false, false),
        Operator::I32Load16S { memarg } => (memarg, 2, true, false),
        Operator::I32Load16U { memarg } => (memarg, 2, false, false),
        Operator::I64Load8S { memarg } => (memarg, 1, true, true),
        Operator::I64Load8U { memarg } => (memarg, 1, false, true),
        Operator::I64Load16S { memarg } => (memarg, 2, true, true),
        Operator::I64Load16U { memarg } => (memarg, 2, false, true),
        Operator::I64Load32S { memarg } => (memarg, 4, true, true),
        Operator::I64Load32U { memarg } => (memarg, 4, false, true),
        _ => return None,
    };
    (m.memory == 0).then_some((m.offset, w, s, d))
}

/// `(offset, width, wide)` of an integer store to memory 0.
fn store_kind(op: &Operator<'_>) -> Option<(u64, u8, bool)> {
    let (m, w, d) = match op {
        Operator::I32Store { memarg } => (memarg, 4, false),
        Operator::I64Store { memarg } => (memarg, 8, true),
        Operator::I32Store8 { memarg } => (memarg, 1, false),
        Operator::I32Store16 { memarg } => (memarg, 2, false),
        Operator::I64Store8 { memarg } => (memarg, 1, true),
        Operator::I64Store16 { memarg } => (memarg, 2, true),
        Operator::I64Store32 { memarg } => (memarg, 4, true),
        _ => return None,
    };
    (m.memory == 0).then_some((m.offset, w, d))
}

fn mask(a: &mut Arena, v: Id, width: u8, wide: bool) -> Result<Id, Error> {
    let full = if wide { 8 } else { 4 };
    if width >= full {
        return Ok(v);
    }
    let m = a.mk(Node::Const((1u64 << (u32::from(width) * 8)) - 1))?;
    a.mk(Node::Bin(if wide { Op::And64 } else { Op::And32 }, v, m))
}

fn load(
    a: &mut Arena,
    cur: &State,
    addr: Id,
    off: u64,
    width: u8,
    signed: bool,
    wide: bool,
) -> Result<Id, Error> {
    let (base, k) = a.split(addr);
    if base != UNKNOWN
        && let Some(e) = cur
            .log
            .iter()
            .rev()
            .find(|e| e.k == k && e.off == off && e.width == width && a.eq(e.base, base))
    {
        let full = if wide { 8 } else { 4 };
        if signed && width < full {
            return Ok(UNKNOWN);
        }
        let v = match (e.wide, wide) {
            (true, false) => a.mk(Node::Un(Op::Wrap, e.value))?,
            (false, true) => a.mk(Node::Un(Op::ExtendU, e.value))?,
            _ => e.value,
        };
        return mask(a, v, width, wide);
    }
    let exact = cur.untouched(a, addr, off, Some(u64::from(width)));
    a.mk(Node::Load {
        addr,
        width,
        signed,
        wide,
        offset: off,
        exact,
    })
}

fn store(
    a: &mut Arena,
    cur: &mut State,
    addr: Id,
    off: u64,
    width: u8,
    wide: bool,
    value: Id,
) -> Result<(), Error> {
    match a.konst(addr) {
        Some(p) => {
            let start = (p & 0xFFFF_FFFF).saturating_add(off);
            cur.wrote(start, start.saturating_add(u64::from(width)));
        }
        None => cur.clean = false,
    }
    let (base, k) = a.split(addr);
    if base == UNKNOWN {
        cur.log.clear();
        return Ok(());
    }
    cur.log
        .retain(|e| a.eq(e.base, base) && disjoint(e, k, off, width));
    if cur.log.len() >= MAX_LOG {
        cur.log.remove(0);
    }
    let value = mask(a, value, width, wide)?;
    push(
        &mut cur.log,
        Stored {
            base,
            k,
            off,
            width,
            wide,
            value,
        },
    )
}

/// The path's bytes if every byte comes from a constant store in the log.
fn path_bytes(a: &Arena, cur: &State, ptr: Id, len: Id) -> Result<Option<Vec<u8>>, Error> {
    let Some(len) = a.konst(len).map(|l| l & 0xFFFF_FFFF) else {
        return Ok(None);
    };
    if len == 0 || len > MAX_PATH {
        return Ok(None);
    }
    let (base, k) = a.split(ptr);
    if base == UNKNOWN {
        return Ok(None);
    }
    let mut out = Vec::new();
    out.try_reserve(len as usize).map_err(|_| Error::Oom)?;
    for i in 0..len as i64 {
        let byte = cur.log.iter().rev().find_map(|e| {
            if !a.eq(e.base, base) {
                return None;
            }
            let rel = i64::from(e.k.wrapping_sub(k) as i32) + e.off as i64;
            let at = i - rel;
            if at < 0 || at >= i64::from(e.width) {
                return None;
            }
            let c = a.konst(e.value)?;
            Some((c >> (8 * at as u64)) as u8)
        });
        match byte {
            Some(b) => out.push(b),
            None => return Ok(None),
        }
    }
    Ok(Some(out))
}
