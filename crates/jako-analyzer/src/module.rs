// SPDX-License-Identifier: GPL-2.0-only
//! Module-level facts gathered from the non-code sections, and the module's
//! initial state as a slice [`Env`].

use alloc::string::String;
use alloc::vec::Vec;
use wasmparser::{
    CompositeInnerType, ConstExpr, DataKind, ElementItems, ExternalKind, Operator, Payload,
    TypeRef, ValType,
};

use crate::slice::Env;
use crate::{Error, push};

/// Mutable globals whose values the interpreter tracks (the shadow-stack
/// pointer is the one that matters in compiled code).
pub const MAX_TRACKED: usize = 8;

/// A function type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FnType {
    /// Parameter types.
    pub params: Vec<ValType>,
    /// Result types.
    pub results: Vec<ValType>,
}

/// An imported function.
#[derive(Debug, Clone)]
pub struct ImportFn {
    /// Module name.
    pub module: String,
    /// Field name.
    pub name: String,
    /// Type index.
    pub ty: u32,
}

/// A global.
#[derive(Debug, Clone, Copy)]
pub struct GlobalInfo {
    /// `mut`.
    pub mutable: bool,
    /// Initial value, if it is a constant expression the analyzer evaluates.
    pub init: Option<u64>,
}

/// An active data segment of memory 0.
#[derive(Debug, Clone, Copy)]
pub struct DataSeg {
    /// Memory address, `None` if not constant.
    pub offset: Option<u64>,
    /// Byte range of the segment's contents in the module.
    pub start: usize,
    /// Length.
    pub len: usize,
}

/// Facts about a module.
#[derive(Debug, Default)]
pub struct ModuleInfo {
    /// Types, `None` for non-function types.
    pub types: Vec<Option<FnType>>,
    /// The module declares a subtype (GC), so `call_indirect` matching by
    /// structural equality is not exact.
    pub subtyping: bool,
    /// Function imports, in function index order.
    pub imports: Vec<ImportFn>,
    /// Type index of every function, imports first.
    pub func_types: Vec<u32>,
    /// Every global, imports first.
    pub globals: Vec<GlobalInfo>,
    /// Indices of the tracked mutable globals.
    pub tracked: Vec<u32>,
    /// Functions whose reference escapes (tables, `ref.func`, exports).
    pub address_taken: Vec<bool>,
    /// Exported functions.
    pub exported: Vec<bool>,
    /// The start function.
    pub start: Option<u32>,
    /// The function exported as `_start` (a WASI command's entry point).
    pub start_export: Option<u32>,
    /// Memory 0 is a 32-bit memory defined by the module.
    pub mem32: bool,
    /// Memory 0 is imported (its contents outside data segments are unknown).
    pub mem_imported: bool,
    /// Initial size of memory 0 in bytes.
    pub mem_bytes: u64,
    /// Memory 0 has been seen.
    mem_seen: bool,
    /// Active segments for memory 0.
    pub data: Vec<DataSeg>,
}

impl ModuleInfo {
    /// Number of function imports.
    pub fn num_imports(&self) -> u32 {
        self.imports.len() as u32
    }

    /// The function type of function `f`.
    pub fn fn_type(&self, f: u32) -> Option<&FnType> {
        let ty = *self.func_types.get(f as usize)?;
        self.types.get(ty as usize)?.as_ref()
    }

    /// The function type at type index `ty`.
    pub fn type_at(&self, ty: u32) -> Option<&FnType> {
        self.types.get(ty as usize)?.as_ref()
    }

    /// True if `f` can be entered other than by a direct call.
    pub fn is_entry(&self, f: u32) -> bool {
        let i = f as usize;
        self.address_taken.get(i).copied().unwrap_or(true)
            || self.exported.get(i).copied().unwrap_or(true)
            || self.start == Some(f)
    }

    /// Imports an indirect call of type `ty` can reach.
    pub fn indirect_candidates(&self, ty: u32) -> Result<Vec<u32>, Error> {
        let want = self.type_at(ty);
        let mut out = Vec::new();
        for i in 0..self.num_imports() {
            if !self.address_taken.get(i as usize).copied().unwrap_or(true) {
                continue;
            }
            if self.subtyping || want.is_none() || self.fn_type(i) == want {
                push(&mut out, i)?;
            }
        }
        Ok(out)
    }

    /// Slot of a tracked global.
    pub fn tracked_slot(&self, g: u32) -> Option<usize> {
        self.tracked.iter().position(|&t| t == g)
    }

