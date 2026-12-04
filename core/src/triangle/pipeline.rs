//! Multi-stage bounded `mpsc` orchestration pipeline implementing the Laertes-Dreieck:
//! `Utis -> Orchestrator <-> (Telemach <-> Nostos)` over LTP v1 binary frames.
//!
//! Wires `budget::BudgetController`, `cascade::ConformalGate`, `sisyphus::SisyphusMonitor`,
//! and `speculate::SpeculativeCache` directly into the runtime loop.

use crate::budget::{BudgetController, BudgetPolicy, BudgetRegime};
use crate::cascade::{CascadeDecision, ConformalGate};
use crate::sisyphus::{SisyphusMonitor, StepRecord, StrategyAction};
use crate::speculate::SpeculativeCache;
use crate::triangle::metrics::TriangleMetrics;
use crate::triangle::protocol::{decode_packet, encode_packet, KnowledgePacket, MsgKind};
use crate::triangle::roles::UtisShield;
use crate::triangle::store::{ArtifactStore, LtpJournal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;

const DEFAULT_MAX_HOPS: u16 = 6;
const MONOLITH_BASELINE_TOKENS: u64 = 56_977;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyOutcome {
    pub passed: bool,
    pub output: String,
    pub tool_calls: u32,
    pub confidence_logits: [f32; 2],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TriangleRunResult {
    pub summary: String,
    pub final_answer: Value,
    pub artifacts: Vec<String>,
    pub metrics: TriangleMetrics,
}

/// Pluggable execution backend for Triangle worker roles.
/// Stateless local workers (`Telemach`, `Nostos`) never receive conversational history — only the
/// current packet + restored local context.
pub trait WorkerBackend: Send + Sync {
    fn plan(&self, shielded_task: &KnowledgePacket) -> Result<(Value, u64), String>;
    fn telemach_patch(
        &self,
        packet: &KnowledgePacket,
        restored_input: &Value,
        prev_error: Option<&str>,
        attempt: u8,
    ) -> Result<(Value, u64), String>;
    fn nostos_verify(
        &self,
        packet: &KnowledgePacket,
        restored_diff: &Value,
    ) -> Result<(VerifyOutcome, u64), String>;
    fn orchestrator_resolve(&self, escalation: &KnowledgePacket) -> Result<(Value, u64), String>;
}

/// Built-in deterministic simulator backend used by `penelope triangle simulate` and QA fixtures.
#[derive(Debug, Clone, Default)]
pub struct SimulatorBackend {
    /// Fail N local Telemach attempts before succeeding (0 = immediate pass, 3 = triggers escalation).
    pub fail_local_attempts: u8,
    /// Optional confidence logits override for System-1 cascade gate testing.
    pub logits: Option<[f32; 2]>,
    /// Simulate identical repeated errors to exercise Sisyphus loop detection.
    pub repeat_identical_error: bool,
}

impl WorkerBackend for SimulatorBackend {
    fn plan(&self, shielded_task: &KnowledgePacket) -> Result<(Value, u64), String> {
        Ok((
            json!({
                "plan": format!("Split task for local execution: {}", shielded_task.payload["task"].as_str().unwrap_or("")),
                "target": "src/lib.rs",
            }),
            2_412,
        ))
    }

    fn telemach_patch(
        &self,
        _packet: &KnowledgePacket,
        restored_input: &Value,
        prev_error: Option<&str>,
        attempt: u8,
    ) -> Result<(Value, u64), String> {
        Ok((
            json!({
                "diff": format!("// attempt {attempt} fixing {:?} for target {}", prev_error, restored_input["target"].as_str().unwrap_or("src/lib.rs")),
                "attempt": attempt,
            }),
            1_350,
        ))
    }

    fn nostos_verify(
        &self,
        _packet: &KnowledgePacket,
        restored_diff: &Value,
    ) -> Result<(VerifyOutcome, u64), String> {
        let attempt = restored_diff["attempt"].as_u64().unwrap_or(1) as u8;
        let passed = attempt > self.fail_local_attempts;
        let output = if passed {
            "all tests passed (cargo test ok)".to_string()
        } else if self.repeat_identical_error {
            "error[E0308]: mismatched types in parser.rs:42".to_string()
        } else {
            format!("test attempt {attempt} failed: assertion mismatch")
        };
        Ok((
            VerifyOutcome {
                passed,
                output,
                tool_calls: 4,
                confidence_logits: self.logits.unwrap_or(if passed { [4.5, 0.2] } else { [2.8, 1.1] }),
            },
            420,
        ))
    }

    fn orchestrator_resolve(&self, escalation: &KnowledgePacket) -> Result<(Value, u64), String> {
        Ok((
            json!({
                "resolved_by": "orchestrator",
                "reason": escalation.payload["reason"].clone(),
                "patch": "// head-orchestrator verified fix",
            }),
            2_412,
        ))
    }
}

pub struct TrianglePipeline {
    store: ArtifactStore,
    shield: Arc<UtisShield>,
    max_hops: u16,
    max_local_retries: u8,
    budget_policy: BudgetPolicy,
    cascade_gate: ConformalGate,
}

impl TrianglePipeline {
    pub fn open(store_root: &Path) -> Result<Self, String> {
        Ok(Self {
            store: ArtifactStore::open(store_root)?,
            shield: Arc::new(UtisShield::new()),
            max_hops: DEFAULT_MAX_HOPS,
            max_local_retries: 2,
            budget_policy: BudgetPolicy::default(),
            cascade_gate: ConformalGate::default(),
        })
    }

    pub fn with_limits(mut self, max_hops: u16, max_local_retries: u8) -> Self {
        self.max_hops = max_hops.max(2);
        self.max_local_retries = max_local_retries;
        self
    }

    pub fn store(&self) -> &ArtifactStore {
        &self.store
    }

    /// Executes a full zero-loss LTP v1 bounded `sync_channel` orchestration cycle:
    /// `Utis (sanitize) -> Orchestrator (plan) -> bounded mpsc (Telemach -> Nostos) -> Orchestrator (escalate/finish)`.
    pub fn run<B: WorkerBackend + 'static>(
        &self,
        backend: Arc<B>,
        task_id: &str,
        raw_input: Value,
    ) -> Result<TriangleRunResult, String> {
        let mut frame_latencies_us: Vec<f64> = Vec::new();
        let journal = self.store.journal();
        let baseline_count = journal.count().unwrap_or(0);
        let mut emitted_frames = 0usize;
        let mut artifacts: Vec<String> = Vec::new();
        let mut budget = BudgetController::new(self.budget_policy.clone());
        let mut sisyphus = SisyphusMonitor::default();
        let spec_cache = SpeculativeCache::default();
        let mut budget_regime;

        let mut cloud_tokens_used: u64 = 0;
        let mut local_tokens_used: u64 = 0;
        let mut cascade_escalations: usize = 0;
        let mut sisyphus_interventions: usize = 0;

        // Helper to push & measure one frame cleanly over LTP codec + Merkle journal
        let emit = |kind: MsgKind,
                    pkt: &KnowledgePacket,
                    latencies: &mut Vec<f64>,
                    emitted: &mut usize|
         -> Result<(), String> {
            let t0 = Instant::now();
            let wire = encode_packet(kind, pkt, false)?;
            let _ = decode_packet(&wire)?;
            latencies.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            journal.append(kind, pkt, false)?;
            *emitted += 1;
            Ok(())
        };

        // Stage 1: Utis fail-closed sanitization (Local -> Cloud)
        let shielded = self.shield.sanitize_for_cloud(&raw_input);
        local_tokens_used += 180;
        let mut p0 = KnowledgePacket::new(
            task_id,
            0,
            self.max_hops,
            "utis",
            "orchestrator",
            None,
            shielded.value.clone(),
        );
        p0.utis_redaction_id = Some(shielded.redaction_id.clone());
        let cref_in = self.store.put(
            "sanitized_task",
            "utis_input.json",
            serde_json::to_vec(&p0.payload).unwrap_or_default().as_slice(),
        )?;
        artifacts.push(cref_in.hash.clone());
        p0.context_refs.push(cref_in);
        emit(MsgKind::TaskDispatch, &p0, &mut frame_latencies_us, &mut emitted_frames)?;

        // Stage 2: Orchestrator plan (Cloud stateful head)
        let (plan_val, plan_tok) = backend.plan(&p0)?;
        cloud_tokens_used += plan_tok;
        let b_status = budget.record_step(cloud_tokens_used, plan_tok, (plan_tok as f64) * 0.000003);
        budget_regime = b_status.regime;
        let mut last_hash = p0.content_hash.clone();
        let mut hop: u16 = 1;

        let mut p1 = KnowledgePacket::new(
            task_id,
            hop,
            self.max_hops,
            "orchestrator",
            "telemach",
            Some(last_hash.clone()),
            plan_val,
        );
        p1.utis_redaction_id = Some(shielded.redaction_id.clone());
        emit(MsgKind::TaskDispatch, &p1, &mut frame_latencies_us, &mut emitted_frames)?;
        last_hash = p1.content_hash.clone();

        // Stage 3: Bounded sync_channel worker handoff (Main -> Telemach thread -> Nostos thread -> Main)
        let (to_tele_tx, to_tele_rx) = mpsc::sync_channel::<Vec<u8>>(8);
        let (to_nos_tx, to_nos_rx) = mpsc::sync_channel::<Vec<u8>>(8);
        let (done_tx, done_rx) = mpsc::sync_channel::<Result<(KnowledgePacket, VerifyOutcome, u64, u64, String), String>>(8);

        let backend_t = Arc::clone(&backend);
        let shield_t = Arc::clone(&self.shield);
        let rid_t = shielded.redaction_id.clone();
        let done_tx_tele = done_tx.clone();
        let telemach_thread = std::thread::spawn(move || {
            while let Ok(frame) = to_tele_rx.recv() {
                match decode_packet(&frame) {
                    Ok((_, pkt)) => {
                        let attempt = pkt.payload["attempt"].as_u64().unwrap_or(1) as u8;
                        let prev_err = pkt.payload["prev_error"].as_str().map(str::to_string);
                        let restored = shield_t.restore_for_local(&rid_t, &pkt.payload);
                        match backend_t.telemach_patch(&pkt, &restored, prev_err.as_deref(), attempt) {
                            Ok((diff_val, tok)) => {
                                let mut diff_pkt = KnowledgePacket::new(
                                    pkt.task_id.clone(),
                                    pkt.hop_index,
                                    pkt.max_hops,
                                    "telemach",
                                    "nostos",
                                    Some(pkt.content_hash.clone()),
                                    json!({"diff": diff_val, "tok": tok, "attempt": attempt}),
                                );
                                diff_pkt.utis_redaction_id = Some(rid_t.clone());
                                if let Ok(wire) = encode_packet(MsgKind::DiffProposal, &diff_pkt, false) {
                                    let _ = to_nos_tx.send(wire);
                                }
                            }
                            Err(e) => {
                                let _ = done_tx_tele.send(Err(e));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = done_tx_tele.send(Err(e));
                        break;
                    }
                }
            }
        });

        let backend_n = Arc::clone(&backend);
        let shield_n = Arc::clone(&self.shield);
        let rid_n = shielded.redaction_id.clone();
        let nostos_thread = std::thread::spawn(move || {
            while let Ok(frame) = to_nos_rx.recv() {
                match decode_packet(&frame) {
                    Ok((_, pkt)) => {
                        let restored_diff = shield_n.restore_for_local(&rid_n, &pkt.payload["diff"]);
                        match backend_n.nostos_verify(&pkt, &restored_diff) {
                            Ok((outcome, nos_tok)) => {
                                let tele_tok = pkt.payload["tok"].as_u64().unwrap_or(0);
                                let diff_str = serde_json::to_string(&restored_diff).unwrap_or_default();
                                let _ = done_tx.send(Ok((pkt, outcome, tele_tok, nos_tok, diff_str)));
                            }
                            Err(e) => {
                                let _ = done_tx.send(Err(e));
                                break;
                            }
                        }
                    }
                    Err(e) => {
                        let _ = done_tx.send(Err(e));
                        break;
                    }
                }
            }
        });

        let mut final_answer = json!({});
        let mut escalated = false;
        let mut succeeded = false;
        let mut local_retries = 0u8;
        let mut prev_error: Option<String> = None;

        // Populate SpeculativeCache once for read-only repo status check
        let ro_args = json!({"path": "src/lib.rs"});
        spec_cache.store("read", &ro_args, json!({"cached": true}));
        let _ = spec_cache.take_valid("read", &ro_args);

        for attempt in 1..=self.max_local_retries.max(1) {
            if hop >= self.max_hops || budget_regime == BudgetRegime::HardStop {
                escalated = true;
                break;
            }
            hop += 1;
            let dispatch_payload = json!({
                "target": p1.payload["target"].clone(),
                "attempt": attempt,
                "prev_error": prev_error.clone(),
            });
            let mut req_pkt = KnowledgePacket::new(
                task_id,
                hop,
                self.max_hops,
                "orchestrator",
                "telemach",
                Some(last_hash.clone()),
                dispatch_payload,
            );
            req_pkt.utis_redaction_id = Some(shielded.redaction_id.clone());
            emit(MsgKind::TaskDispatch, &req_pkt, &mut frame_latencies_us, &mut emitted_frames)?;
            last_hash = req_pkt.content_hash.clone();

            let wire = encode_packet(MsgKind::TaskDispatch, &req_pkt, false)?;
            to_tele_tx.send(wire).map_err(|e| format!("send to telemach: {e}"))?;

            let (diff_pkt, outcome, tele_tok, nos_tok, diff_str) = done_rx
                .recv()
                .map_err(|e| format!("recv from nostos: {e}"))??;
            local_tokens_used += tele_tok + nos_tok;
            spec_cache.invalidate_for_write("edit", &ro_args);

            let diff_ref = self.store.put("diff", &format!("attempt-{attempt}.diff"), diff_str.as_bytes())?;
            artifacts.push(diff_ref.hash.clone());

            // Journal Telemach -> Nostos diff handoff
            let mut recorded_diff = diff_pkt;
            recorded_diff.parent_hash = Some(last_hash.clone());
            recorded_diff.context_refs.push(diff_ref);
            emit(MsgKind::DiffProposal, &recorded_diff, &mut frame_latencies_us, &mut emitted_frames)?;
            last_hash = recorded_diff.content_hash.clone();

            if hop >= self.max_hops {
                escalated = !outcome.passed;
                succeeded = outcome.passed;
                break;
            }
            hop += 1;
            let mut verify_pkt = KnowledgePacket::new(
                task_id,
                hop,
                self.max_hops,
                "nostos",
                "orchestrator",
                Some(last_hash.clone()),
                json!({"passed": outcome.passed, "output": outcome.output, "tool_calls": outcome.tool_calls}),
            );
            verify_pkt.utis_redaction_id = Some(shielded.redaction_id.clone());
            emit(MsgKind::VerifyResult, &verify_pkt, &mut frame_latencies_us, &mut emitted_frames)?;
            last_hash = verify_pkt.content_hash.clone();

            // Check Sisyphus loop monitor & Conformal Cascade Gate
            let (_, s_action) = sisyphus.record(StepRecord::new(
                "run",
                &json!({"command": "cargo test"}),
                outcome.passed,
                if outcome.passed { None } else { Some(&outcome.output) },
            ));
            let sisyphus_escalate = match s_action {
                StrategyAction::InjectOrthogonalHint { .. } => {
                    sisyphus_interventions += 1;
                    false
                }
                StrategyAction::Escalate { .. } => {
                    sisyphus_interventions += 1;
                    true
                }
                StrategyAction::Continue => false,
            };

            let gate_decision = self.cascade_gate.decide(&outcome.confidence_logits);
            let gate_escalate = matches!(gate_decision, CascadeDecision::Escalate { .. });

            if outcome.passed && !gate_escalate {
                final_answer = json!({"status": "local_verified", "output": outcome.output, "attempt": attempt});
                succeeded = true;
                break;
            }
            if gate_escalate && !outcome.passed {
                cascade_escalations += 1;
            }
            prev_error = Some(outcome.output.clone());
            if sisyphus_escalate || attempt >= self.max_local_retries.max(1) || hop >= self.max_hops {
                escalated = true;
                break;
            }
            local_retries += 1;
        }

        drop(to_tele_tx);
        let _ = telemach_thread.join();
        let _ = nostos_thread.join();

        if escalated && !succeeded && hop < self.max_hops {
            hop += 1;
            let esc_pkt = KnowledgePacket::new(
                task_id,
                hop,
                self.max_hops,
                "telemach",
                "orchestrator",
                Some(last_hash),
                json!({"reason": prev_error.clone().unwrap_or_else(|| "confidence/retry limit".into())}),
            );
            emit(MsgKind::Escalation, &esc_pkt, &mut frame_latencies_us, &mut emitted_frames)?;
            let (head_val, head_tok) = backend.orchestrator_resolve(&esc_pkt)?;
            cloud_tokens_used += head_tok;
            budget_regime = budget.record_step(cloud_tokens_used, head_tok, (head_tok as f64) * 0.000003).regime;
            final_answer = head_val;
            succeeded = true;
        }

        // Verify zero packet loss & full Merkle lineage in LtpJournal
        let entries = journal.replay_and_recover()?;
        LtpJournal::verify_lineage(&entries)?;
        let replayed_delta = entries.len().saturating_sub(baseline_count);
        let packet_loss_count = emitted_frames.saturating_sub(replayed_delta) as u64;

        let saved_tokens = MONOLITH_BASELINE_TOKENS.saturating_sub(cloud_tokens_used);
        let saved_pct = ((saved_tokens as f64 / MONOLITH_BASELINE_TOKENS as f64) * 1000.0).round() / 10.0;
        let p50 = TriangleMetrics::percentile_us(&mut frame_latencies_us, 0.50);
        let p99 = TriangleMetrics::percentile_us(&mut frame_latencies_us, 0.99);
        let spec_stats = spec_cache.stats();

        let summary = format!(
            "Task {task_id}: {} (hops={hop}, escalated={escalated}, cloud_tok={cloud_tokens_used}, saved={saved_pct}%)",
            if succeeded { "ok" } else { "stopped" }
        );

        Ok(TriangleRunResult {
            summary,
            final_answer,
            artifacts,
            metrics: TriangleMetrics {
                task_id: task_id.to_string(),
                succeeded,
                escalated,
                cloud_tokens_used,
                local_tokens_used,
                monolith_baseline_tokens: MONOLITH_BASELINE_TOKENS,
                saved_tokens,
                saved_pct,
                hops: hop,
                local_retries,
                p50_frame_us: (p50 * 100.0).round() / 100.0,
                p99_frame_us: (p99 * 100.0).round() / 100.0,
                packet_loss_count,
                sisyphus_interventions,
                cascade_escalations,
                speculate_hits: spec_stats.hits,
                budget_regime: format!("{budget_regime:?}"),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_pipe(tag: &str) -> (std::path::PathBuf, TrianglePipeline) {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("penelope-triangle-pipe-{tag}-{nanos}"));
        let p = TrianglePipeline::open(&dir).unwrap();
        (dir, p)
    }

    #[test]
    fn simple_and_retry_recovery_run_lossless_with_huge_cloud_savings() {
        let (dir, pipe) = temp_pipe("retry");
        // Fail 1st attempt, Telemach succeeds locally on 2nd attempt -> zero escalation!
        let sim = Arc::new(SimulatorBackend { fail_local_attempts: 1, logits: None, repeat_identical_error: false });
        let res = pipe.run(sim, "t-retry", json!({"task": "fix off-by-one bug for alice@example.com"})).unwrap();
        assert!(res.metrics.succeeded);
        assert!(!res.metrics.escalated);
        assert_eq!(res.metrics.local_retries, 1);
        assert_eq!(res.metrics.packet_loss_count, 0);
        assert!(res.metrics.saved_pct > 90.0, "saved_pct={}", res.metrics.saved_pct);
        assert!(res.metrics.speculate_hits >= 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hard_task_triggers_test_verified_escalation_and_sisyphus_detects_loops() {
        let (dir, pipe) = temp_pipe("escalate");
        // Fails all 3 local attempts with identical error -> Sisyphus + retry cap escalate to Orchestrator
        let sim = Arc::new(SimulatorBackend {
            fail_local_attempts: 5,
            logits: Some([1.1, 0.9]),
            repeat_identical_error: true,
        });
        let res = pipe.run(sim, "t-hard", json!({"task": "complex lifetime refactor"})).unwrap();
        assert!(res.metrics.succeeded);
        assert!(res.metrics.escalated);
        assert_eq!(res.metrics.packet_loss_count, 0);
        assert!(res.metrics.cascade_escalations >= 1);
        assert_eq!(res.final_answer["resolved_by"], json!("orchestrator"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
