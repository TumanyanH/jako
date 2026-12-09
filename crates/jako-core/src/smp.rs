// SPDX-License-Identifier: GPL-2.0-only
//! Multi-CPU scheduler policy: per-CPU run queues, work stealing, pinning,
//! and core scheduling for trust domains (ADR-0023, ARCHITECTURE §8 and §10).
//!
//! # Policy
//! - **Classes:** `Interactive > Normal > Background > Speculative`, strict
//!   priority **across all CPUs**. A CPU never dispatches a class while a
//!   strictly higher class that it may take is queued anywhere. When a
//!   higher class is queued only on another CPU, this CPU steals it.
//! - **Queues:** each CPU has its own queues, round-robin within a class,
//!   with a per-CPU quantum. Wake-ups go to the CPU the caller names (for
//!   example the one the thread last ran on).
//! - **Rotation:** when a task's quantum ends, any same-class task waiting
//!   on *any* CPU's queue gets a turn before it does. So equal-class work is
//!   time-sliced across all CPUs, not just within one queue.
//! - **Pinning:** a task may be pinned to the CPU it is queued on. Other
//!   CPUs never steal it, so priority is judged per CPU, over the work that
//!   CPU may take.
//! - **Idle:** each CPU has its own idle task.
//! - **Core scheduling:** a `Speculative` task of domain `D` may run on a CPU
//!   only while its SMT sibling is idle or runs a task of domain `D`. When a
//!   CPU dispatches a task of domain `E` while its sibling runs speculative
//!   work of another domain, the sibling is marked **evicting**, and the
//!   dispatch names it in [`SmpDispatch::wait_for`].
//!
//! # The contract with the kernel
//! The eviction protocol relies on the kernel to:
//! 1. send an IPI to the sibling;
//! 2. hold the dispatched task until the sibling has called
//!    [`SmpScheduler::schedule`] and so left the speculative task.
//!
//! The scheduler itself is a plain data structure: the kernel serializes
//! calls on it, for now under one lock.
//!
//! The host tests check these invariants after every random operation:
//! - every task is in exactly one place;
//! - priority holds across CPUs;
//! - a non-evicting CPU never runs speculative work next to another domain.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::sched::{Class, Stats};

/// A task that is running on some CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Running<Id, Dom> {
    /// The task.
    pub id: Id,
    /// Its class.
    pub class: Class,
    /// Its trust domain.
    pub dom: Dom,
    /// Bound to this CPU.
    pub pinned: bool,
}

#[derive(Debug, Clone, Copy)]
struct Entry<Id, Dom> {
    id: Id,
    dom: Dom,
    pinned: bool,
}

/// Result of a scheduling decision on one CPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SmpDispatch<Id, Dom> {
    /// The task to run (the CPU's idle task when `class` is `None`).
    pub id: Id,
    /// Its class; `None` for idle.
    pub class: Option<Class>,
    /// Its domain; `None` for idle.
    pub dom: Option<Dom>,
    /// The CPU it was stolen from, if it was not on the local queue.
    pub stolen_from: Option<usize>,
    /// A sibling CPU that must leave its speculative task before this
    /// dispatch may start running (see the module docs).
    pub wait_for: Option<usize>,
}

/// Counters across all CPUs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SmpStats {
    /// Dispatch counters, as for the single-CPU scheduler.
    pub sched: Stats,
    /// Tasks taken from another CPU's queue.
    pub steals: u64,
    /// Speculative tasks evicted for core scheduling.
    pub evictions: u64,
}

#[derive(Debug)]
struct Cpu<Id, Dom> {
    queues: [VecDeque<Entry<Id, Dom>>; 4],
    current: Option<Running<Id, Dom>>,
    /// The current speculative task must leave (core scheduling).
    evicting: bool,
    left: u32,
    sibling: Option<usize>,
    idle: Id,
}

/// Per-CPU run queues for `cpus` CPUs.
#[derive(Debug)]
pub struct SmpScheduler<Id, Dom> {
    cpus: Vec<Cpu<Id, Dom>>,
    quantum: u32,
    stats: SmpStats,
}

impl<Id: Copy + Eq, Dom: Copy + Eq> SmpScheduler<Id, Dom> {
    /// A scheduler for `cpus` CPUs (at least 1). Every CPU runs `idle` when
    /// nothing is runnable, until [`Self::set_idle`] gives it its own. A
    /// task keeps its CPU for `quantum` ticks before others of its class on
    /// that CPU get a turn.
    pub fn new(cpus: usize, idle: Id, quantum: u32) -> Self {
        let quantum = quantum.max(1);
        let cpus = (0..cpus.max(1))
            .map(|_| Cpu {
                queues: [
                    VecDeque::new(),
                    VecDeque::new(),
                    VecDeque::new(),
                    VecDeque::new(),
                ],
                current: None,
                evicting: false,
                left: quantum,
                sibling: None,
                idle,
            })
            .collect();
        Self {
            cpus,
            quantum,
            stats: SmpStats::default(),
        }
    }

