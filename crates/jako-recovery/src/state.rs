// SPDX-License-Identifier: GPL-2.0-only
//! The speculative-branch state machine (ARCHITECTURE §6, §9).
//!
//! ```text
//! Admitted --Start--> Running --Park--> Parked --Commit--> Committed
//!                        ^                 |
//!                        +-----Resume------+
//! any non-terminal state --Abort--> Aborted
//! ```
//!
//! A branch commits only from `Parked`: it has stopped, and its read-set
//! and result are complete (commit check 5). `Committed` and `Aborted` are
//! terminal.

/// State of a speculative branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BranchState {
    /// Admitted, not yet run.
    Admitted,
    /// Executing.
    Running,
    /// Stopped with its result, waiting for the real request.
    Parked,
    /// Its result was adopted (terminal).
    Committed,
    /// Discarded (terminal).
    Aborted,
}

/// An event that moves a branch between states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    /// Begin executing.
    Start,
    /// Stop with a result (or before an effectful operation).
    Park,
    /// Continue a parked branch (for example, after a budget refill).
    Resume,
    /// Adopt the result.
    Commit,
    /// Discard the branch.
    Abort,
}

/// An event that is not allowed in the current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidTransition {
    /// The state the branch was in.
    pub from: BranchState,
    /// The rejected event.
    pub event: Event,
}

impl BranchState {
    /// All states.
    pub const ALL: [BranchState; 5] = [
        BranchState::Admitted,
        BranchState::Running,
        BranchState::Parked,
        BranchState::Committed,
        BranchState::Aborted,
    ];

    /// Whether no event can leave this state.
    pub const fn is_terminal(self) -> bool {
        matches!(self, BranchState::Committed | BranchState::Aborted)
    }

    /// The state after `event`, or an error if `event` is not allowed here.
    pub const fn apply(self, event: Event) -> Result<BranchState, InvalidTransition> {
        use BranchState::*;
        match (self, event) {
            (Admitted, Event::Start) => Ok(Running),
            (Running, Event::Park) => Ok(Parked),
            (Parked, Event::Resume) => Ok(Running),
            (Parked, Event::Commit) => Ok(Committed),
            (Admitted | Running | Parked, Event::Abort) => Ok(Aborted),
            (from, event) => Err(InvalidTransition { from, event }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EVENTS: [Event; 5] = [
        Event::Start,
        Event::Park,
        Event::Resume,
        Event::Commit,
        Event::Abort,
    ];

    /// The full transition table, spelled out.
    #[test]
    fn transition_table() {
        use BranchState::*;
        let allowed = [
            (Admitted, Event::Start, Running),
            (Running, Event::Park, Parked),
            (Parked, Event::Resume, Running),
            (Parked, Event::Commit, Committed),
            (Admitted, Event::Abort, Aborted),
            (Running, Event::Abort, Aborted),
            (Parked, Event::Abort, Aborted),
        ];
        for from in BranchState::ALL {
            for event in EVENTS {
                let expected = allowed
                    .iter()
                    .find(|&&(f, e, _)| f == from && e == event)
                    .map(|&(_, _, to)| to);
                match expected {
                    Some(to) => assert_eq!(from.apply(event), Ok(to)),
                    None => assert_eq!(from.apply(event), Err(InvalidTransition { from, event })),
                }
            }
        }
    }

    #[test]
    fn terminal_states_have_no_exits() {
        for s in BranchState::ALL {
            let exits = EVENTS.iter().filter(|&&e| s.apply(e).is_ok()).count();
            assert_eq!(s.is_terminal(), exits == 0, "{s:?}");
        }
    }

    #[test]
    fn commit_only_from_parked() {
        for s in BranchState::ALL {
            assert_eq!(s.apply(Event::Commit).is_ok(), s == BranchState::Parked);
        }
    }
}
