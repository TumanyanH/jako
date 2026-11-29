// SPDX-License-Identifier: GPL-2.0-only
//! Interprocedural resolution: calling contexts, classes and path slices of
//! each syscall site.
//!
//! A site's argument slices are in terms of its function's entry state.
//! They are rewritten across direct call edges ([`Slice::substitute`]),
//! callers first in module order, to at most `max_depth` levels and
//! `max_contexts` contexts. Each context is **rooted** at a function the
//! slices are in terms of:
//! - an entry: exported, address-taken, or the start function;
//! - a function past which nothing more can be resolved.
//!
//! A context cut off by a limit is unresolved: only the arguments that are
//! constants in the site's own function are known.
//!
//! The site's class is the most conservative over its contexts (or the
//! unknown-arguments class if it has none). The class is refined only
//! from arguments that are constants on every context, so a limit can
//! make a class more conservative but never cheaper.

use alloc::vec::Vec;
use jako_intent_graph::OpClass;

use crate::func::{Callee, Edge, RawSite};
use crate::manifest::{Context, Path, Site, Target};
use crate::module::ModuleInfo;
use crate::slice::{Slice, Tok};
use crate::wasi::{self, Spec};
use crate::{Config, Error, push};

/// Call edges grouped by callee.
#[derive(Debug, Default)]
pub struct Callers {
    idx: Vec<u32>,
    start: Vec<u32>,
}

impl Callers {
    /// Groups `edges` by callee.
    pub fn new(edges: &[Edge], nfuncs: usize) -> Result<Self, Error> {
        let mut start = Vec::new();
        start.try_reserve(nfuncs + 1).map_err(|_| Error::Oom)?;
        start.resize(nfuncs + 1, 0u32);
        for e in edges {
            if let Some(c) = start.get_mut(e.callee as usize + 1) {
                *c += 1;
            }
        }
        for i in 1..start.len() {
            let prev = start.get(i - 1).copied().unwrap_or(0);
            if let Some(c) = start.get_mut(i) {
                *c += prev;
            }
        }
        let mut fill = start.clone();
        let mut idx = Vec::new();
        idx.try_reserve(edges.len()).map_err(|_| Error::Oom)?;
        idx.resize(edges.len(), 0u32);
        for (i, e) in edges.iter().enumerate() {
            if let Some(pos) = fill.get_mut(e.callee as usize)
                && let Some(slot) = idx.get_mut(*pos as usize)
            {
                *slot = i as u32;
                *pos += 1;
            }
        }
        Ok(Self { idx, start })
    }

    /// Indices of the edges into `f`, in module order.
    pub fn of(&self, f: u32) -> &[u32] {
        let lo = self.start.get(f as usize).copied().unwrap_or(0) as usize;
        let hi = self.start.get(f as usize + 1).copied().unwrap_or(0) as usize;
        self.idx.get(lo..hi).unwrap_or(&[])
    }
}

fn specs(info: &ModuleInfo, callee: &Callee) -> Result<Vec<Option<&'static Spec>>, Error> {
    let mut out = Vec::new();
    let one = |i: u32| {
        info.imports
            .get(i as usize)
            .and_then(|im| wasi::lookup(&im.module, &im.name))
    };
    match callee {
        Callee::Import(i) => push(&mut out, one(*i))?,
        Callee::Indirect(c) => {
            for &i in c {
                push(&mut out, one(i))?;
            }
        }
    }
    Ok(out)
}