    /// Declare CPUs `a` and `b` SMT siblings (one physical core).
    pub fn set_siblings(&mut self, a: usize, b: usize) {
        if a == b || a >= self.cpus.len() || b >= self.cpus.len() {
            return;
        }
        if let Some(c) = self.cpus.get_mut(a) {
            c.sibling = Some(b);
        }
        if let Some(c) = self.cpus.get_mut(b) {
            c.sibling = Some(a);
        }
    }

    /// The SMT sibling of `cpu`, if one was declared.
    pub fn sibling(&self, cpu: usize) -> Option<usize> {
        self.cpus.get(cpu).and_then(|c| c.sibling)
    }

    /// Set the idle task of `cpu`.
    pub fn set_idle(&mut self, cpu: usize, id: Id) {
        if let Some(c) = self.cpus.get_mut(cpu) {
            c.idle = id;
        }
    }

    /// The idle task of `cpu`.
    pub fn idle(&self, cpu: usize) -> Option<Id> {
        self.cpus.get(cpu).map(|c| c.idle)
    }

    /// Number of CPUs.
    pub fn cpu_count(&self) -> usize {
        self.cpus.len()
    }

    /// Counters so far.
    pub fn stats(&self) -> SmpStats {
        self.stats
    }

    /// The task running on `cpu`, or `None` while idle.
    pub fn current(&self, cpu: usize) -> Option<Running<Id, Dom>> {
        self.cpus.get(cpu).and_then(|c| c.current)
    }

    /// Whether `cpu` must leave its speculative task (core scheduling).
    pub fn is_evicting(&self, cpu: usize) -> bool {
        self.cpus.get(cpu).is_some_and(|c| c.evicting)
    }

    /// Declare that `id` is already running on `cpu` (a boot thread),
    /// pinned to it or not.
    pub fn set_current(&mut self, cpu: usize, id: Id, class: Class, dom: Dom, pinned: bool) {
        let quantum = self.quantum;
        if let Some(c) = self.cpus.get_mut(cpu) {
            c.current = Some(Running {
                id,
                class,
                dom,
                pinned,
            });
            c.evicting = false;
            c.left = quantum;
        }
    }

    /// Queued (runnable, not running) tasks of `class` on all CPUs.
    pub fn runnable_in(&self, class: Class) -> usize {
        self.cpus
            .iter()
            .filter_map(|c| c.queues.get(class as usize))
            .map(VecDeque::len)
            .sum()
    }

    /// Where `id` is: `(cpu, running)`.
    pub fn locate(&self, id: Id) -> Option<(usize, bool)> {
        self.cpus.iter().enumerate().find_map(|(i, c)| {
            if c.current.is_some_and(|r| r.id == id) {
                Some((i, true))
            } else if c.queues.iter().any(|q| q.iter().any(|e| e.id == id)) {
                Some((i, false))
            } else {
                None
            }
        })
    }

    /// Make `id` runnable on `cpu`'s queue, pinned to `cpu` or not. No-op
    /// if it is already queued or running anywhere.
    pub fn make_runnable(&mut self, cpu: usize, id: Id, class: Class, dom: Dom, pinned: bool) {
        if self.locate(id).is_some() {
            return;
        }
        let cpu = cpu.min(self.cpus.len() - 1);
        if let Some(q) = self
            .cpus
            .get_mut(cpu)
            .and_then(|c| c.queues.get_mut(class as usize))
        {
            q.push_back(Entry { id, dom, pinned });
        }
    }

    /// Remove `id` from scheduling. Returns the CPU it was running on, if
    /// any. That CPU must then call [`Self::schedule`].
    pub fn remove(&mut self, id: Id) -> Option<usize> {
        let mut was_running = None;
        for (i, c) in self.cpus.iter_mut().enumerate() {
            for q in &mut c.queues {
                q.retain(|e| e.id != id);
            }
            if c.current.is_some_and(|r| r.id == id) {
                c.current = None;
                c.evicting = false;
                was_running = Some(i);
            }
        }
        was_running
    }

    /// Whether a speculative task of `dom` may run on `cpu` now.
    fn spec_allowed(&self, cpu: usize, dom: Dom) -> bool {
        let Some(s) = self.cpus.get(cpu).and_then(|c| c.sibling) else {
            return true;
        };
        self.cpus
            .get(s)
            .and_then(|c| c.current)
            .is_none_or(|r| r.dom == dom)
    }