    fn mark(v: &mut Vec<bool>, i: u32) -> Result<(), Error> {
        let i = i as usize;
        if v.len() <= i {
            v.try_reserve(i + 1 - v.len()).map_err(|_| Error::Oom)?;
            v.resize(i + 1, false);
        }
        if let Some(b) = v.get_mut(i) {
            *b = true;
        }
        Ok(())
    }

    /// Evaluates a constant expression (`i32/i64.const`, `global.get` of a
    /// known immutable global, extended-const add/sub/mul), marking
    /// `ref.func` targets as address-taken.
    fn const_expr(&mut self, e: &ConstExpr<'_>) -> Result<Option<u64>, Error> {
        let mut stack: [u64; 8] = [0; 8];
        let mut sp = 0usize;
        let mut known = true;
        let mut r = e.get_operators_reader();
        while !r.eof() {
            let op = r.read().map_err(Error::invalid)?;
            let v = match op {
                Operator::I32Const { value } => Some(u64::from(value as u32)),
                Operator::I64Const { value } => Some(value as u64),
                Operator::GlobalGet { global_index } => self
                    .globals
                    .get(global_index as usize)
                    .filter(|g| !g.mutable)
                    .and_then(|g| g.init),
                Operator::RefFunc { function_index } => {
                    Self::mark(&mut self.address_taken, function_index)?;
                    None
                }
                Operator::I32Add
                | Operator::I32Sub
                | Operator::I32Mul
                | Operator::I64Add
                | Operator::I64Sub
                | Operator::I64Mul => {
                    sp = sp.saturating_sub(2);
                    let a = stack.get(sp).copied().unwrap_or(0);
                    let b = stack.get(sp + 1).copied().unwrap_or(0);
                    use crate::slice::Op;
                    let op = match op {
                        Operator::I32Add => Op::Add32,
                        Operator::I32Sub => Op::Sub32,
                        Operator::I32Mul => Op::Mul32,
                        Operator::I64Add => Op::Add64,
                        Operator::I64Sub => Op::Sub64,
                        _ => Op::Mul64,
                    };
                    Some(op.apply(a, b))
                }
                Operator::End => break,
                _ => None,
            };
            match v {
                Some(v) => {
                    if let Some(s) = stack.get_mut(sp) {
                        *s = v;
                    }
                }
                None => known = false,
            }
            sp += 1;
        }
        Ok(if known && sp == 1 {
            stack.first().copied()
        } else {
            None
        })
    }

