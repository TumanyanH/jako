// SPDX-License-Identifier: GPL-2.0-only
//! One app's learned model.

use alloc::string::String;
use alloc::vec::Vec;

use jako_intent_graph::{AppId, Edge, Edge2, IntentGraph, Node, NodeId, OpKind, Root, Trigger};

use crate::table::{MAX_SUCC, Row, Succ, Table};
use crate::template::{self, DirStats};
use crate::{Config, Event, INC, Oom, Prediction, Source, grow_for};

/// Largest node index; keeps node ids inside a 32-bit key half.
const MAX_NODES: usize = 1 << 24;
/// Flag marking an m1 key as "start of an episode of this trigger".
const START: u64 = 1 << 63;

fn start_key(t: Trigger) -> u64 {
    START | u64::from(t.key())
}

fn trigger_of(key: u64) -> Option<Trigger> {
    if key & START == 0 {
        return None;
    }
    let k = key as u32;
    Trigger::from_parts((k >> 16) as u8, k as u16)
}

fn pair_key(prev: u32, cur: u32) -> u64 {
    (u64::from(prev) << 32) | u64::from(cur)
}

/// Key of a cross-trigger row: the last operation before a trigger, and
/// the trigger's kind (its code is left out: the row is consulted before
/// the trigger arrives, when its code is not known yet).
fn cross_key(last: u32, t: Trigger) -> u64 {
    (u64::from(last) << 8) | u64::from(t.to_parts().0)
}

