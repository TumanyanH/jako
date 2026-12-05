// SPDX-License-Identifier: GPL-2.0-only
//! Runtime behavior learner (ARCHITECTURE §11): trace ingest, path
//! templating, episode segmentation, per-trigger counters and first- and
//! second-order Markov predictors, with decay and hard memory caps.
//!
//! # Model
//!
//! Each app gets an [`AppModel`]. Operations are reduced to *templates*
//! (`(OpKind, templated path)`, see [`template`]) and interned as nodes.
//! A run of the same template is collapsed to one occurrence.
//!
//! An **episode** starts at a trigger event, or after an idle gap longer
//! than [`Config::idle_gap_ns`] (trigger [`Trigger::IdleResume`]). Within
//! an episode the model counts:
//!
//! - **per-trigger counters**: which operation starts an episode of each trigger;
//! - **first order**: which operation follows each operation;
//! - **second order**: which operation follows each pair;
//! - **frequency**: how often each operation occurs at all.
//!
//! Prediction backs off from second order (if the pair has enough
//! support) to first order (or the trigger counters at an episode start)
//! to frequency, filling up to `k` distinct candidates.
//!
//! # Bounds
//!
//! - Every row holds at most [`table::MAX_SUCC`] successors (Space-Saving
//!   replacement), so a row never allocates.
//! - Weights are integers. Every [`Config::decay_every`] episodes they are
//!   multiplied by `decay_num / decay_den`, and entries that reach zero go.
//! - After every event, each model is brought under [`Config::app_cap`]
//!   and the whole learner under [`Config::global_cap`], evicting the
//!   least recently used app first. Vectors grow by at most a quarter of
//!   their size at a time, so the cap holds at every event boundary.
//! - All allocation is fallible ([`Oom`]); nothing panics.
#![no_std]
#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

extern crate alloc;

pub mod eval;
pub mod fixture;
mod model;
pub mod table;
pub mod template;

use alloc::vec::Vec;

pub use jako_intent_graph::{AppId, IntentGraph, NodeId, OpKind, Trigger};
pub use model::AppModel;

/// An allocation failed or a hard size limit was hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Oom;

/// Weight added per observation. Weights are fixed point, so decay has
/// resolution below one observation.
pub const INC: u32 = 16;

/// Makes room for `extra` more elements, growing by at most a quarter of
/// the current capacity (at least 4), so a single push never doubles a
/// large vector past the memory cap.
pub(crate) fn grow_for<T>(v: &mut Vec<T>, extra: usize) -> Result<(), Oom> {
    if v.capacity() - v.len() >= extra {
        return Ok(());
    }
    let step = extra.max(v.capacity() / 4).max(4);
    v.try_reserve_exact(step).map_err(|_| Oom)
}

/// Learner configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// A gap longer than this between two operations ends the episode.
    pub idle_gap_ns: u64,
    /// Successor slots per context (1..=8).
    pub succ_slots: usize,
    /// Minimum summed weight before a second-order row is trusted.
    pub min_support2: u32,
    /// Decay every this many episodes (0 = never).
    pub decay_every: u32,
    /// Decay factor numerator.
    pub decay_num: u32,
    /// Decay factor denominator.
    pub decay_den: u32,
    /// Distinct names per directory and extension before the
    /// extension-class rule collapses them (0 = never).
    pub collapse_after: usize,
    /// 0 = frequency only, 1 = + first order and trigger counters, 2 = + second order.
    pub max_order: u8,
    /// Memory cap per app, in bytes.
    pub app_cap: usize,
    /// Memory cap for all apps together, in bytes.
    pub global_cap: usize,
    /// Most apps tracked at once.
    pub max_apps: usize,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            idle_gap_ns: 500_000_000,
            succ_slots: 8,
            min_support2: 2 * INC,
            decay_every: 32,
            decay_num: 7,
            decay_den: 8,
            collapse_after: 64,
            max_order: 2,
            app_cap: 1 << 20,
            global_cap: 8 << 20,
            max_apps: 64,
        }
    }
}