    /// The first task of `class` that `cpu` may take: the local queue first,
    /// then other CPUs' unpinned tasks in order. Returns `(queue cpu, index)`.
    fn find(&self, cpu: usize, class: Class) -> Option<(usize, usize)> {
        self.find_avoiding(cpu, class, None)
    }

    /// Like [`Self::find`], but prefers any other task to `avoid` (the task
    /// that just used up its quantum on `cpu`).
    fn find_avoiding(&self, cpu: usize, class: Class, avoid: Option<Id>) -> Option<(usize, usize)> {
        let n = self.cpus.len();
        let search = |allow_avoided: bool| {
            (0..n).map(|k| (cpu + k) % n).find_map(|q| {
                let queue = self.cpus.get(q)?.queues.get(class as usize)?;
                queue
                    .iter()
                    .position(|e| {
                        (allow_avoided || Some(e.id) != avoid)
                            && (q == cpu || !e.pinned)
                            && (class != Class::Speculative || self.spec_allowed(cpu, e.dom))
                    })
                    .map(|i| (q, i))
            })
        };
        search(false).or_else(|| avoid.and_then(|_| search(true)))
    }

    /// Whether `cpu` may take queued work of a strictly higher class than `class`.
    fn higher_takeable(&self, cpu: usize, class: Class) -> bool {
        Class::ALL
            .iter()
            .take(class as usize)
            .any(|&k| self.find(cpu, k).is_some())
    }

    /// Whether `cpu` should reschedule now.
    pub fn needs_resched(&self, cpu: usize) -> bool {
        let Some(c) = self.cpus.get(cpu) else {
            return false;
        };
        match c.current {
            None => Class::ALL.iter().any(|&k| self.find(cpu, k).is_some()),
            Some(r) => {
                c.evicting
                    || self.higher_takeable(cpu, r.class)
                    || (c.left == 0 && self.find(cpu, r.class).is_some())
            }
        }
    }

    /// Account one timer tick on `cpu`. Returns whether it should reschedule.
    pub fn tick(&mut self, cpu: usize) -> bool {
        if let Some(c) = self.cpus.get_mut(cpu)
            && c.current.is_some()
        {
            c.left = c.left.saturating_sub(1);
        }
        self.needs_resched(cpu)
    }

    /// Pick the next task for `cpu`. If `keep_current` is set, the current
    /// task goes back to the tail of `cpu`'s queue (preemption or yield);
    /// otherwise it is dropped from scheduling (blocked or exited).
    pub fn schedule(&mut self, cpu: usize, keep_current: bool) -> SmpDispatch<Id, Dom> {
        let cpu = cpu.min(self.cpus.len() - 1);
        let quantum = self.quantum;
        // `cpus` is never empty and `cpu` is clamped, so this always succeeds.
        let Some(idle) = self.idle(cpu) else {
            unreachable_idle()
        };
        let mut requeued = None;
        if let Some(c) = self.cpus.get_mut(cpu) {
            if let Some(r) = c.current.take()
                && keep_current
                && let Some(q) = c.queues.get_mut(r.class as usize)
            {
                q.push_back(Entry {
                    id: r.id,
                    dom: r.dom,
                    pinned: r.pinned,
                });
                requeued = Some(r.id);
            }
            c.evicting = false;
        }

        for class in Class::ALL {
            let Some((qcpu, index)) = self.find_avoiding(cpu, class, requeued) else {
                continue;
            };
            let Some(Entry { id, dom, pinned }) = self
                .cpus
                .get_mut(qcpu)
                .and_then(|c| c.queues.get_mut(class as usize))
                .and_then(|q| q.remove(index))
            else {
                continue;
            };
            if self.higher_takeable(cpu, class) {
                self.stats.sched.priority_violations += 1;
            }
            if let Some(n) = self.stats.sched.dispatches.get_mut(class as usize) {
                *n += 1;
            }
            let stolen_from = (qcpu != cpu).then_some(qcpu);
            if stolen_from.is_some() {
                self.stats.steals += 1;
            }
            // Core scheduling: a sibling running another domain's
            // speculative work must leave before this task runs.
            let mut wait_for = None;
            if let Some(s) = self.cpus.get(cpu).and_then(|c| c.sibling)
                && let Some(sc) = self.cpus.get_mut(s)
                && let Some(r) = sc.current
                && r.class == Class::Speculative
                && r.dom != dom
            {
                if !sc.evicting {
                    self.stats.evictions += 1;
                }
                sc.evicting = true;
                wait_for = Some(s);
            }
            if let Some(c) = self.cpus.get_mut(cpu) {
                c.current = Some(Running {
                    id,
                    class,
                    dom,
                    pinned,
                });
                c.left = quantum;
            }
            return SmpDispatch {
                id,
                class: Some(class),
                dom: Some(dom),
                stolen_from,
                wait_for,
            };
        }
        self.stats.sched.idle_dispatches += 1;
        SmpDispatch {
            id: idle,
            class: None,
            dom: None,
            stolen_from: None,
            wait_for: None,
        }
    }
}

