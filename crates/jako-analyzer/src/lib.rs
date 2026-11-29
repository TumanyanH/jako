// SPDX-License-Identifier: GPL-2.0-only
//! Install-time WebAssembly analyzer: syscall-site discovery, effect
//! classification and program-slice extraction (ARCHITECTURE §11,
//! ADR-0019).
//!
//! An [`Analyzer`] turns a module into a [`Manifest`]:
//! 1. hash the module (SHA-256: the manifest's key);
//! 2. parse and validate it with `wasmparser`, collecting module facts;
//! 3. prescan every function: what each loop writes, and which tracked
//!    globals (the shadow-stack pointer) each function may change,
//!    transitively;
//! 4. interpret each function ([`func`]): find every syscall site and
//!    backward-slice its arguments;
//! 5. resolve each site across call edges ([`resolve`]): calling contexts,
//!    class, path slices.
//!
//! The work is split into small units. [`Analyzer::run`] stops at the first
//! check after a time budget expires, and a later call resumes where it
//! stopped. The result does not depend on where the pauses fell.
//! [`Analyzer::manifest`] can be called at any time after hashing, and
//! returns a partial, conservative manifest until the analysis finishes.
//!
//! The crate is `no_std` and builds for wasm32: on Jako it runs as a
//! user-space service (OPEN-03), so untrusted modules are never parsed in
//! ring 0.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod func;
pub mod manifest;
pub mod module;
pub mod resolve;
pub mod slice;
pub mod wasi;

#[cfg(test)]
mod tests;

use alloc::boxed::Box;
use alloc::vec::Vec;
use sha2::{Digest, Sha256};
use wasmparser::{BinaryReaderError, Chunk, Parser, Payload, ValidPayload, Validator};

pub use jako_intent_graph::OpClass;
pub use manifest::{Context, DecodeError, Import, Manifest, Path, Site, Target};
pub use module::{InitialState, ModuleInfo};
pub use slice::{Env, Slice, Tok};

/// Analysis limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Work units (operators, payloads, sites) between clock checks.
    pub check_every: u32,
    /// Most calling contexts per site.
    pub max_contexts: usize,
    /// Deepest call chain followed back from a site.
    pub max_depth: u8,
    /// Functions with more locals are not interpreted (sites are still found).
    pub max_locals: usize,
    /// Expression nodes per function.
    pub max_nodes: usize,
    /// Bytes hashed per work unit (about one operator's worth of work).
    pub hash_chunk: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            check_every: 256,
            max_contexts: 16,
            max_depth: 8,
            max_locals: 4096,
            max_nodes: 1 << 16,
            hash_chunk: 64,
        }
    }
}

/// A monotonic clock.
pub trait Clock {
    /// Nanoseconds since an arbitrary origin.
    fn now_ns(&mut self) -> u64;
}

/// Why analysis failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The module is not valid WebAssembly; the byte offset of the problem.
    Invalid {
        /// Offset in the module.
        offset: usize,
    },
    /// Allocation failed.
    Oom,
    /// The module has a feature the analyzer does not handle (components).
    Unsupported,
    /// No manifest yet: the module is still being hashed.
    NotReady,
    /// The manifest exceeds the format's limits.
    TooLarge,
    /// A bug in the analyzer's state machine.
    Internal,
}

impl Error {
    fn invalid(e: BinaryReaderError) -> Self {
        Error::Invalid { offset: e.offset() }
    }
}

/// How a run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// The manifest is complete.
    Done,
    /// The budget ran out; call again to continue.
    Paused,
}

/// Fallible `Vec::push`.
pub(crate) fn push<T>(v: &mut Vec<T>, x: T) -> Result<(), Error> {
    v.try_reserve(1).map_err(|_| Error::Oom)?;
    v.push(x);
    Ok(())
}

/// SHA-256 of `bytes`.
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

enum Phase<'a> {
    Hash {
        pos: usize,
        h: Box<Sha256>,
    },
    /// Parsing sections; each function body is prescanned as it arrives.
    Parse,
    Prescan(Box<func::FuncJob<'a>>),
    /// All bodies prescanned: compute the global-effects closure.
    Effects,
    Interp {
        next: usize,
    },
    Resolve {
        next: usize,
    },
    Done,
}

/// A resumable analysis of one module.
pub struct Analyzer<'a> {
    module: &'a [u8],
    cfg: Config,
    phase: Phase<'a>,
    hash: Option<[u8; 32]>,
    parser: Parser,
    offset: usize,
    validator: Validator,
    info: ModuleInfo,
    out: func::Summaries,
    jobs: Vec<func::FuncJob<'a>>,
    /// Job indices, callees first.
    order: Vec<usize>,
    effects: func::Effects,
    next_func: u32,
    funcs_total: u32,
    funcs_done: u32,
    callers: Option<resolve::Callers>,
    resolved: Vec<Site>,
    units: u64,
    failed: Option<Error>,
}

