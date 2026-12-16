//! System-1 Conformal Cascade Gate (Paper 108).
//!
//! Decides in microseconds whether a fast local System-1 model (e.g., Nostos-0.6B, Utis-Privacy,
//! or a speculative router) is confident enough to act directly, or must abstain and escalate to
//! the System-2 frontier model.
//!
//! Uses Split Conformal Prediction over temperature-calibrated softmax probabilities combined with
//! normalized Shannon entropy and top-1/top-2 logit margin so the miscoverage rate is bounded by
//! `alpha` on exchangeable calibration data.

use serde::{Deserialize, Serialize};

/// Outcome of the System-1 gate.
#[derive(Clone, Debug, PartialEq)]
pub enum CascadeDecision {
    /// System-1 prediction is calibrated and safe to execute directly.
    Accept {
        class_idx: usize,
        prob: f32,
        entropy: f32,
        margin: f32,
    },
    /// Prediction is too uncertain or nonconforming; escalate to System-2.
    Escalate {
        reason: EscalateReason,
        top_prob: f32,
        entropy: f32,
        margin: f32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscalateReason {
    EmptyLogits,
    ConformalAbstain,
    HighEntropy,
    LowMargin,
    NonFinite,
}

/// Configuration & calibrated quantile threshold for a System-1 cascade gate.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConformalGate {
    /// Softmax temperature `T > 0` (learned on validation set; 1.0 = uncalibrated).
    pub temperature: f32,
    /// Target miscoverage rate `alpha in (0, 1)` (e.g., 0.05 -> >=95% coverage).
    pub alpha: f32,
    /// Calibrated conformal quantile `q_hat` on nonconformity score `1 - p(y_true)`.
    /// A prediction is accepted only if `1 - max_p <= q_hat` (i.e. `max_p >= 1 - q_hat`).
    pub q_hat: f32,
    /// Maximum allowed normalized Shannon entropy in `[0.0, 1.0]`.
    pub max_norm_entropy: f32,
    /// Minimum allowed gap `p_1 - p_2` between top-1 and top-2 probabilities.
    pub min_margin: f32,
    /// Number of calibration samples used to compute `q_hat`.
    pub calibration_n: usize,
}

impl Default for ConformalGate {
    fn default() -> Self {
        Self {
            temperature: 1.0,
            alpha: 0.05,
            q_hat: 0.20, // accepts when top prob >= 0.80 until calibrated
            max_norm_entropy: 0.35,
            min_margin: 0.25,
            calibration_n: 0,
        }
    }
}

/// Numerically stable temperature-scaled softmax. Returns `None` if empty or non-finite.
pub fn softmax(logits: &[f32], temperature: f32) -> Option<Vec<f32>> {
    if logits.is_empty() || !temperature.is_finite() || temperature <= 0.0 {
        return None;
    }
    if logits.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let inv_t = 1.0 / temperature;
    let max_l = logits
        .iter()
        .map(|&x| x * inv_t)
        .fold(f32::NEG_INFINITY, f32::max);
    let mut exps = Vec::with_capacity(logits.len());
    let mut sum = 0.0f64;
    for &x in logits {
        let e = ((x * inv_t - max_l) as f64).exp();
        sum += e;
        exps.push(e);
    }
    if !sum.is_finite() || sum <= 0.0 {
        return None;
    }
    Some(exps.into_iter().map(|e| (e / sum) as f32).collect())
}

/// Normalized Shannon entropy in `[0.0, 1.0]` (0 = certain, 1 = uniform).
pub fn normalized_entropy(probs: &[f32]) -> f32 {
    if probs.len() <= 1 {
        return 0.0;
    }
    let h: f64 = probs
        .iter()
        .filter(|&&p| p > 0.0)
        .map(|&p| {
            let pf = p as f64;
            -pf * pf.ln()
        })
        .sum();
    let max_h = (probs.len() as f64).ln();
    if max_h <= 0.0 {
        0.0
    } else {
        (h / max_h).clamp(0.0, 1.0) as f32
    }
}

impl ConformalGate {
    pub fn new(temperature: f32, alpha: f32, max_norm_entropy: f32, min_margin: f32) -> Self {
        Self {
            temperature: temperature.max(1e-3),
            alpha: alpha.clamp(1e-4, 0.5),
            q_hat: 0.20,
            max_norm_entropy: max_norm_entropy.clamp(0.0, 1.0),
            min_margin: min_margin.clamp(0.0, 1.0),
            calibration_n: 0,
        }
    }