/// Never reached: the scheduler always has at least one CPU.
#[cold]
fn unreachable_idle() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, clippy::panic)]
mod tests {
    use super::*;
    extern crate std;
    use std::collections::BTreeSet;

    const IDLE: u32 = 0;

    #[test]
    fn idle_cpu_steals_higher_class_work() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 10);
        s.make_runnable(0, 1, Class::Normal, 0, false);
        s.make_runnable(0, 2, Class::Normal, 0, false);
        assert_eq!(s.schedule(0, false).id, 1);
        assert!(s.needs_resched(1));
        let d = s.schedule(1, false);
        assert_eq!((d.id, d.stolen_from), (2, Some(0)));
        assert_eq!(s.stats().steals, 1);
    }

    #[test]
    fn pinned_tasks_are_never_stolen() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 10);
        s.set_idle(1, 100);
        s.make_runnable(0, 1, Class::Normal, 0, false);
        s.make_runnable(0, 2, Class::Interactive, 0, true);
        assert_eq!(s.schedule(0, false).id, 2);
        assert_eq!(s.schedule(1, false).id, 1);
        s.make_runnable(0, 3, Class::Interactive, 0, true);
        // CPU 1 cannot take the pinned Interactive task, so its Normal task
        // is not preempted for it, and it does not steal it when it idles.
        assert!(!s.needs_resched(1));
        let d = s.schedule(1, false);
        assert_eq!((d.id, d.class), (100, None));
        // A pinned task keeps its pin across preemption.
        s.schedule(0, true);
        assert_eq!(s.locate(2), Some((0, false)));
        assert_eq!(s.schedule(1, false).class, None);
    }

    #[test]
    fn same_class_work_rotates_across_cpus() {
        // 3 Normal tasks on 2 CPUs: each must get about a third of the CPU
        // time, not "two run forever, one waits".
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 2);
        for id in 1..=3 {
            s.make_runnable(0, id, Class::Normal, 0, false);
        }
        for cpu in 0..2 {
            s.schedule(cpu, false);
        }
        let mut time = [0u32; 4];
        for _ in 0..300 {
            for cpu in 0..2 {
                if let Some(r) = s.current(cpu) {
                    time[r.id as usize] += 1;
                }
                if s.tick(cpu) {
                    s.schedule(cpu, true);
                }
            }
        }
        // 600 CPU-ticks in all; a fair share is 200 each.
        assert!(
            time[1..].iter().all(|&t| (150..=250).contains(&t)),
            "{time:?}"
        );
        assert_eq!(s.stats().sched.priority_violations, 0);
    }

    #[test]
    fn speculative_yields_to_remote_normal_work() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 10);
        s.make_runnable(1, 9, Class::Speculative, 0, false);
        assert_eq!(s.schedule(1, false).id, 9);
        // Normal work queued on CPU 0, which is busy: CPU 1 must take it.
        s.make_runnable(0, 1, Class::Normal, 0, false);
        s.make_runnable(0, 2, Class::Normal, 0, false);
        assert_eq!(s.schedule(0, false).id, 1);
        assert!(s.needs_resched(1));
        let d = s.schedule(1, true);
        assert_eq!(d.id, 2);
        assert_eq!(s.runnable_in(Class::Speculative), 1);
    }

    #[test]
    fn speculation_waits_for_an_idle_or_same_domain_sibling() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 10);
        s.set_siblings(0, 1);
        s.make_runnable(0, 1, Class::Normal, 7, false);
        assert_eq!(s.schedule(0, false).id, 1);
        // Domain 8's speculation may not run next to domain 7.
        s.make_runnable(1, 2, Class::Speculative, 8, false);
        assert_eq!(s.schedule(1, false).class, None);
        // Domain 7's may.
        s.make_runnable(1, 3, Class::Speculative, 7, false);
        assert_eq!(s.schedule(1, false).id, 3);
    }

    #[test]
    fn dispatch_next_to_foreign_speculation_evicts_it() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(2, IDLE, 10);
        s.set_siblings(0, 1);
        s.make_runnable(1, 9, Class::Speculative, 1, false);
        assert_eq!(s.schedule(1, false).id, 9);
        s.make_runnable(0, 5, Class::Normal, 2, false);
        let d = s.schedule(0, false);
        assert_eq!((d.id, d.wait_for), (5, Some(1)));
        assert!(s.is_evicting(1) && s.needs_resched(1));
        // CPU 1 leaves; the speculative task cannot come back next to domain 2.
        assert_eq!(s.schedule(1, true).class, None);
        assert_eq!(s.stats().evictions, 1);
        assert_eq!(s.locate(9), Some((1, false)));
    }

    #[test]
    fn remove_reports_the_running_cpu() {
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(3, IDLE, 1);
        s.make_runnable(2, 4, Class::Background, 0, false);
        s.schedule(2, false);
        assert_eq!(s.remove(4), Some(2));
        assert_eq!(s.locate(4), None);
        s.make_runnable(1, 4, Class::Background, 0, false);
        assert_eq!(s.remove(4), None);
    }

    /// Random operations on 4 CPUs (two SMT pairs), 3 domains and random
    /// pinning, checking after each one:
    /// - every live task is in exactly one place, and none is lost;
    /// - a dispatch is of the highest class the CPU may take;
    /// - pinned tasks never move;
    /// - a non-evicting CPU never runs speculative work next to another
    ///   domain;
    /// - the violation counter stays 0.
    #[test]
    fn randomized_invariants() {
        const CPUS: usize = 4;
        let mut s: SmpScheduler<u32, u8> = SmpScheduler::new(CPUS, IDLE, 3);
        s.set_siblings(0, 1);
        s.set_siblings(2, 3);
        let mut live: BTreeSet<u32> = BTreeSet::new();
        let mut pin: [Option<usize>; 17] = [None; 17];
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for step in 0..100_000 {
            let cpu = (next() % CPUS as u64) as usize;
            let id = 1 + (next() % 16) as u32;
            match next() % 6 {
                0 | 1 => {
                    let class = Class::ALL[(next() % 4) as usize];
                    let dom = (next() % 3) as u8;
                    let pinned = next() % 4 == 0;
                    if s.locate(id).is_none() {
                        pin[id as usize] = pinned.then_some(cpu);
                    }
                    s.make_runnable(cpu, id, class, dom, pinned);
                    live.insert(id);
                }
                2 => {
                    s.remove(id);
                    live.remove(&id);
                }
                3 => {
                    if s.tick(cpu) {
                        s.schedule(cpu, true);
                    }
                }
                _ => {
                    let keep = next() % 2 == 0;
                    if !keep && let Some(r) = s.current(cpu) {
                        live.remove(&r.id);
                    }
                    let d = s.schedule(cpu, keep);
                    match d.class {
                        Some(k) => assert!(
                            !s.higher_takeable(cpu, k),
                            "step {step}: dispatched {k:?} with higher work takeable"
                        ),
                        None => {
                            for k in Class::ALL {
                                assert!(
                                    s.find(cpu, k).is_none(),
                                    "step {step}: idle with {k:?} takeable"
                                );
                            }
                        }
                    }
                }
            }
            // Every live task is in exactly one place; pinned ones stay put.
            let mut seen = [0u32; 17];
            for (i, c) in s.cpus.iter().enumerate() {
                if let Some(r) = c.current {
                    seen[r.id as usize] += 1;
                    if let Some(p) = pin[r.id as usize] {
                        assert_eq!(p, i, "step {step}: pinned task {} moved", r.id);
                    }
                }
                for q in &c.queues {
                    for e in q {
                        seen[e.id as usize] += 1;
                        if let Some(p) = pin[e.id as usize] {
                            assert_eq!(p, i, "step {step}: pinned task {} moved", e.id);
                        }
                    }
                }
            }
            for id in 1..=16u32 {
                let want = u32::from(live.contains(&id));
                assert_eq!(seen[id as usize], want, "step {step}: task {id}");
            }
            // Core scheduling.
            for cpu in 0..CPUS {
                let c = &s.cpus[cpu];
                if let Some(r) = c.current
                    && r.class == Class::Speculative
                    && !c.evicting
                {
                    let sib = s.cpus[c.sibling.unwrap()].current;
                    assert!(
                        sib.is_none_or(|x| x.dom == r.dom),
                        "step {step}: cpu {cpu} speculates for {} next to {:?}",
                        r.dom,
                        sib
                    );
                }
            }
        }
        let st = s.stats();
        assert_eq!(st.sched.priority_violations, 0);
        assert!(st.steals > 0 && st.evictions > 0, "{st:?}");
    }
}