impl core::fmt::Debug for Analyzer<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Analyzer")
            .field("module_len", &self.module.len())
            .field("units", &self.units)
            .field("funcs_done", &self.funcs_done)
            .finish_non_exhaustive()
    }
}

impl<'a> Analyzer<'a> {
    /// Starts analysing `module`. No work happens until [`Self::run`] or
    /// [`Self::step`].
    pub fn new(module: &'a [u8], cfg: Config) -> Self {
        Self {
            module,
            cfg,
            phase: Phase::Hash {
                pos: 0,
                h: Box::new(Sha256::new()),
            },
            hash: None,
            parser: Parser::new(0),
            offset: 0,
            validator: Validator::new(),
            info: ModuleInfo::default(),
            out: func::Summaries::default(),
            jobs: Vec::new(),
            order: Vec::new(),
            effects: func::Effects::default(),
            next_func: 0,
            funcs_total: 0,
            funcs_done: 0,
            callers: None,
            resolved: Vec::new(),
            units: 0,
            failed: None,
        }
    }

    /// Works until done, or until `budget_ns` has passed on `clock`.
    ///
    /// The clock is read every [`Config::check_every`] units, so the
    /// overshoot is at most one quantum of work. A quantum is a few hundred
    /// operators, or one non-code section.
    pub fn run(&mut self, clock: &mut impl Clock, budget_ns: u64) -> Result<Progress, Error> {
        let deadline = clock.now_ns().saturating_add(budget_ns);
        loop {
            if self.step(self.cfg.check_every)? == Progress::Done {
                return Ok(Progress::Done);
            }
            if clock.now_ns() >= deadline {
                return Ok(Progress::Paused);
            }
        }
    }

    /// Runs up to `units` work units.
    pub fn step(&mut self, units: u32) -> Result<Progress, Error> {
        if let Some(e) = self.failed {
            return Err(e);
        }
        let mut budget = units.max(1);
        let r = self.work(&mut budget);
        self.units += u64::from(units.max(1) - budget);
        match r {
            Ok(p) => Ok(p),
            Err(e) => {
                self.failed = Some(e);
                Err(e)
            }
        }
    }

    /// Work units done so far.
    pub fn units(&self) -> u64 {
        self.units
    }

    /// True once the manifest is complete.
    pub fn is_done(&self) -> bool {
        matches!(self.phase, Phase::Done)
    }

    /// Module facts gathered so far.
    pub fn info(&self) -> &ModuleInfo {
        &self.info
    }

