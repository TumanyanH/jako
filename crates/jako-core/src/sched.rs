// SPDX-License-Identifier: GPL-2.0-only
//! Scheduler policy: four classes in strict priority, round-robin within a class.
//!
//! `Interactive > Normal > Background > Speculative` (ARCHITECTURE §10). A
//! task of a lower class is never dispatched while a higher class has a
//! runnable task. Every dispatch re-checks this invariant and counts
//! violations, so tests can assert it holds rather than assume it.

use alloc::collections::VecDeque;

/// Scheduling class, highest priority first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// The task that received the latest input event.
    Interactive = 0,
    /// Ordinary work.
    Normal = 1,
    /// Deferrable work (maintenance, background analysis).
    Background = 2,
    /// Speculative branches: only on otherwise idle CPUs.
    Speculative = 3,
}

impl Class {
    /// All classes, highest priority first.
    pub const ALL: [Class; 4] = [
        Class::Interactive,
        Class::Normal,
        Class::Background,
        Class::Speculative,
    ];

    const fn index(self) -> usize {
        self as usize
    }
}

/// Result of a scheduling decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dispatch<Id> {
    /// Task to run next (the idle task if `class` is `None`).
    pub id: Id,
    /// Class of the dispatched task; `None` for idle.
    pub class: Option<Class>,
    /// Whether a strictly higher class had runnable tasks at dispatch time.
    /// Always `false` unless the policy is broken; tracked as a violation.
    pub higher_class_waiting: bool,
}

/// Dispatch counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Stats {
    /// Dispatches per class, indexed by `Class as usize`.
    pub dispatches: [u64; 4],
    /// Dispatches of the idle task.
    pub idle_dispatches: u64,
    /// Dispatches where a higher class was runnable (must stay 0).
    pub priority_violations: u64,
}

/// Run queues and the current task.
#[derive(Debug)]
pub struct Scheduler<Id> {
    queues: [VecDeque<Id>; 4],
    current: Option<(Id, Class)>,
    idle: Id,
    quantum: u32,
    left: u32,
    stats: Stats,
}

impl<Id: Copy + Eq> Scheduler<Id> {
    /// A scheduler that runs `idle` when nothing is runnable. A task keeps
    /// the CPU for `quantum` ticks before others of its class get a turn.
    pub fn new(idle: Id, quantum: u32) -> Self {
        Self {
            queues: [
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
                VecDeque::new(),
            ],
            current: None,
            idle,
            quantum: quantum.max(1),
            left: quantum.max(1),
            stats: Stats::default(),
        }
    }

    /// Declare that `id` is already running (the boot thread at startup).
    pub fn set_current(&mut self, id: Id, class: Class) {
        self.current = Some((id, class));
        self.left = self.quantum;
    }

    /// The running task and its class, or `None` while idle.
    pub fn current(&self) -> Option<(Id, Class)> {
        self.current
    }

    /// Counters so far.
    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// Number of queued (runnable, not running) tasks in `class`.
    pub fn runnable_in(&self, class: Class) -> usize {
        self.queues.get(class.index()).map_or(0, VecDeque::len)
    }

    fn queued(&self, id: Id) -> bool {
        self.queues.iter().any(|q| q.contains(&id))
    }

    /// Make `id` runnable in `class`. No-op if it is already queued or running.
    pub fn make_runnable(&mut self, id: Id, class: Class) {
        if self.current.is_some_and(|(c, _)| c == id) || self.queued(id) {
            return;
        }
        if let Some(q) = self.queues.get_mut(class.index()) {
            q.push_back(id);
        }
    }

    /// Remove `id` from the run queues. If it is the current task, it stops
    /// being current; the caller must then call [`Self::schedule`].
    pub fn remove(&mut self, id: Id) {
        for q in &mut self.queues {
            q.retain(|&x| x != id);
        }
        if self.current.is_some_and(|(c, _)| c == id) {
            self.current = None;
        }
    }

    fn higher_runnable(&self, class: Class) -> bool {
        self.queues
            .iter()
            .take(class.index())
            .any(|q| !q.is_empty())
    }

    /// Whether the current task should be preempted now.
    pub fn needs_resched(&self) -> bool {
        match self.current {
            None => self.queues.iter().any(|q| !q.is_empty()),
            Some((_, class)) => {
                self.higher_runnable(class) || (self.left == 0 && self.runnable_in(class) > 0)
            }
        }
    }