/// Argument indices any target's refinement or path needs.
fn interesting(specs: &[Option<&'static Spec>]) -> u64 {
    let mut bits = 0u64;
    for s in specs {
        for &i in wasi::refine_args(*s) {
            bits |= 1 << i;
        }
        if let Some((p, l)) = s.and_then(|s| s.path) {
            bits |= (1 << p) | (1 << l);
        }
    }
    bits
}

fn needs_caller(args: &[Option<Slice>]) -> bool {
    args.iter().flatten().any(|s| {
        s.toks
            .iter()
            .any(|t| matches!(t, Tok::Param(_) | Tok::Global(_) | Tok::Load { .. }))
    })
}

fn clone_args(args: &[Option<Slice>]) -> Result<Vec<Option<Slice>>, Error> {
    let mut out = Vec::new();
    out.try_reserve(args.len()).map_err(|_| Error::Oom)?;
    out.extend(args.iter().cloned());
    Ok(out)
}

struct Item {
    func: u32,
    args: Vec<Option<Slice>>,
    depth: u8,
    /// No unknown-address write from this function's entry to the site.
    clean: bool,
    /// Constant ranges written from this function's entry to the site.
    regions: Vec<(u64, u64)>,
}

/// Resolves one site. Also returns the work done, in units.
pub fn resolve(
    site: &RawSite,
    info: &ModuleInfo,
    edges: &[Edge],
    callers: &Callers,
    cfg: &Config,
) -> Result<(Site, u32), Error> {
    let specs = specs(info, &site.callee)?;
    let target = match &site.callee {
        Callee::Import(i) => Target::Import(*i),
        Callee::Indirect(c) => Target::Indirect(clone_u32(c)?),
    };
    let unknown_class = specs
        .iter()
        .map(|s| wasi::refine(*s, &[]))
        .max()
        .unwrap_or(OpClass::EffectfulSkip);
    if !site.analyzed {
        return Ok((
            Site {
                func: site.func,
                offset: site.offset,
                target,
                class: unknown_class,
                analyzed: false,
                contexts: Vec::new(),
            },
            1,
        ));
    }
    let mut cost = 1u32;
    let want = interesting(&specs);
    let mut args = Vec::new();
    args.try_reserve(site.args.len()).map_err(|_| Error::Oom)?;
    for (i, a) in site.args.iter().enumerate() {
        args.push(if i < 64 && want >> i & 1 == 1 {
            a.clone()
        } else {
            None
        });
    }

    // Constants in the site's own function hold on every context, including
    // one cut off by a limit.
    let mut site_consts = Vec::new();
    site_consts
        .try_reserve(args.len())
        .map_err(|_| Error::Oom)?;
    site_consts.extend(
        args.iter()
            .map(|a| a.as_ref().filter(|s| s.is_const()).cloned()),
    );

    type Ctx = (Option<u32>, Vec<Option<Slice>>, bool, Vec<(u64, u64)>);
    let mut ctxs: Vec<Ctx> = Vec::new();
    let add = |ctxs: &mut Vec<Ctx>,
               root: Option<u32>,
               args: Vec<Option<Slice>>,
               clean: bool,
               regions: Vec<(u64, u64)>|
     -> Result<(), Error> {
        if !ctxs
            .iter()
            .any(|(r, a, c, g)| *r == root && *a == args && *c == clean && *g == regions)
        {
            push(ctxs, (root, args, clean, regions))?;
        }
        Ok(())
    };
    let mut work = Vec::new();
    push(
        &mut work,
        Item {
            func: site.func,
            args,
            depth: 0,
            clean: site.clean,
            regions: clone_ranges(&site.regions)?,
        },
    )?;
    let mut cut = false;
    while let Some(it) = work.pop() {
        cost = cost.saturating_add(1 + it.args.len() as u32);
        if ctxs.len() >= cfg.max_contexts || work.len() > 4 * cfg.max_contexts {
            cut = true;
            break;
        }
        let cs = callers.of(it.func);
        if info.is_entry(it.func) {
            add(
                &mut ctxs,
                Some(it.func),
                clone_args(&it.args)?,
                it.clean,
                clone_ranges(&it.regions)?,
            )?;
        }
        if cs.is_empty() {
            continue;
        }
        if !needs_caller(&it.args) {
            add(&mut ctxs, Some(it.func), it.args, it.clean, it.regions)?;
            continue;
        }
        if it.depth >= cfg.max_depth {
            cut = true;
            continue;
        }
        // More callers than contexts can be kept: cut instead of expanding.
        let room = (4 * cfg.max_contexts).saturating_sub(work.len());
        if cs.len() > room {
            cut = true;
            continue;
        }
        for &e in cs.iter().rev() {
            let Some(e) = edges.get(e as usize) else {
                continue;
            };
            cost = cost.saturating_add(1 + it.args.len() as u32);
            let mut next = Vec::new();
            next.try_reserve(it.args.len()).map_err(|_| Error::Oom)?;
            for a in &it.args {
                next.push(a.as_ref().and_then(|s| {
                    s.substitute(&e.args, &e.globals, e.clean && e.regions.is_empty())
                }));
            }
            push(
                &mut work,
                Item {
                    func: e.caller,
                    args: next,
                    depth: it.depth + 1,
                    clean: it.clean && e.clean,
                    regions: union(&it.regions, &e.regions)?,
                },
            )?;
        }
    }
    if cut {
        add(&mut ctxs, None, site_consts, false, Vec::new())?;
    }

    // Class: the most conservative over contexts and targets.
    let mut class = if ctxs.is_empty() {
        unknown_class
    } else {
        OpClass::Pure
    };
    for (_, a, _, _) in &ctxs {
        let mut consts = Vec::new();
        consts.try_reserve(a.len()).map_err(|_| Error::Oom)?;
        consts.extend(a.iter().map(|s| s.as_ref().and_then(Slice::const_value)));
        for s in &specs {
            class = class.max(wasi::refine(*s, &consts));
        }
    }

    // Paths, for a direct call to an import that takes one.
    let path_idx = match (&site.callee, specs.first()) {
        (Callee::Import(_), Some(Some(s))) => s.path,
        _ => None,
    };
    let mut contexts = Vec::new();
    for (root, a, clean, regions) in ctxs {
        let path = match path_idx {
            Some(_) if root.is_none() => None,
            Some(_) if site.bytes.is_some() => {
                let mut b = Vec::new();
                let src = site.bytes.as_deref().unwrap_or(&[]);
                b.try_reserve(src.len()).map_err(|_| Error::Oom)?;
                b.extend_from_slice(src);
                Some(Path::Bytes(b))
            }
            Some((p, l)) => match (
                a.get(usize::from(p)).cloned().flatten(),
                a.get(usize::from(l)).cloned().flatten(),
            ) {
                (Some(ptr), Some(len)) => {
                    let exact = clean && avoids(&ptr, &len, &regions);
                    Some(Path::Mem { ptr, len, exact })
                }
                _ => None,
            },
            None => None,
        };
        let c = Context { root, path };
        if !contexts.contains(&c) {
            push(&mut contexts, c)?;
        }
    }
    Ok((
        Site {
            func: site.func,
            offset: site.offset,
            target,
            class,
            analyzed: true,
            contexts,
        },
        cost,
    ))
}

/// True if the path's bytes avoid every written range: checked exactly when
/// the address and length are constants, otherwise only if nothing was
/// written.
fn avoids(ptr: &Slice, len: &Slice, regions: &[(u64, u64)]) -> bool {
    match (ptr.const_value(), len.const_value()) {
        (Some(p), Some(l)) => {
            let start = p & 0xFFFF_FFFF;
            let end = start.saturating_add(l & 0xFFFF_FFFF);
            regions.iter().all(|&(s, e)| end <= s || start >= e)
        }
        _ => regions.is_empty(),
    }
}

fn clone_ranges(v: &[(u64, u64)]) -> Result<Vec<(u64, u64)>, Error> {
    let mut out = Vec::new();
    out.try_reserve(v.len()).map_err(|_| Error::Oom)?;
    out.extend_from_slice(v);
    Ok(out)
}

fn union(a: &[(u64, u64)], b: &[(u64, u64)]) -> Result<Vec<(u64, u64)>, Error> {
    let mut out = clone_ranges(a)?;
    for r in b {
        if !out.contains(r) {
            push(&mut out, *r)?;
        }
    }
    Ok(out)
}

fn clone_u32(v: &[u32]) -> Result<Vec<u32>, Error> {
    let mut out = Vec::new();
    out.try_reserve(v.len()).map_err(|_| Error::Oom)?;
    out.extend_from_slice(v);
    Ok(out)
}
