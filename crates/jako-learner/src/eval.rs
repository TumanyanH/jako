// SPDX-License-Identifier: GPL-2.0-only
//! Prequential (predict, then learn) evaluation on recorded traces.
//!
//! Before each operation the learner offers its top `k` candidates; the
//! operation then counts as a hit at the rank where it appears. Every
//! counted operation is in the denominator, including cold-start ones
//! where no prediction was possible, so the numbers are never inflated by
//! skipping hard cases. Runs of the same template are collapsed by the
//! learner and are not counted.

use alloc::string::String;

use jako_intent_graph::{AppId, Trigger};

use crate::fixture::{Record, Trace};
use crate::{Config, Event, Learner, Oom};

/// Gap inserted between consecutive sessions, in nanoseconds.
pub const SESSION_GAP_NS: u64 = 10_000_000_000;

/// Evaluation results for one trace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The app.
    pub app: String,
    /// Sessions replayed.
    pub sessions: usize,
    /// Operation records in the trace.
    pub records: usize,
    /// Operations counted (after collapsing repeats).
    pub ops: u64,
    /// Operations for which at least one candidate was offered.
    pub offered: u64,
    /// Hits at rank 0.
    pub top1: u64,
    /// Hits within the top 3.
    pub top3: u64,
    /// Top-3 hits whose template has no placeholders.
    pub top3_concrete: u64,
    /// Distinct templates at the end.
    pub templates: usize,
    /// Episodes at the end.
    pub episodes: u64,
    /// Model size at the end, in bytes.
    pub mem_bytes: usize,
    /// Largest model size seen at an event boundary.
    pub peak_mem: usize,
    /// Times the cap forced pruning.
    pub prunes: u64,
    /// Counted operations whose raw path starts with the focus prefix.
    pub focus_ops: u64,
    /// Of those, top-3 hits.
    pub focus_top3: u64,
    /// Of those, top-3 hits on a concrete template.
    pub focus_top3_concrete: u64,
}

/// Basis points of `num / den` (0 when `den` is 0).
pub fn bp(num: u64, den: u64) -> u64 {
    (num * 10_000).checked_div(den).unwrap_or(0)
}

impl Report {
    /// Top-1 accuracy in basis points.
    pub fn top1_bp(&self) -> u64 {
        bp(self.top1, self.ops)
    }

    /// Top-3 accuracy in basis points.
    pub fn top3_bp(&self) -> u64 {
        bp(self.top3, self.ops)
    }

    /// Concrete top-3 accuracy in basis points.
    pub fn top3_concrete_bp(&self) -> u64 {
        bp(self.top3_concrete, self.ops)
    }

    /// Top-3 accuracy on focus operations, in basis points.
    pub fn focus_top3_bp(&self) -> u64 {
        bp(self.focus_top3, self.focus_ops)
    }

    /// Concrete top-3 accuracy on focus operations, in basis points.
    pub fn focus_top3_concrete_bp(&self) -> u64 {
        bp(self.focus_top3_concrete, self.focus_ops)
    }
}

/// Replays `trace` through `learner` as app `trace.app`, calling
/// `after_event` with the learner after every event (for cap checks).
///
/// Operations whose raw path starts with `focus` (for example the user's
/// data directory) are also scored separately, because program start-up
/// (loader, locale, runtime files) is highly repetitive and dominates the
/// overall numbers.
pub fn replay(
    learner: &mut Learner,
    trace: &Trace,
    focus: Option<&str>,
    mut after_event: impl FnMut(&Learner),
) -> Result<Report, Oom> {
    let app = AppId::from_name(&trace.app);
    let mut r = Report {
        app: trace.app.clone(),
        sessions: trace.sessions.len(),
        records: trace.ops(),
        ..Report::default()
    };
    let mut base = 0u64;
    for session in &trace.sessions {
        let mut end = base;
        for rec in &session.records {
            let (ts, ev, focused) = match rec {
                Record::Trigger { ts_ns, trigger } => (*ts_ns, Event::Trigger(*trigger), false),
                Record::Op {
                    ts_ns, op, path, ..
                } => (
                    *ts_ns,
                    Event::Op { op: *op, path },
                    focus.is_some_and(|f| path.starts_with(f)),
                ),
            };
            let ts = base.saturating_add(ts);
            end = ts;
            let step = learner.step(app, ts, ev, 3)?;
            if step.counted {
                r.ops += 1;
                r.offered += u64::from(step.offered > 0);
                match step.rank {
                    Some(0) => {
                        r.top1 += 1;
                        r.top3 += 1;
                    }
                    Some(_) => r.top3 += 1,
                    None => {}
                }
                if step.rank.is_some() && step.concrete {
                    r.top3_concrete += 1;
                }
                if focused {
                    r.focus_ops += 1;
                    if step.rank.is_some() {
                        r.focus_top3 += 1;
                        if step.concrete {
                            r.focus_top3_concrete += 1;
                        }
                    }
                }
            }
            r.peak_mem = r
                .peak_mem
                .max(learner.model(app).map_or(0, |m| m.mem_bytes()));
            after_event(learner);
        }
        base = end.saturating_add(SESSION_GAP_NS);
    }
    // Close the last episode so it is counted.
    learner.observe(app, base, Event::Trigger(Trigger::IdleResume))?;
    if let Some(m) = learner.model(app) {
        r.templates = m.templates();
        r.episodes = m.episodes();
        r.mem_bytes = m.mem_bytes();
        r.prunes = m.prunes();
    }
    Ok(r)
}

/// Evaluates `trace` on a fresh learner with `cfg`.
pub fn evaluate(trace: &Trace, cfg: Config, focus: Option<&str>) -> Result<Report, Oom> {
    replay(&mut Learner::new(cfg), trace, focus, |_| {})
}
