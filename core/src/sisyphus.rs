//! Sisyphus-Breaker: Spectral Loop Detection & Orthogonal Strategy Injection (Paper 110).
//!
//! Standard repeat guards catch only identical consecutive tool calls. Autonomous agents frequently
//! fall into multi-step oscillatory cycles (`grep -> read -> edit -> fail -> grep -> read -> edit`,
//! period `p in 1..=4`) or error stagnation (repeatedly mutating the same resource while hitting the
//! same error signature).
//!
//! `SisyphusMonitor` tracks a bounded sliding window of structural step fingerprints
//! `(tool, resource_key, ok, error_sig)` in O(W) time and emits a `LoopDiagnosis` paired with an
//! orthogonal `StrategyAction` (switch tool family, force diagnostic read, or escalate to System-2)
//! instead of letting the agent burn tokens indefinitely.

use crate::mitosbridge::resource_key;
use serde_json::Value;
use std::collections::VecDeque;

/// Broad tool family used to suggest an orthogonal strategy when stuck.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ToolFamily {
    Inspect,
    Mutate,
    Execute,
    Memory,
    Other,
}

pub fn tool_family(tool: &str) -> ToolFamily {
    match tool {
        "read" | "outline" | "tree" | "grep" | "find" | "git_diff" | "git_status" | "git_log" => ToolFamily::Inspect,
        "edit" | "write" | "undo" => ToolFamily::Mutate,
        "run" | "test" | "screen" | "http_request" => ToolFamily::Execute,
        "memory_go" | "memory_find" | "memory_get" | "memory_note" | "board_read" => ToolFamily::Memory,
        _ => ToolFamily::Other,
    }
}

/// Compact structural fingerprint of one executed tool step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StepRecord {
    pub tool: String,
    pub family: ToolFamily,
    pub resource: Option<String>,
    pub ok: bool,
    pub error_sig: Option<String>,
}

impl StepRecord {
    pub fn new(tool: &str, args: &Value, ok: bool, error_text: Option<&str>) -> Self {
        let error_sig = if ok {
            None
        } else {
            error_text.map(normalize_error_sig).filter(|s| !s.is_empty())
        };
        Self {
            tool: tool.to_string(),
            family: tool_family(tool),
            resource: resource_key(tool, args),
            ok,
            error_sig,
        }
    }

    fn structural_key(&self) -> (&str, Option<&str>, bool) {
        (&self.tool, self.resource.as_deref(), self.ok)
    }
}

