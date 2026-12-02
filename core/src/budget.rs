//! Aegis-Budget: Predictive Token & Cost Controller for Autonomous Agent Harnesses (Paper 112).
//!
//! Tracks per-turn and per-session token & USD velocity via EWMA and transitions smoothly across
//! four operating regimes (`Nominal -> Compact -> Economize -> HardStop`) *before* hitting a hard
//! context cliff or cost ceiling.

use serde::{Deserialize, Serialize};

/// Control regime emitted by `BudgetController::evaluate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BudgetRegime {
    /// Plenty of context and cost headroom; run normally.
    Nominal,
    /// >= 65% utilization: proactively compact older tool results.
    Compact,
    /// >= 80% utilization: lower reasoning effort and prefer System-1 routing.
    Economize,
    /// >= 95% utilization: stop issuing new tool calls and force a final synthesis.
    HardStop,
}

/// Hard caps and transition thresholds for one session/turn.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BudgetPolicy {
    /// Maximum context window tokens (e.g., 160_000).
    pub max_context_tokens: u64,
    /// Maximum USD spend for the session (0.0 = unlimited).
    pub max_usd: f64,
    /// EWMA smoothing factor `alpha in (0, 1]` for per-step token velocity.
    pub ewma_alpha: f64,
    pub compact_at: f64,
    pub economize_at: f64,
    pub hard_stop_at: f64,
}

impl Default for BudgetPolicy {
    fn default() -> Self {
        Self {
            max_context_tokens: 160_000,
            max_usd: 2.0,
            ewma_alpha: 0.35,
            compact_at: 0.65,
            economize_at: 0.80,
            hard_stop_at: 0.95,
        }
    }
}

/// Snapshot of live utilization and forecast.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BudgetStatus {
    pub regime: BudgetRegime,
    pub context_used: u64,
    pub context_ratio: f64,
    pub usd_spent: f64,
    pub usd_ratio: f64,
    pub pressure: f64,
    pub ewma_tokens_per_step: f64,
    pub estimated_remaining_steps: Option<u64>,
    pub steps: u64,
}

/// Stateful per-session predictive budget controller.
pub struct BudgetController {
    policy: BudgetPolicy,
    context_used: u64,
    usd_spent: f64,
    ewma_tokens_per_step: f64,
    steps: u64,
}

impl Default for BudgetController {
    fn default() -> Self {
        Self::new(BudgetPolicy::default())
    }
}

impl BudgetController {
    pub fn new(policy: BudgetPolicy) -> Self {
        Self {
            policy,
            context_used: 0,
            usd_spent: 0.0,
            ewma_tokens_per_step: 0.0,
            steps: 0,
        }
    }

    /// Records one completed LLM/tool step and returns the updated `BudgetStatus`.
    pub fn record_step(&mut self, current_context_tokens: u64, delta_tokens: u64, delta_usd: f64) -> BudgetStatus {
        self.context_used = current_context_tokens;
        self.usd_spent = (self.usd_spent + delta_usd.max(0.0)).max(0.0);
        let d = delta_tokens as f64;
        if self.steps == 0 {
            self.ewma_tokens_per_step = d;
        } else {
            let a = self.policy.ewma_alpha.clamp(0.05, 1.0);
            self.ewma_tokens_per_step = a * d + (1.0 - a) * self.ewma_tokens_per_step;
        }
        self.steps += 1;
        self.status()
    }

    /// Updates `context_used` after a compaction pass frees tokens.
    pub fn note_compacted(&mut self, new_context_tokens: u64) {
        self.context_used = new_context_tokens;
    }

    pub fn status(&self) -> BudgetStatus {
        let ctx_ratio = if self.policy.max_context_tokens == 0 {
            0.0
        } else {
            (self.context_used as f64 / self.policy.max_context_tokens as f64).clamp(0.0, 2.0)
        };
        let usd_ratio = if self.policy.max_usd <= 0.0 {
            0.0
        } else {
            (self.usd_spent / self.policy.max_usd).clamp(0.0, 2.0)
        };
        let pressure = ctx_ratio.max(usd_ratio);
        let regime = if pressure >= self.policy.hard_stop_at {
            BudgetRegime::HardStop
        } else if pressure >= self.policy.economize_at {
            BudgetRegime::Economize
        } else if pressure >= self.policy.compact_at {
            BudgetRegime::Compact
        } else {
            BudgetRegime::Nominal
        };

        let estimated_remaining_steps = if self.ewma_tokens_per_step > 1.0 && self.policy.max_context_tokens > 0 {
            let rem = self.policy.max_context_tokens.saturating_sub(self.context_used) as f64;
            Some((rem / self.ewma_tokens_per_step).floor() as u64)
        } else {
            None
        };

        BudgetStatus {
            regime,
            context_used: self.context_used,
            context_ratio: (ctx_ratio * 1000.0).round() / 1000.0,
            usd_spent: (self.usd_spent * 10000.0).round() / 10000.0,
            usd_ratio: (usd_ratio * 1000.0).round() / 1000.0,
            pressure: (pressure * 1000.0).round() / 1000.0,
            ewma_tokens_per_step: self.ewma_tokens_per_step.round(),
            estimated_remaining_steps,
            steps: self.steps,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions_cleanly_through_all_four_regimes_and_recovers_after_compaction() {
        let mut ctrl = BudgetController::new(BudgetPolicy {
            max_context_tokens: 100_000,
            max_usd: 1.0,
            ..BudgetPolicy::default()
        });

        let s1 = ctrl.record_step(30_000, 10_000, 0.10);
        assert_eq!(s1.regime, BudgetRegime::Nominal);
        assert_eq!(s1.estimated_remaining_steps, Some(7));

        let s2 = ctrl.record_step(70_000, 10_000, 0.10);
        assert_eq!(s2.regime, BudgetRegime::Compact);

        // Compaction drops context back to 45k -> returns to Nominal!
        ctrl.note_compacted(45_000);
        assert_eq!(ctrl.status().regime, BudgetRegime::Nominal);

        // Cost pressure alone triggers Economize and then HardStop even with low context.
        let s3 = ctrl.record_step(46_000, 1_000, 0.65); // total $0.85
        assert_eq!(s3.regime, BudgetRegime::Economize);

        let s4 = ctrl.record_step(47_000, 1_000, 0.12); // total $0.97
        assert_eq!(s4.regime, BudgetRegime::HardStop);
    }
}