    /// The module's initial state, for evaluating slices rooted at `_start`.
    pub fn initial_state(&self) -> InitialState<'_> {
        InitialState::new(self.module, &self.info)
    }

    fn work(&mut self, budget: &mut u32) -> Result<Progress, Error> {
        while *budget > 0 {
            match &mut self.phase {
                Phase::Hash { pos, h } => {
                    let end = pos
                        .saturating_add(self.cfg.hash_chunk.max(1))
                        .min(self.module.len());
                    h.update(self.module.get(*pos..end).unwrap_or(&[]));
                    *pos = end;
                    *budget -= 1;
                    if end == self.module.len() {
                        let h = core::mem::replace(h, Box::new(Sha256::new()));
                        self.hash = Some((*h).finalize().into());
                        self.phase = Phase::Parse;
                    }
                }
                Phase::Parse => {
                    // A section is parsed and validated whole: charge for its size.
                    let consumed = self.parse_one()?;
                    let cost = 1 + u32::try_from(consumed / 64).unwrap_or(u32::MAX);
                    *budget = budget.saturating_sub(cost);
                }
                Phase::Prescan(job) => {
                    if job.prescan(budget, &self.info)? {
                        let Phase::Prescan(job) = core::mem::replace(&mut self.phase, Phase::Parse)
                        else {
                            return Err(Error::Internal);
                        };
                        push(&mut self.jobs, *job)?;
                    }
                }
                Phase::Effects => {
                    let edges: usize = self.jobs.iter().map(|j| j.summary().1.len()).sum();
                    let cost = 1 + u32::try_from((self.jobs.len() + edges) / 4).unwrap_or(u32::MAX);
                    *budget = budget.saturating_sub(cost);
                    let mut sums = Vec::new();
                    sums.try_reserve(self.jobs.len()).map_err(|_| Error::Oom)?;
                    sums.extend(self.jobs.iter().map(func::FuncJob::summary));
                    self.effects = func::Effects::compute(&self.info, &sums)?;
                    self.order = func::bottom_up(self.info.num_imports(), &sums)?;
                    self.phase = Phase::Interp { next: 0 };
                }
                Phase::Interp { next } => {
                    let Some(job) = self.order.get(*next).and_then(|&j| self.jobs.get_mut(j))
                    else {
                        self.jobs = Vec::new();
                        // Sites and edges were found callees-first; the
                        // manifest lists sites in module order.
                        self.out.sites.sort_by_key(|s| s.offset);
                        self.phase = Phase::Resolve { next: 0 };
                        continue;
                    };
                    if job.interpret(budget, &self.info, &self.cfg, &self.effects, &mut self.out)? {
                        self.funcs_done += 1;
                        *next += 1;
                    }
                }
                Phase::Resolve { next } => {
                    *budget -= 1;
                    let Some(callers) = &self.callers else {
                        self.callers = Some(resolve::Callers::new(
                            &self.out.edges,
                            self.info.func_types.len(),
                        )?);
                        continue;
                    };
                    let Some(site) = self.out.sites.get(*next) else {
                        self.phase = Phase::Done;
                        return Ok(Progress::Done);
                    };
                    let (s, cost) =
                        resolve::resolve(site, &self.info, &self.out.edges, callers, &self.cfg)?;
                    *budget = budget.saturating_sub(cost);
                    push(&mut self.resolved, s)?;
                    *next += 1;
                }
                Phase::Done => return Ok(Progress::Done),
            }
        }
        Ok(if self.is_done() {
            Progress::Done
        } else {
            Progress::Paused
        })
    }

    /// Parses one payload. Returns the bytes consumed.
    fn parse_one(&mut self) -> Result<usize, Error> {
        let data = self.module.get(self.offset..).unwrap_or(&[]);
        let (consumed, payload) = match self.parser.parse(data, true).map_err(Error::invalid)? {
            Chunk::Parsed { consumed, payload } => (consumed, payload),
            Chunk::NeedMoreData(_) => {
                return Err(Error::Invalid {
                    offset: self.module.len(),
                });
            }
        };
        self.offset += consumed;
        let valid = self.validator.payload(&payload).map_err(Error::invalid)?;
        self.info.on_payload(&payload)?;
        if let Payload::CodeSectionStart { count, .. } = payload {
            self.funcs_total = count;
        }
        match valid {
            ValidPayload::Ok => {}
            ValidPayload::Func(fv, body) => {
                let func = self.info.num_imports() + self.next_func;
                self.next_func += 1;
                let job = func::FuncJob::new(func, body, fv, &self.info, &self.cfg)?;
                self.phase = Phase::Prescan(Box::new(job));
            }
            ValidPayload::End(_) => self.phase = Phase::Effects,
            ValidPayload::Parser(_) => return Err(Error::Unsupported),
        }
        Ok(consumed)
    }

    /// The manifest so far. Before the analysis finishes it is partial:
    /// - sites found so far are listed, all with the unknown-arguments
    ///   class;
    /// - `complete` is false.
    pub fn manifest(&self) -> Result<Manifest, Error> {
        let module_hash = self.hash.ok_or(Error::NotReady)?;
        let mut imports = Vec::new();
        imports
            .try_reserve(self.info.imports.len())
            .map_err(|_| Error::Oom)?;
        for im in &self.info.imports {
            let class = wasi::base_class(wasi::lookup(&im.module, &im.name));
            imports.push(Import {
                module: im.module.clone(),
                name: im.name.clone(),
                class,
            });
        }
        let mut sites = Vec::new();
        sites
            .try_reserve(self.out.sites.len())
            .map_err(|_| Error::Oom)?;
        let resolving = matches!(self.phase, Phase::Resolve { .. } | Phase::Done);
        for (i, raw) in self.out.sites.iter().enumerate() {
            match self.resolved.get(i).filter(|_| resolving) {
                Some(s) => sites.push(s.clone()),
                None => {
                    // Conservative stand-in until resolution reaches it.
                    let unanalyzed = func::RawSite {
                        func: raw.func,
                        offset: raw.offset,
                        callee: raw.callee.clone(),
                        args: Vec::new(),
                        bytes: None,
                        clean: false,
                        regions: Vec::new(),
                        analyzed: false,
                    };
                    let empty = resolve::Callers::default();
                    sites
                        .push(resolve::resolve(&unanalyzed, &self.info, &[], &empty, &self.cfg)?.0);
                }
            }
        }
        // Before resolution, sites are in interpretation order.
        sites.sort_by_key(|s| s.offset);
        let complete = self.is_done();
        Ok(Manifest {
            module_hash,
            module_len: self.module.len() as u64,
            complete,
            funcs_total: self.funcs_total,
            funcs_done: if complete {
                self.funcs_total
            } else {
                self.funcs_done
            },
            imports,
            sites,
        })
    }
}

/// Analyzes `module` to completion, with no time limit.
pub fn analyze(module: &[u8], cfg: Config) -> Result<Manifest, Error> {
    let mut a = Analyzer::new(module, cfg);
    while a.step(u32::MAX)? != Progress::Done {}
    a.manifest()
}