/// Normalizes an error message into a short stable signature (first non-empty line, digits collapsed).
pub fn normalize_error_sig(err: &str) -> String {
    let first = err
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out = String::with_capacity(first.len().min(96));
    let mut prev_digit = false;
    for c in first.chars() {
        if out.len() >= 96 {
            break;
        }
        if c.is_ascii_digit() {
            if !prev_digit {
                out.push('#');
                prev_digit = true;
            }
        } else {
            prev_digit = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// Diagnosed Sisyphus loop pattern.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopDiagnosis {
    Healthy,
    /// Identical structural step repeated `count` times in a row.
    ExactRepeat { tool: String, count: usize },
    /// Periodic cycle of length `period in 2..=4` repeated at least `repeats` full times.
    OscillatoryCycle { period: usize, repeats: usize },
    /// Same error signature observed `count` times in the recent window without recovery.
    ErrorStagnation { error_sig: String, count: usize },
}

/// Orthogonal intervention recommended when a loop is detected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StrategyAction {
    Continue,
    /// Inject a system hint forcing a different tool family (e.g. stop editing, inspect/diagnose first).
    InjectOrthogonalHint {
        avoid_family: ToolFamily,
        prompt: String,
    },
    /// Escalate the turn to a stronger System-2 model or ask the user for clarification.
    Escalate { reason: String },
}

/// Sliding-window loop monitor for one agent turn/session.
pub struct SisyphusMonitor {
    window: VecDeque<StepRecord>,
    max_window: usize,
    exact_threshold: usize,
    stagnation_threshold: usize,
    interventions: usize,
}

impl Default for SisyphusMonitor {
    fn default() -> Self {
        Self::new(24, 3, 3)
    }
}

impl SisyphusMonitor {
    pub fn new(max_window: usize, exact_threshold: usize, stagnation_threshold: usize) -> Self {
        Self {
            window: VecDeque::with_capacity(max_window.max(8)),
            max_window: max_window.max(8),
            exact_threshold: exact_threshold.max(2),
            stagnation_threshold: stagnation_threshold.max(2),
            interventions: 0,
        }
    }

    pub fn reset(&mut self) {
        self.window.clear();
        self.interventions = 0;
    }

    pub fn interventions(&self) -> usize {
        self.interventions
    }

    /// Records a step and returns `(LoopDiagnosis, StrategyAction)`.
    pub fn record(&mut self, step: StepRecord) -> (LoopDiagnosis, StrategyAction) {
        if self.window.len() >= self.max_window {
            self.window.pop_front();
        }
        self.window.push_back(step);
        let diag = self.diagnose();
        let action = match &diag {
            LoopDiagnosis::Healthy => StrategyAction::Continue,
            LoopDiagnosis::ExactRepeat { tool, count } => {
                self.interventions += 1;
                if self.interventions >= 2 {
                    StrategyAction::Escalate {
                        reason: format!("repeated {} {}x after prior orthogonal hint", tool, count),
                    }
                } else {
                    let fam = tool_family(tool);
                    StrategyAction::InjectOrthogonalHint {
                        avoid_family: fam,
                        prompt: format!(
                            "SISYPHUS: You called `{}` {} times with the same target/outcome. Switch strategy: do not repeat {:?} calls; inspect the root cause or change approach.",
                            tool, count, fam
                        ),
                    }
                }
            }
            LoopDiagnosis::OscillatoryCycle { period, repeats } => {
                self.interventions += 1;
                if self.interventions >= 2 {
                    StrategyAction::Escalate {
                        reason: format!("oscillatory cycle (period={}, repeats={}) persisted", period, repeats),
                    }
                } else {
                    let last_fam = self.window.back().map(|s| s.family).unwrap_or(ToolFamily::Other);
                    StrategyAction::InjectOrthogonalHint {
                        avoid_family: last_fam,
                        prompt: format!(
                            "SISYPHUS: Detected a {}-step oscillatory loop repeated {} times. Break the cycle: summarize what failed and try a different tool family or hypothesis.",
                            period, repeats
                        ),
                    }
                }
            }
            LoopDiagnosis::ErrorStagnation { error_sig, count } => {
                self.interventions += 1;
                if self.interventions >= 2 {
                    StrategyAction::Escalate {
                        reason: format!("error stagnation ({}x): {}", count, error_sig),
                    }
                } else {
                    StrategyAction::InjectOrthogonalHint {
                        avoid_family: ToolFamily::Mutate,
                        prompt: format!(
                            "SISYPHUS: Same error occurred {} times (`{}`). Pause editing and inspect the underlying file/state before retrying.",
                            count, error_sig
                        ),
                    }
                }
            }
        };
        (diag, action)
    }

    /// Runs O(W) exact-repeat, periodic-cycle (`p in 2..=4`), and error-stagnation checks.
    pub fn diagnose(&self) -> LoopDiagnosis {
        let n = self.window.len();
        if n == 0 {
            return LoopDiagnosis::Healthy;
        }
        let last = &self.window[n - 1];

        // 1. Exact consecutive structural repeat (period = 1)
        let mut exact = 1usize;
        for i in (0..n - 1).rev() {
            if self.window[i].structural_key() == last.structural_key() {
                exact += 1;
            } else {
                break;
            }
        }
        if exact >= self.exact_threshold {
            return LoopDiagnosis::ExactRepeat {
                tool: last.tool.clone(),
                count: exact,
            };
        }

        // 2. Oscillatory cycle detection for periods p in 2..=4 (at least 2 full consecutive repetitions)
        for p in 2..=4 {
            if n >= 2 * p {
                let mut matched_blocks = 1usize;
                let mut pos = n - p;
                while pos >= p {
                    let block_eq = (0..p).all(|k| {
                        self.window[pos - p + k].structural_key() == self.window[n - p + k].structural_key()
                    });
                    if block_eq {
                        matched_blocks += 1;
                        pos -= p;
                    } else {
                        break;
                    }
                }
                if matched_blocks >= 2 {
                    return LoopDiagnosis::OscillatoryCycle {
                        period: p,
                        repeats: matched_blocks,
                    };
                }
            }
        }

        // 3. Error stagnation (same normalized error signature repeated >= threshold in recent 8 steps)
        if let Some(sig) = &last.error_sig {
            let recent_start = n.saturating_sub(8);
            let count = self.window.iter().skip(recent_start)
                .filter(|s| s.error_sig.as_deref() == Some(sig.as_str()))
                .count();
            if count >= self.stagnation_threshold {
                return LoopDiagnosis::ErrorStagnation {
                    error_sig: sig.clone(),
                    count,
                };
            }
        }

        LoopDiagnosis::Healthy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_period_2_and_period_3_oscillatory_cycles() {
        let mut mon = SisyphusMonitor::default();
        // Period-2 cycle: read(a.rs) -> edit(a.rs) -> read(a.rs) -> edit(a.rs)
        let r = || StepRecord::new("read", &json!({"path": "src/a.rs"}), true, None);
        let e = || StepRecord::new("edit", &json!({"path": "src/a.rs"}), false, Some("no match"));

        assert_eq!(mon.record(r()).0, LoopDiagnosis::Healthy);
        assert_eq!(mon.record(e()).0, LoopDiagnosis::Healthy);
        assert_eq!(mon.record(r()).0, LoopDiagnosis::Healthy);
        let (diag, act) = mon.record(e());
        assert_eq!(diag, LoopDiagnosis::OscillatoryCycle { period: 2, repeats: 2 });
        assert!(matches!(act, StrategyAction::InjectOrthogonalHint { .. }));

        // If the agent ignores the orthogonal hint and loops again -> Escalate!
        mon.record(r());
        let (_, act2) = mon.record(e());
        assert!(matches!(act2, StrategyAction::Escalate { .. }));
    }

    #[test]
    fn detects_error_stagnation_even_across_different_tools() {
        let mut mon = SisyphusMonitor::default();
        let s1 = StepRecord::new("run", &json!({"cmd": "cargo test"}), false, Some("error[E0308]: mismatched types at line 42"));
        let s2 = StepRecord::new("edit", &json!({"path": "src/a.rs"}), true, None);
        let s3 = StepRecord::new("run", &json!({"cmd": "cargo test"}), false, Some("error[E0308]: mismatched types at line 49"));
        let s4 = StepRecord::new("edit", &json!({"path": "src/b.rs"}), true, None);
        let s5 = StepRecord::new("run", &json!({"cmd": "cargo test"}), false, Some("error[E0308]: mismatched types at line 55"));

        assert_eq!(mon.record(s1).0, LoopDiagnosis::Healthy);
        assert_eq!(mon.record(s2).0, LoopDiagnosis::Healthy);
        assert_eq!(mon.record(s3).0, LoopDiagnosis::Healthy);
        assert_eq!(mon.record(s4).0, LoopDiagnosis::Healthy);
        let (diag, act) = mon.record(s5);
        assert!(matches!(diag, LoopDiagnosis::ErrorStagnation { count: 3, .. }));
        assert!(matches!(act, StrategyAction::InjectOrthogonalHint { avoid_family: ToolFamily::Mutate, .. }));
    }

    #[test]
    fn healthy_progress_triggers_no_intervention() {
        let mut mon = SisyphusMonitor::default();
        for (tool, path) in [("tree", "."), ("grep", "src/a.rs"), ("read", "src/a.rs"), ("edit", "src/a.rs"), ("run", "cargo test")] {
            let (diag, act) = mon.record(StepRecord::new(tool, &json!({"path": path}), true, None));
            assert_eq!(diag, LoopDiagnosis::Healthy);
            assert_eq!(act, StrategyAction::Continue);
        }
        assert_eq!(mon.interventions(), 0);
    }
}