/// Fill `out` from `row`, highest weight first, skipping nodes already in
/// `out[..*n]`. Confidence is each entry's share of the row's weight.
fn push_row(out: &mut [Prediction], n: &mut usize, row: &[Succ], src: Source) {
    let total = row.iter().fold(0u64, |a, s| a + u64::from(s.w)).max(1);
    let mut sorted = [Succ::default(); MAX_SUCC];
    let len = row.len().min(MAX_SUCC);
    if let (Some(dst), Some(srcs)) = (sorted.get_mut(..len), row.get(..len)) {
        dst.copy_from_slice(srcs);
        dst.sort_unstable_by(|a, b| b.w.cmp(&a.w).then(a.node.cmp(&b.node)));
    }
    for s in sorted.get(..len).unwrap_or(&[]) {
        if *n >= out.len() {
            return;
        }
        if out
            .get(..*n)
            .is_some_and(|o| o.iter().any(|p| p.node.0 == s.node))
        {
            continue;
        }
        if let Some(slot) = out.get_mut(*n) {
            *slot = Prediction {
                node: NodeId(s.node),
                confidence_bp: (u64::from(s.w) * 10_000 / total) as u16,
                source: src,
            };
            *n += 1;
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct NodeRec {
    off: u32,
    len: u16,
    op: OpKind,
    freq: u32,
}

/// Interned operation templates.
#[derive(Debug, Default)]
struct Interner {
    arena: String,
    nodes: Vec<NodeRec>,
    /// Node indices sorted by `(op, path)`.
    index: Vec<u32>,
}

impl Interner {
    fn heap_bytes(&self) -> usize {
        self.arena.capacity()
            + self.nodes.capacity() * core::mem::size_of::<NodeRec>()
            + self.index.capacity() * 4
    }

    fn rec(&self, id: u32) -> Option<&NodeRec> {
        self.nodes.get(id as usize)
    }

    fn path(&self, id: u32) -> Option<&str> {
        let r = self.rec(id)?;
        let start = r.off as usize;
        self.arena.get(start..start + usize::from(r.len))
    }

    fn search(&self, op: OpKind, path: &str) -> Result<usize, usize> {
        self.index.binary_search_by(|id| {
            let r_op = self.rec(*id).map(|r| r.op);
            (r_op, self.path(*id).unwrap_or("")).cmp(&(Some(op), path))
        })
    }

    fn intern(&mut self, op: OpKind, path: &str) -> Result<u32, Oom> {
        let pos = match self.search(op, path) {
            Ok(i) => return self.index.get(i).copied().ok_or(Oom),
            Err(i) => i,
        };
        let len = u16::try_from(path.len()).map_err(|_| Oom)?;
        let off = u32::try_from(self.arena.len()).map_err(|_| Oom)?;
        if self.nodes.len() >= MAX_NODES {
            return Err(Oom);
        }
        if self.arena.capacity() - self.arena.len() < path.len() {
            let more = path.len().max(self.arena.capacity() / 4).max(64);
            self.arena.try_reserve_exact(more).map_err(|_| Oom)?;
        }
        grow_for(&mut self.nodes, 1)?;
        grow_for(&mut self.index, 1)?;
        let id = self.nodes.len() as u32;
        self.arena.push_str(path);
        self.nodes.push(NodeRec {
            off,
            len,
            op,
            freq: 0,
        });
        self.index.insert(pos, id);
        Ok(id)
    }

    fn shrink(&mut self) {
        self.arena.shrink_to_fit();
        self.nodes.shrink_to_fit();
        self.index.shrink_to_fit();
    }
}

#[derive(Debug, Clone, Copy)]
struct Ctx {
    trigger: Trigger,
    at_start: bool,
    ops_in_episode: u32,
    last: Option<u32>,
    before: Option<u32>,
    last_ts: Option<u64>,
    /// The last operation of an earlier episode, for cross-trigger rows.
    carry: Option<u32>,
}

impl Ctx {
    fn start(trigger: Trigger, ts: Option<u64>) -> Self {
        Self {
            trigger,
            at_start: true,
            ops_in_episode: 0,
            last: None,
            before: None,
            last_ts: ts,
            carry: None,
        }
    }

    /// A new episode of `trigger` after this one.
    fn next(&self, trigger: Trigger, ts: Option<u64>) -> Self {
        Self {
            carry: self.last.or(self.carry),
            ..Self::start(trigger, ts)
        }
    }
}

/// One app's learned state.
#[derive(Debug)]
pub struct AppModel {
    app: AppId,
    names: Interner,
    /// First order: episode-start rows (per-trigger counters) and node rows.
    m1: Table,
    /// Second order, keyed by `(prev, cur)`.
    m2: Table,
    /// Cross-trigger: the first operation of an episode, keyed by the last
    /// operation of the episode before it and the trigger kind.
    mx: Table,
    /// The most frequent nodes, exactly the top `MAX_SUCC` of `freq`.
    hot: [Succ; MAX_SUCC],
    hot_len: u8,
    dirs: DirStats,
    scratch: String,
    ctx: Ctx,
    episodes: u64,
    since_decay: u32,
    prunes: u64,
}

impl AppModel {
    /// An empty model.
    pub fn new(app: AppId) -> Self {
        Self {
            app,
            names: Interner::default(),
            m1: Table::default(),
            m2: Table::default(),
            mx: Table::default(),
            hot: [Succ::default(); MAX_SUCC],
            hot_len: 0,
            dirs: DirStats::default(),
            scratch: String::new(),
            ctx: Ctx::start(Trigger::IdleResume, None),
            episodes: 0,
            since_decay: 0,
            prunes: 0,
        }
    }

    /// The app.
    pub fn app(&self) -> AppId {
        self.app
    }

    /// Heap bytes held, plus the model's own size.
    pub fn mem_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            + self.names.heap_bytes()
            + self.m1.heap_bytes()
            + self.m2.heap_bytes()
            + self.mx.heap_bytes()
            + self.dirs.heap_bytes()
            + self.scratch.capacity()
    }

    /// Number of distinct operation templates.
    pub fn templates(&self) -> usize {
        self.names.nodes.len()
    }

    /// Number of completed episodes.
    pub fn episodes(&self) -> u64 {
        self.episodes
    }

    /// How many times the memory cap forced pruning.
    pub fn prunes(&self) -> u64 {
        self.prunes
    }

    /// `(m1 rows, m2 rows)`.
    pub fn rows(&self) -> (usize, usize) {
        (self.m1.len(), self.m2.len())
    }

    /// The operation and template of a node.
    pub fn describe(&self, node: NodeId) -> Option<(OpKind, &str)> {
        let r = self.names.rec(node.0)?;
        Some((r.op, self.names.path(node.0)?))
    }

    fn end_episode(&mut self, cfg: &Config) {
        if self.ctx.ops_in_episode == 0 {
            return;
        }
        self.episodes += 1;
        self.since_decay += 1;
        if cfg.decay_every > 0 && self.since_decay >= cfg.decay_every {
            self.since_decay = 0;
            self.decay(cfg.decay_num, cfg.decay_den);
        }
    }

    /// Feeds one event. Returns the node of an operation, or `None` for a
    /// trigger or for an operation that repeats the previous one (runs of
    /// the same operation are collapsed and not learned).
    pub fn observe(&mut self, cfg: &Config, ts: u64, ev: Event<'_>) -> Result<Option<u32>, Oom> {
        match ev {
            Event::Trigger(t) => {
                self.end_episode(cfg);
                self.ctx = self.ctx.next(t, Some(ts));
                Ok(None)
            }
            Event::Op { op, path } => {
                if self
                    .ctx
                    .last_ts
                    .is_some_and(|l| ts.saturating_sub(l) > cfg.idle_gap_ns)
                {
                    self.end_episode(cfg);
                    self.ctx = self.ctx.next(Trigger::IdleResume, None);
                }
                self.ctx.last_ts = Some(ts);
                template::template(path, &mut self.dirs, cfg.collapse_after, &mut self.scratch)?;
                let id = self.names.intern(op, &self.scratch)?;
                if self.ctx.last == Some(id) {
                    return Ok(None);
                }
                self.learn(cfg, id)?;
                Ok(Some(id))
            }
        }
    }

    fn learn(&mut self, cfg: &Config, id: u32) -> Result<(), Oom> {
        let slots = cfg.succ_slots;
        if cfg.max_order >= 1 {
            let key = if self.ctx.at_start {
                start_key(self.ctx.trigger)
            } else {
                self.ctx.last.map_or(start_key(self.ctx.trigger), u64::from)
            };
            self.m1.add(key, id, INC, slots)?;
        }
        if cfg.max_order >= 2
            && let (Some(b), Some(l)) = (self.ctx.before, self.ctx.last)
        {
            self.m2.add(pair_key(b, l), id, INC, slots)?;
        }
        if cfg.max_order >= 1
            && self.ctx.at_start
            && let Some(c) = self.ctx.carry
        {
            self.mx
                .add(cross_key(c, self.ctx.trigger), id, INC, slots)?;
        }
        self.bump(id);
        self.ctx.before = if self.ctx.at_start {
            None
        } else {
            self.ctx.last
        };
        self.ctx.last = Some(id);
        self.ctx.at_start = false;
        self.ctx.ops_in_episode = self.ctx.ops_in_episode.saturating_add(1);
        Ok(())
    }

    fn hot(&self) -> &[Succ] {
        self.hot.get(..usize::from(self.hot_len)).unwrap_or(&[])
    }

    fn bump(&mut self, id: u32) {
        let Some(rec) = self.names.nodes.get_mut(id as usize) else {
            return;
        };
        rec.freq = rec.freq.saturating_add(INC);
        let w = rec.freq;
        let len = usize::from(self.hot_len);
        let live = self.hot.get_mut(..len).unwrap_or(&mut []);
        if let Some(h) = live.iter_mut().find(|h| h.node == id) {
            h.w = w;
        } else if len < MAX_SUCC {
            if let Some(h) = self.hot.get_mut(len) {
                *h = Succ { node: id, w };
                self.hot_len += 1;
            }
        } else if let Some(min) = live
            .iter_mut()
            .min_by(|a, b| a.w.cmp(&b.w).then(b.node.cmp(&a.node)))
        {
            // Ranking is (weight desc, id asc); replace if `id` now outranks the minimum.
            if (w, core::cmp::Reverse(id)) > (min.w, core::cmp::Reverse(min.node)) {
                *min = Succ { node: id, w };
            }
        }
    }

    /// Recomputes `hot` from scratch: the top `MAX_SUCC` by (freq desc, id asc).
    fn rebuild_hot(&mut self) {
        self.hot = [Succ::default(); MAX_SUCC];
        self.hot_len = 0;
        for (id, rec) in self.names.nodes.iter().enumerate() {
            if rec.freq == 0 {
                continue;
            }
            let cand = Succ {
                node: id as u32,
                w: rec.freq,
            };
            let len = usize::from(self.hot_len);
            if len < MAX_SUCC {
                if let Some(h) = self.hot.get_mut(len) {
                    *h = cand;
                    self.hot_len += 1;
                }
            } else if let Some(min) = self
                .hot
                .iter_mut()
                .min_by(|a, b| a.w.cmp(&b.w).then(b.node.cmp(&a.node)))
                && cand.w > min.w
            {
                // Ids ascend, so an equal weight never outranks the minimum.
                *min = cand;
            }
        }
    }

    fn decay(&mut self, num: u32, den: u32) {
        self.m1.decay(num, den);
        self.m2.decay(num, den);
        self.mx.decay(num, den);
        for rec in &mut self.names.nodes {
            rec.freq = (u64::from(rec.freq) * u64::from(num) / u64::from(den.max(1))) as u32;
        }
        self.rebuild_hot();
    }

    /// Writes up to `out.len()` predictions for the next operation.
    pub fn predict(&self, cfg: &Config, out: &mut [Prediction]) -> usize {
        let mut n = 0;
        if cfg.max_order >= 2
            && !self.ctx.at_start
            && let (Some(b), Some(l)) = (self.ctx.before, self.ctx.last)
            && let Some(row) = self.m2.get(pair_key(b, l))
            && row.total() >= cfg.min_support2
        {
            push_row(out, &mut n, row.succ(), Source::Order2);
        }
        if cfg.max_order >= 1 {
            let (key, src) = match (self.ctx.at_start, self.ctx.last) {
                (false, Some(l)) => (u64::from(l), Source::Order1),
                _ => (start_key(self.ctx.trigger), Source::Trigger),
            };
            if let Some(row) = self.m1.get(key) {
                push_row(out, &mut n, row.succ(), src);
            }
        }
        push_row(out, &mut n, self.hot(), Source::Frequency);
        n
    }

    /// Predicts the first operation of the episode a coming `trigger` will
    /// start, before it arrives: from the cross-trigger row of the current
    /// last operation, then from `trigger`'s own per-trigger counters. Only
    /// the trigger's kind matters for the first; its code for the second.
    pub fn predict_trigger(&self, cfg: &Config, trigger: Trigger, out: &mut [Prediction]) -> usize {
        let mut n = 0;
        if cfg.max_order == 0 {
            return 0;
        }
        if let Some(last) = self.ctx.last.or(self.ctx.carry)
            && let Some(row) = self.mx.get(cross_key(last, trigger))
        {
            push_row(out, &mut n, row.succ(), Source::Cross);
        }
        if let Some(row) = self.m1.get(start_key(trigger)) {
            push_row(out, &mut n, row.succ(), Source::Trigger);
        }
        n
    }

    /// The learned successors of `node` within an episode (first order),
    /// for looking more than one step ahead.
    pub fn successors(&self, node: NodeId, out: &mut [Prediction]) -> usize {
        let mut n = 0;
        if let Some(row) = self.m1.get(u64::from(node.0)) {
            push_row(out, &mut n, row.succ(), Source::Order1);
        }
        n
    }

    /// Brings the model under `cap` bytes, pruning to 7/8 of it so the
    /// next events do not immediately prune again. As a last resort the
    /// model is cleared. Returns whether anything was pruned.
    pub fn enforce(&mut self, cap: usize) -> bool {
        if self.mem_bytes() <= cap {
            return false;
        }
        self.prunes += 1;
        let target = cap - cap / 8;
        self.shrink();
        for round in 0..40 {
            if self.mem_bytes() <= target {
                return true;
            }
            self.decay(1, 2);
            if round >= 2 {
                self.dirs.prune();
            }
            if self.gc().is_err() {
                break;
            }
            self.shrink();
        }
        if self.mem_bytes() > target {
            self.clear();
        }
        true
    }

    fn shrink(&mut self) {
        self.names.shrink();
        self.m1.shrink();
        self.m2.shrink();
        self.mx.shrink();
        self.dirs.prune_capacity();
        self.scratch.shrink_to_fit();
    }

    /// Forgets everything (the context restarts at the current trigger).
    pub fn clear(&mut self) {
        let trigger = self.ctx.trigger;
        let app = self.app;
        let episodes = self.episodes;
        let prunes = self.prunes;
        *self = Self::new(app);
        self.ctx = Ctx::start(trigger, None);
        self.episodes = episodes;
        self.prunes = prunes;
    }

    /// Drops nodes with zero frequency that nothing references.
    fn gc(&mut self) -> Result<(), Oom> {
        let n = self.names.nodes.len();
        let mut keep: Vec<bool> = Vec::new();
        keep.try_reserve_exact(n).map_err(|_| Oom)?;
        keep.extend(self.names.nodes.iter().map(|r| r.freq > 0));
        let mut mark = |id: u32| {
            if let Some(k) = keep.get_mut(id as usize) {
                *k = true;
            }
        };
        for row in self.m1.rows() {
            if row.key & START == 0 {
                mark(row.key as u32);
            }
            row.succ().iter().for_each(|s| mark(s.node));
        }
        for row in self.m2.rows() {
            mark((row.key >> 32) as u32);
            mark(row.key as u32);
            row.succ().iter().for_each(|s| mark(s.node));
        }
        for row in self.mx.rows() {
            mark((row.key >> 8) as u32);
            row.succ().iter().for_each(|s| mark(s.node));
        }
        if let Some(l) = self.ctx.last {
            mark(l);
        }
        if let Some(c) = self.ctx.carry {
            mark(c);
        }
        if let Some(b) = self.ctx.before {
            mark(b);
        }
        if keep.iter().all(|k| *k) {
            return Ok(());
        }

        let mut map: Vec<u32> = Vec::new();
        map.try_reserve_exact(n).map_err(|_| Oom)?;
        let mut next = 0u32;
        let mut bytes = 0usize;
        for (k, rec) in keep.iter().zip(&self.names.nodes) {
            if *k {
                map.push(next);
                next += 1;
                bytes += usize::from(rec.len);
            } else {
                map.push(u32::MAX);
            }
        }
        let mut arena = String::new();
        arena.try_reserve_exact(bytes).map_err(|_| Oom)?;
        let mut nodes: Vec<NodeRec> = Vec::new();
        nodes.try_reserve_exact(next as usize).map_err(|_| Oom)?;
        let mut index: Vec<u32> = Vec::new();
        index.try_reserve_exact(next as usize).map_err(|_| Oom)?;
        for (id, rec) in self.names.nodes.iter().enumerate() {
            if keep.get(id).copied() != Some(true) {
                continue;
            }
            let path = self.names.path(id as u32).unwrap_or("");
            nodes.push(NodeRec {
                off: arena.len() as u32,
                ..*rec
            });
            arena.push_str(path);
        }
        // Filtering a sorted index keeps it sorted.
        index.extend(
            self.names
                .index
                .iter()
                .filter_map(|id| map.get(*id as usize).copied().filter(|m| *m != u32::MAX)),
        );
        let f = |id: u32| map.get(id as usize).copied().filter(|m| *m != u32::MAX);
        self.m1.remap(
            |k| {
                if k & START != 0 {
                    Some(k)
                } else {
                    f(k as u32).map(u64::from)
                }
            },
            f,
        );
        self.m2
            .remap(|k| Some(pair_key(f((k >> 32) as u32)?, f(k as u32)?)), f);
        self.mx.remap(
            |k| Some((u64::from(f((k >> 8) as u32)?) << 8) | (k & 0xFF)),
            f,
        );
        self.ctx.last = self.ctx.last.and_then(f);
        self.ctx.carry = self.ctx.carry.and_then(f);
        self.ctx.before = self.ctx.before.and_then(f);
        self.names = Interner {
            arena,
            nodes,
            index,
        };
        self.rebuild_hot();
        Ok(())
    }

    /// Exports the model as a canonical intent graph.
    pub fn export(&self) -> Result<IntentGraph, Oom> {
        let mut g = IntentGraph::new(self.app);
        g.nodes
            .try_reserve_exact(self.names.nodes.len())
            .map_err(|_| Oom)?;
        for (id, rec) in self.names.nodes.iter().enumerate() {
            let src = self.names.path(id as u32).unwrap_or("");
            let mut path = String::new();
            path.try_reserve_exact(src.len()).map_err(|_| Oom)?;
            path.push_str(src);
            g.nodes.push(Node {
                op: rec.op,
                class: rec.op.default_class(),
                path,
                weight: rec.freq,
            });
        }
        for row in self.m1.rows() {
            for s in sorted_by_node(row) {
                match trigger_of(row.key) {
                    Some(trigger) => {
                        grow_for(&mut g.roots, 1)?;
                        g.roots.push(Root {
                            trigger,
                            node: NodeId(s.node),
                            weight: s.w,
                        });
                    }
                    None => {
                        grow_for(&mut g.edges, 1)?;
                        g.edges.push(Edge {
                            from: NodeId(row.key as u32),
                            to: NodeId(s.node),
                            weight: s.w,
                        });
                    }
                }
            }
        }
        for row in self.m2.rows() {
            for s in sorted_by_node(row) {
                grow_for(&mut g.edges2, 1)?;
                g.edges2.push(Edge2 {
                    prev: NodeId((row.key >> 32) as u32),
                    cur: NodeId(row.key as u32),
                    next: NodeId(s.node),
                    weight: s.w,
                });
            }
        }
        g.canonicalize();
        Ok(g)
    }

    /// Builds a model from a validated graph. Templating state (the
    /// extension-class counters) is not part of the graph and starts empty.
    pub fn import(cfg: &Config, g: &IntentGraph) -> Result<Self, Oom> {
        let mut m = Self::new(g.app);
        let mut map: Vec<u32> = Vec::new();
        map.try_reserve_exact(g.nodes.len()).map_err(|_| Oom)?;
        for node in &g.nodes {
            let id = m.names.intern(node.op, &node.path)?;
            if let Some(rec) = m.names.nodes.get_mut(id as usize) {
                rec.freq = rec.freq.saturating_add(node.weight);
            }
            map.push(id);
        }
        let f = |n: NodeId| map.get(n.0 as usize).copied().ok_or(Oom);
        let slots = cfg.succ_slots;
        for r in &g.roots {
            m.m1.set(start_key(r.trigger), f(r.node)?, r.weight, slots)?;
        }
        for e in &g.edges {
            m.m1.set(u64::from(f(e.from)?), f(e.to)?, e.weight, slots)?;
        }
        for e in &g.edges2 {
            m.m2.set(pair_key(f(e.prev)?, f(e.cur)?), f(e.next)?, e.weight, slots)?;
        }
        m.rebuild_hot();
        Ok(m)
    }
}

fn sorted_by_node(row: &Row) -> impl Iterator<Item = Succ> {
    let mut s = [Succ::default(); MAX_SUCC];
    let live = row.succ();
    let len = live.len();
    if let Some(dst) = s.get_mut(..len) {
        dst.copy_from_slice(live);
        dst.sort_unstable_by_key(|x| x.node);
    }
    s.into_iter().take(len)
}