/// One observed event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event<'a> {
    /// A trigger: ends the current episode and starts one.
    Trigger(Trigger),
    /// An operation on a path.
    Op {
        /// The kind of operation.
        op: OpKind,
        /// The raw (untemplated) path.
        path: &'a str,
    },
}

/// Which predictor produced a candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Source {
    /// Second-order Markov chain.
    Order2,
    /// First-order Markov chain.
    Order1,
    /// Per-trigger counters (episode start).
    Trigger,
    /// Cross-trigger rows: what the next episode starts with, given the
    /// last operation before the trigger.
    Cross,
    /// Overall frequency.
    #[default]
    Frequency,
}

/// A candidate next operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Prediction {
    /// The node, valid until the next event is observed.
    pub node: NodeId,
    /// Share of its predictor's weight, in basis points (0..=10000).
    pub confidence_bp: u16,
    /// The predictor.
    pub source: Source,
}

/// The outcome of [`Learner::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Step {
    /// Whether the event was an operation that was learned (not a trigger
    /// and not a repeat).
    pub counted: bool,
    /// 0-based rank of the actual operation among the predictions made
    /// just before it, if it was among them.
    pub rank: Option<u8>,
    /// How many candidates were offered.
    pub offered: u8,
    /// Whether the actual operation's template has no placeholders.
    pub concrete: bool,
}

#[derive(Debug)]
struct Slot {
    model: AppModel,
    last_used: u64,
}

/// All apps' models under one global cap.
#[derive(Debug)]
pub struct Learner {
    cfg: Config,
    apps: Vec<Slot>,
    clock: u64,
    evictions: u64,
}

impl Learner {
    /// An empty learner.
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            apps: Vec::new(),
            clock: 0,
            evictions: 0,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Total memory of all models, in bytes.
    pub fn mem_bytes(&self) -> usize {
        self.apps.iter().map(|s| s.model.mem_bytes()).sum::<usize>()
            + self.apps.capacity() * core::mem::size_of::<Slot>()
    }

    /// Apps evicted to respect the global cap or `max_apps`.
    pub fn evictions(&self) -> u64 {
        self.evictions
    }

    /// The model of `app`, if tracked.
    pub fn model(&self, app: AppId) -> Option<&AppModel> {
        self.apps
            .iter()
            .find(|s| s.model.app() == app)
            .map(|s| &s.model)
    }

    /// Forgets one app (the per-app opt-out and wipe).
    pub fn forget(&mut self, app: AppId) {
        self.apps.retain(|s| s.model.app() != app);
    }

    fn slot(&mut self, app: AppId) -> Result<usize, Oom> {
        self.clock += 1;
        if let Some(i) = self.apps.iter().position(|s| s.model.app() == app) {
            if let Some(s) = self.apps.get_mut(i) {
                s.last_used = self.clock;
            }
            return Ok(i);
        }
        if self.apps.len() >= self.cfg.max_apps.max(1) {
            self.evict_lru(None);
        }
        grow_for(&mut self.apps, 1)?;
        self.apps.push(Slot {
            model: AppModel::new(app),
            last_used: self.clock,
        });
        Ok(self.apps.len() - 1)
    }

    /// Evicts the least recently used app other than `keep`.
    fn evict_lru(&mut self, keep: Option<AppId>) -> bool {
        let victim = self
            .apps
            .iter()
            .enumerate()
            .filter(|(_, s)| Some(s.model.app()) != keep)
            .min_by_key(|(_, s)| s.last_used)
            .map(|(i, _)| i);
        match victim {
            Some(i) => {
                self.apps.swap_remove(i);
                self.evictions += 1;
                true
            }
            None => false,
        }
    }