    /// Records what a non-code payload says about the module.
    pub fn on_payload(&mut self, payload: &Payload<'_>) -> Result<(), Error> {
        match payload {
            Payload::TypeSection(r) => {
                for group in r.clone() {
                    let group = group.map_err(Error::invalid)?;
                    for st in group.types() {
                        if st.supertype_idx.is_some() || !st.is_final {
                            self.subtyping = true;
                        }
                        let ft = match &st.composite_type.inner {
                            CompositeInnerType::Func(f) => Some(FnType {
                                params: to_vec(f.params())?,
                                results: to_vec(f.results())?,
                            }),
                            _ => None,
                        };
                        push(&mut self.types, ft)?;
                    }
                }
            }
            Payload::ImportSection(r) => {
                for imp in r.clone() {
                    let imp = imp.map_err(Error::invalid)?;
                    match imp.ty {
                        TypeRef::Func(ty) => {
                            let module = copy_str(imp.module)?;
                            let name = copy_str(imp.name)?;
                            push(&mut self.imports, ImportFn { module, name, ty })?;
                            push(&mut self.func_types, ty)?;
                        }
                        TypeRef::Global(g) => {
                            let info = GlobalInfo {
                                mutable: g.mutable,
                                init: None,
                            };
                            push(&mut self.globals, info)?;
                        }
                        TypeRef::Memory(m) if !self.mem_seen => {
                            self.mem_seen = true;
                            self.mem_imported = true;
                            self.mem32 = !m.memory64;
                            self.mem_bytes = mem_bytes(m.initial, m.page_size_log2);
                        }
                        _ => {}
                    }
                }
            }
            Payload::FunctionSection(r) => {
                for ty in r.clone() {
                    push(&mut self.func_types, ty.map_err(Error::invalid)?)?;
                }
            }
            Payload::MemorySection(r) => {
                for m in r.clone() {
                    let m = m.map_err(Error::invalid)?;
                    if !self.mem_seen {
                        self.mem_seen = true;
                        self.mem32 = !m.memory64;
                        self.mem_bytes = mem_bytes(m.initial, m.page_size_log2);
                    }
                }
            }
            Payload::GlobalSection(r) => {
                for g in r.clone() {
                    let g = g.map_err(Error::invalid)?;
                    let init = self.const_expr(&g.init_expr)?;
                    let index = self.globals.len() as u32;
                    push(
                        &mut self.globals,
                        GlobalInfo {
                            mutable: g.ty.mutable,
                            init,
                        },
                    )?;
                    if g.ty.mutable
                        && self.tracked.len() < MAX_TRACKED
                        && matches!(g.ty.content_type, ValType::I32 | ValType::I64)
                    {
                        push(&mut self.tracked, index)?;
                    }
                }
            }
            Payload::ExportSection(r) => {
                for e in r.clone() {
                    let e = e.map_err(Error::invalid)?;
                    if e.kind == ExternalKind::Func {
                        if e.name == "_start" {
                            self.start_export = Some(e.index);
                        }
                        Self::mark(&mut self.exported, e.index)?;
                        // An exported function can be the target of `ref.func`.
                        Self::mark(&mut self.address_taken, e.index)?;
                    }
                }
            }
            Payload::StartSection { func, .. } => self.start = Some(*func),
            Payload::ElementSection(r) => {
                for el in r.clone() {
                    let el = el.map_err(Error::invalid)?;
                    match el.items {
                        ElementItems::Functions(fs) => {
                            for f in fs {
                                Self::mark(&mut self.address_taken, f.map_err(Error::invalid)?)?;
                            }
                        }
                        ElementItems::Expressions(_, es) => {
                            for e in es {
                                self.const_expr(&e.map_err(Error::invalid)?)?;
                            }
                        }
                    }
                }
            }
            Payload::DataSection(r) => {
                for d in r.clone() {
                    let d = d.map_err(Error::invalid)?;
                    if let DataKind::Active {
                        memory_index: 0,
                        offset_expr,
                    } = &d.kind
                    {
                        let offset = self.const_expr(offset_expr)?;
                        let start = d.range.end.saturating_sub(d.data.len());
                        push(
                            &mut self.data,
                            DataSeg {
                                offset,
                                start,
                                len: d.data.len(),
                            },
                        )?;
                    }
                }
            }
            Payload::CodeSectionStart { .. } => {
                let n = self.func_types.len();
                for v in [&mut self.address_taken, &mut self.exported] {
                    if v.len() < n {
                        v.try_reserve(n - v.len()).map_err(|_| Error::Oom)?;
                        v.resize(n, false);
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn mem_bytes(pages: u64, page_size_log2: Option<u32>) -> u64 {
    pages.saturating_mul(1u64 << page_size_log2.unwrap_or(16).min(16))
}

fn to_vec(v: &[ValType]) -> Result<Vec<ValType>, Error> {
    let mut out = Vec::new();
    out.try_reserve(v.len()).map_err(|_| Error::Oom)?;
    out.extend_from_slice(v);
    Ok(out)
}

fn copy_str(s: &str) -> Result<String, Error> {
    let mut out = String::new();
    out.try_reserve(s.len()).map_err(|_| Error::Oom)?;
    out.push_str(s);
    Ok(out)
}

/// The module's state right after instantiation, before any code runs:
/// - globals hold their initial values;
/// - memory 0 holds its active data segments, and zeros elsewhere.
///
/// Slices rooted at `_start` evaluate against it, so long as there is no
/// start function, which would run first.
#[derive(Debug, Clone, Copy)]
pub struct InitialState<'a> {
    module: &'a [u8],
    info: &'a ModuleInfo,
}

impl<'a> InitialState<'a> {
    /// The initial state of `module`, described by `info`.
    pub fn new(module: &'a [u8], info: &'a ModuleInfo) -> Self {
        Self { module, info }
    }

    fn byte(&self, addr: u64) -> Option<u8> {
        let mut v = if self.info.mem_imported {
            None
        } else {
            Some(0)
        };
        for seg in &self.info.data {
            let off = seg.offset?;
            if addr >= off && addr - off < seg.len as u64 {
                let i = seg.start.checked_add(usize::try_from(addr - off).ok()?)?;
                v = Some(*self.module.get(i)?);
            }
        }
        v
    }
}

impl Env for InitialState<'_> {
    fn global(&self, index: u32) -> Option<u64> {
        self.info.globals.get(index as usize)?.init
    }

    fn load(&self, addr: u64, width: u8) -> Option<u64> {
        if !self.info.mem32 || addr.checked_add(u64::from(width))? > self.info.mem_bytes {
            return None;
        }
        let mut v = 0u64;
        for i in (0..u64::from(width)).rev() {
            v = (v << 8) | u64::from(self.byte(addr + i)?);
        }
        Some(v)
    }
}
