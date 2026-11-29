// SPDX-License-Identifier: GPL-2.0-only
//! The budget governor (ARCHITECTURE §10): CPU tokens for speculation,
//! issued each period from power, thermal and waste inputs.
//!
//! Each period starts with a fresh allowance; unused tokens do not carry
//! over. The rules, applied to the configured base (`spec_budget`):
//! - battery at or below [`LOW_BATTERY_PCT`], or a critical temperature:
//!   0 tokens;
//! - on battery: half;
//! - hot: a quarter;
//! - a waste ratio (aborted / finished branches) above 90%: 0; above 70%: a
//!   quarter.
//!
//! The reductions multiply. A base of 0 (`spec_budget=0`) always gives 0
//! tokens, so no speculative work is ever dispatched (M6 criterion (d)).

/// Battery level at or below which speculation stops.
pub const LOW_BATTERY_PCT: u8 = 20;

/// Thermal state reported by the platform (simulated in QEMU).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Thermal {
    /// No pressure.
    #[default]
    Normal,
    /// Throttling: speculate less.
    Hot,
    /// Critical: stop speculating.
    Critical,
}

/// Inputs for one period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GovernorInputs {
    /// Running on battery.
    pub on_battery: bool,
    /// Battery charge, 0..=100.
    pub battery_pct: u8,
    /// Thermal state.
    pub thermal: Thermal,
    /// Aborted / (committed + aborted) over recent branches, in basis points.
    pub waste_bp: u16,
}

impl Default for GovernorInputs {
    fn default() -> Self {
        Self {
            on_battery: false,
            battery_pct: 100,
            thermal: Thermal::Normal,
            waste_bp: 0,
        }
    }
}

/// Speculative CPU tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Governor {
    base: u32,
    tokens: u32,
    inputs: GovernorInputs,
}

impl Governor {
    /// A governor issuing at most `base` tokens per period. The first
    /// period starts full.
    pub fn new(base: u32) -> Self {
        let inputs = GovernorInputs::default();
        Self {
            base,
            tokens: allowance(base, inputs),
            inputs,
        }
    }

    /// The allowance for a period with these inputs.
    pub fn allowance(&self, inputs: GovernorInputs) -> u32 {
        allowance(self.base, inputs)
    }

    /// Start a new period with `inputs`. Returns the new allowance.
    pub fn refill(&mut self, inputs: GovernorInputs) -> u32 {
        self.inputs = inputs;
        self.tokens = allowance(self.base, inputs);
        self.tokens
    }

    /// Tokens left in this period.
    pub fn tokens(&self) -> u32 {
        self.tokens
    }

    /// The inputs of the current period.
    pub fn inputs(&self) -> GovernorInputs {
        self.inputs
    }

    /// Spend `cost` tokens, if that many are left.
    pub fn try_spend(&mut self, cost: u32) -> bool {
        match self.tokens.checked_sub(cost) {
            Some(left) => {
                self.tokens = left;
                true
            }
            None => false,
        }
    }
}

fn allowance(base: u32, i: GovernorInputs) -> u32 {
    if (i.on_battery && i.battery_pct <= LOW_BATTERY_PCT)
        || i.thermal == Thermal::Critical
        || i.waste_bp > 9_000
    {
        return 0;
    }
    let mut a = base;
    if i.on_battery {
        a /= 2;
    }
    if i.thermal == Thermal::Hot {
        a /= 4;
    }
    if i.waste_bp > 7_000 {
        a /= 4;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        let g = Governor::new(1000);
        let base = GovernorInputs::default();
        assert_eq!(g.allowance(base), 1000);
        let battery = GovernorInputs {
            on_battery: true,
            battery_pct: 80,
            ..base
        };
        assert_eq!(g.allowance(battery), 500);
        assert_eq!(
            g.allowance(GovernorInputs {
                battery_pct: 20,
                ..battery
            }),
            0
        );
        let hot = GovernorInputs {
            thermal: Thermal::Hot,
            ..base
        };
        assert_eq!(g.allowance(hot), 250);
        assert_eq!(
            g.allowance(GovernorInputs {
                thermal: Thermal::Critical,
                ..base
            }),
            0
        );
        assert_eq!(
            g.allowance(GovernorInputs {
                waste_bp: 7_500,
                ..battery
            }),
            125
        );
        assert_eq!(
            g.allowance(GovernorInputs {
                waste_bp: 9_500,
                ..base
            }),
            0
        );
    }

    #[test]
    fn zero_budget_never_spends() {
        let mut g = Governor::new(0);
        assert!(!g.try_spend(1));
        g.refill(GovernorInputs::default());
        assert_eq!(g.tokens(), 0);
        assert!(g.try_spend(0));
    }

    #[test]
    fn spending_and_refill() {
        let mut g = Governor::new(10);
        assert!(g.try_spend(7));
        assert!(!g.try_spend(4));
        assert!(g.try_spend(3));
        assert_eq!(g.tokens(), 0);
        assert_eq!(g.refill(GovernorInputs::default()), 10);
    }
}