    /// Split Conformal Prediction calibration from `(logits, true_class)` pairs.
    /// Computes the finite-sample corrected quantile `ceil((n + 1)(1 - alpha)) / n` over
    /// nonconformity scores `s_i = 1 - p(y_i | x_i)`.
    pub fn calibrate(&mut self, samples: &[(&[f32], usize)]) -> Option<f32> {
        let mut scores = Vec::with_capacity(samples.len());
        for &(logits, y_true) in samples {
            let probs = softmax(logits, self.temperature)?;
            let p_true = probs.get(y_true).copied().unwrap_or(0.0);
            scores.push((1.0 - p_true).clamp(0.0, 1.0));
        }
        if scores.is_empty() {
            return None;
        }
        scores.sort_by(|a, b| a.total_cmp(b));
        let n = scores.len();
        let rank = (((n + 1) as f64) * (1.0 - self.alpha as f64)).ceil() as usize;
        let idx = rank.saturating_sub(1).min(n - 1);
        self.q_hat = scores[idx];
        self.calibration_n = n;
        Some(self.q_hat)
    }

    /// Evaluates one System-1 logit vector and returns `Accept` or `Escalate`.
    pub fn decide(&self, logits: &[f32]) -> CascadeDecision {
        if logits.is_empty() {
            return CascadeDecision::Escalate {
                reason: EscalateReason::EmptyLogits,
                top_prob: 0.0,
                entropy: 1.0,
                margin: 0.0,
            };
        }
        let Some(probs) = softmax(logits, self.temperature) else {
            return CascadeDecision::Escalate {
                reason: EscalateReason::NonFinite,
                top_prob: 0.0,
                entropy: 1.0,
                margin: 0.0,
            };
        };

        let mut best_i = 0usize;
        let mut best_p = -1.0f32;
        let mut second_p = 0.0f32;
        for (i, &p) in probs.iter().enumerate() {
            if p > best_p {
                second_p = best_p.max(0.0);
                best_p = p;
                best_i = i;
            } else if p > second_p {
                second_p = p;
            }
        }
        let margin = (best_p - second_p).max(0.0);
        let entropy = normalized_entropy(&probs);
        let nonconformity = (1.0 - best_p).max(0.0);

        if nonconformity > self.q_hat {
            return CascadeDecision::Escalate {
                reason: EscalateReason::ConformalAbstain,
                top_prob: best_p,
                entropy,
                margin,
            };
        }
        if entropy > self.max_norm_entropy {
            return CascadeDecision::Escalate {
                reason: EscalateReason::HighEntropy,
                top_prob: best_p,
                entropy,
                margin,
            };
        }
        if margin < self.min_margin {
            return CascadeDecision::Escalate {
                reason: EscalateReason::LowMargin,
                top_prob: best_p,
                entropy,
                margin,
            };
        }
        CascadeDecision::Accept {
            class_idx: best_i,
            prob: best_p,
            entropy,
            margin,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confident_system1_prediction_is_accepted() {
        let gate = ConformalGate::default();
        let d = gate.decide(&[4.5, 0.2, -1.0, -2.0]);
        match d {
            CascadeDecision::Accept { class_idx, prob, entropy, margin } => {
                assert_eq!(class_idx, 0);
                assert!(prob > 0.95);
                assert!(entropy < 0.25);
                assert!(margin > 0.9);
            }
            other => panic!("expected Accept, got {:?}", other),
        }
    }

    #[test]
    fn ambiguous_logits_escalate_to_system2() {
        let gate = ConformalGate::default();
        let d = gate.decide(&[1.1, 1.0, 0.9, 0.8]);
        assert!(matches!(
            d,
            CascadeDecision::Escalate {
                reason: EscalateReason::ConformalAbstain | EscalateReason::HighEntropy | EscalateReason::LowMargin,
                ..
            }
        ));
    }

    #[test]
    fn conformal_calibration_respects_alpha_coverage() {
        let mut gate = ConformalGate::new(1.0, 0.10, 0.8, 0.1);
        // 19 clean samples (nonconformity ~0.01) + 1 noisy sample (nonconformity ~0.45)
        let good = [5.0f32, 0.0, 0.0];
        let noisy = [0.4f32, 0.2, 0.0];
        let mut cal: Vec<(&[f32], usize)> = vec![(&good, 0); 19];
        cal.push((&noisy, 0));
        let q = gate.calibrate(&cal).expect("calibrate");
        assert_eq!(gate.calibration_n, 20);
        // With n=20, alpha=0.10 -> rank = ceil(21 * 0.90) = 19 -> index 18 (still in the clean band!).
        assert!(q < 0.05, "expected tight q_hat, got {}", q);
        assert!(matches!(gate.decide(&good), CascadeDecision::Accept { class_idx: 0, .. }));
        assert!(matches!(
            gate.decide(&noisy),
            CascadeDecision::Escalate { reason: EscalateReason::ConformalAbstain, .. }
        ));
    }

    #[test]
    fn nonfinite_and_empty_logits_safely_escalate() {
        let gate = ConformalGate::default();
        assert!(matches!(gate.decide(&[]), CascadeDecision::Escalate { reason: EscalateReason::EmptyLogits, .. }));
        assert!(matches!(gate.decide(&[f32::NAN, 1.0]), CascadeDecision::Escalate { reason: EscalateReason::NonFinite, .. }));
    }
}