    fn enforce(&mut self, app: AppId) {
        let cfg = self.cfg;
        if let Some(s) = self.apps.iter_mut().find(|s| s.model.app() == app) {
            s.model.enforce(cfg.app_cap);
        }
        while self.mem_bytes() > cfg.global_cap && self.evict_lru(Some(app)) {}
        if self.mem_bytes() > cfg.global_cap {
            self.apps.shrink_to_fit();
            let others = self.mem_bytes();
            if let Some(s) = self.apps.iter_mut().find(|s| s.model.app() == app) {
                let mine = s.model.mem_bytes();
                let room = cfg.global_cap.saturating_sub(others - mine);
                s.model.enforce(room);
            }
        }
    }

    /// Feeds one event of `app` at time `ts` (nanoseconds, monotonic).
    /// On [`Oom`] the event is dropped and the model stays consistent.
    pub fn observe(&mut self, app: AppId, ts: u64, ev: Event<'_>) -> Result<Option<NodeId>, Oom> {
        let cfg = self.cfg;
        let i = self.slot(app)?;
        let r = match self.apps.get_mut(i) {
            Some(s) => s.model.observe(&cfg, ts, ev),
            None => Err(Oom),
        };
        self.enforce(app);
        r.map(|o| o.map(NodeId))
    }

    /// Predicts the next operation of `app`; returns how many of `out`
    /// were filled.
    pub fn predict(&self, app: AppId, out: &mut [Prediction]) -> usize {
        self.model(app).map_or(0, |m| m.predict(&self.cfg, out))
    }

    /// Predicts the first operation of the episode a coming `trigger` of
    /// `app` will start (see [`AppModel::predict_trigger`]).
    pub fn predict_trigger(&self, app: AppId, trigger: Trigger, out: &mut [Prediction]) -> usize {
        self.model(app)
            .map_or(0, |m| m.predict_trigger(&self.cfg, trigger, out))
    }

    /// The learned within-episode successors of `node` of `app`.
    pub fn successors(&self, app: AppId, node: NodeId, out: &mut [Prediction]) -> usize {
        self.model(app).map_or(0, |m| m.successors(node, out))
    }

    /// Predicts the top `k` (at most 8) operations, then observes `ev` and
    /// reports where it ranked. Used for prequential evaluation, and later
    /// for commit/abort feedback.
    pub fn step(&mut self, app: AppId, ts: u64, ev: Event<'_>, k: usize) -> Result<Step, Oom> {
        let mut preds = [Prediction::default(); 8];
        let k = k.min(preds.len());
        let offered = self.predict(app, preds.get_mut(..k).unwrap_or(&mut []));
        let mut step = Step {
            offered: offered as u8,
            ..Step::default()
        };
        // Resolve the candidates' templates before observing, because
        // pruning may renumber nodes.
        let model = self.model(app);
        let mut cand: [Option<(OpKind, u64)>; 8] = [None; 8];
        for (c, p) in cand.iter_mut().zip(preds.get(..offered).unwrap_or(&[])) {
            *c = model
                .and_then(|m| m.describe(p.node))
                .map(|(op, path)| (op, jako_intent_graph::fnv1a64(path.as_bytes())));
        }
        if let Some(node) = self.observe(app, ts, ev)? {
            step.counted = true;
            if let Some((op, path)) = self.model(app).and_then(|m| m.describe(node)) {
                step.concrete = template::is_concrete(path);
                let me = (op, jako_intent_graph::fnv1a64(path.as_bytes()));
                step.rank = cand
                    .get(..offered)
                    .and_then(|c| c.iter().position(|c| *c == Some(me)))
                    .map(|r| r as u8);
            }
        }
        Ok(step)
    }

    /// Exports one app's model.
    pub fn export(&self, app: AppId) -> Result<Option<IntentGraph>, Oom> {
        self.model(app).map(AppModel::export).transpose()
    }

    /// Replaces one app's model with an imported graph.
    pub fn import(&mut self, g: &IntentGraph) -> Result<(), Oom> {
        let m = AppModel::import(&self.cfg, g)?;
        self.forget(g.app);
        let i = self.slot(g.app)?;
        if let Some(s) = self.apps.get_mut(i) {
            s.model = m;
        }
        self.enforce(g.app);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