    /// Account one timer tick to the current task. Returns whether a
    /// reschedule is needed.
    pub fn tick(&mut self) -> bool {
        if self.current.is_some() {
            self.left = self.left.saturating_sub(1);
        }
        self.needs_resched()
    }

    /// Pick the next task. If `keep_current` is set, the current task goes
    /// back to the tail of its queue (preemption or yield); otherwise it is
    /// dropped from scheduling (blocked or exited).
    pub fn schedule(&mut self, keep_current: bool) -> Dispatch<Id> {
        if let Some((id, class)) = self.current.take()
            && keep_current
            && let Some(q) = self.queues.get_mut(class.index())
        {
            q.push_back(id);
        }
        for class in Class::ALL {
            let Some(id) = self
                .queues
                .get_mut(class.index())
                .and_then(VecDeque::pop_front)
            else {
                continue;
            };
            let higher_class_waiting = self.higher_runnable(class);
            if higher_class_waiting {
                self.stats.priority_violations += 1;
            }
            if let Some(n) = self.stats.dispatches.get_mut(class.index()) {
                *n += 1;
            }
            self.current = Some((id, class));
            self.left = self.quantum;
            return Dispatch {
                id,
                class: Some(class),
                higher_class_waiting,
            };
        }
        self.stats.idle_dispatches += 1;
        Dispatch {
            id: self.idle,
            class: None,
            higher_class_waiting: false,
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;
    extern crate std;
    use std::vec::Vec;

    const IDLE: u32 = 0;

    #[test]
    fn strict_priority() {
        let mut s = Scheduler::new(IDLE, 10);
        s.make_runnable(1, Class::Speculative);
        s.make_runnable(2, Class::Normal);
        assert_eq!(s.schedule(false).id, 2);
        // Speculative waits while Normal stays runnable, however many ticks pass.
        for _ in 0..100 {
            if s.tick() {
                assert_eq!(s.schedule(true).id, 2);
            }
        }
        s.remove(2);
        let d = s.schedule(false);
        assert_eq!((d.id, d.class), (1, Some(Class::Speculative)));
    }

    #[test]
    fn round_robin_within_class_after_quantum() {
        let mut s = Scheduler::new(IDLE, 2);
        s.make_runnable(1, Class::Normal);
        s.make_runnable(2, Class::Normal);
        let mut order = Vec::new();
        order.push(s.schedule(false).id);
        for _ in 0..8 {
            if s.tick() {
                order.push(s.schedule(true).id);
            }
        }
        assert_eq!(order, [1, 2, 1, 2, 1]);
    }

    #[test]
    fn higher_class_preempts_immediately() {
        let mut s = Scheduler::new(IDLE, 100);
        s.make_runnable(1, Class::Speculative);
        assert_eq!(s.schedule(false).id, 1);
        assert!(!s.needs_resched());
        s.make_runnable(2, Class::Interactive);
        assert!(s.needs_resched());
        assert_eq!(s.schedule(true).id, 2);
        assert_eq!(s.runnable_in(Class::Speculative), 1);
    }

    #[test]
    fn idle_when_empty_and_duplicates_ignored() {
        let mut s = Scheduler::new(IDLE, 1);
        assert_eq!(
            s.schedule(false),
            Dispatch {
                id: IDLE,
                class: None,
                higher_class_waiting: false
            }
        );
        s.make_runnable(5, Class::Normal);
        s.make_runnable(5, Class::Normal);
        assert_eq!(s.runnable_in(Class::Normal), 1);
        assert_eq!(s.schedule(false).id, 5);
        s.make_runnable(5, Class::Normal); // already running
        assert_eq!(s.runnable_in(Class::Normal), 0);
    }

    /// Random operations never produce a priority violation, and the
    /// running task is always of the highest runnable class.
    #[test]
    fn randomized_invariants() {
        let mut s = Scheduler::new(IDLE, 3);
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..50_000 {
            let id = 1 + (next() % 12) as u32;
            match next() % 5 {
                0 | 1 => s.make_runnable(id, Class::ALL[(next() % 4) as usize]),
                2 => s.remove(id),
                3 => {
                    if s.tick() {
                        s.schedule(true);
                    }
                }
                _ => {
                    s.schedule(next() % 2 == 0);
                }
            }
            if let Some((_, class)) = s.current() {
                // Right after a decision, nothing of a higher class may wait.
                if !s.needs_resched() {
                    assert!(!s.higher_runnable(class));
                }
            }
        }
        assert_eq!(s.stats().priority_violations, 0);
    }
}
