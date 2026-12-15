//! Multi-stage bounded `mpsc` orchestration pipeline implementing the Laertes-Dreieck:
//! `Utis -> Orchestrator <-> (Telemach <-> Nostos)` over LTP v1 binary frames.
//!
//! Wires `budget::BudgetController`, `cascade::ConformalGate`, `sisyphus::SisyphusMonitor`,
//! and `speculate::SpeculativeCache` directly into the runtime loop.

use crate::budget::{BudgetController, BudgetPolicy, BudgetRegime};
use crate::cascade::{CascadeDecision, ConformalGate};
use crate::sisyphus::{SisyphusMonitor, StepRecord, StrategyAction};
use crate::speculate::SpeculativeCache;
use crate::triangle::ast_patch::TransactionalAstPatcher;
use pub_reexport::*;
use crate::triangle::backend::{ChatMessage, CompletionRequest, LtpInferenceBackend};
use crate::triangle::dag::{ContractRegistry, DagNode, OwnershipLockTable, ProjectDag};
use crate::triangle::escalation::escalate_single_slot;
use crate::triangle::gate::{git_checkpoint, run_module_gate, trace_attribute_mutator_slots};
use crate::triangle::metrics::TriangleMetrics;
use crate::triangle::protocol::{
    decode_packet, encode_packet, FrameTelemetry, KnowledgePacket, MsgKind, LTP_V2_PROTOCOL,
};
use crate::triangle::repair::execute_slot_with_micro_repair;
use crate::triangle::roles::{TriangleRole, UtisShield};
use crate::triangle::slots::{ModuleSkeleton, SlotFillConfig};
use crate::triangle::store::{ArtifactStore, LtpJournal};

mod pub_reexport {
    pub use crate::triangle::backend::{
        is_local_model_cfg, resolve_triangle_role_model,
    };
}
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    fn roles_are_local(&self) -> (bool, bool) {
        (true, true)
    }
}

const SYSTEM_PLAN: &str = "You are the Laertes-Dreieck Orchestrator. Produce a concise JSON plan {\"plan\": \"...\", \"target\": \"relative/path\"} for the local stateless surgeon Telemach.";
const SYSTEM_TELEMACH: &str = "You are Telemach, a stateless 4k-context local code surgeon. Given the target and error context, output the concrete minimal patch/solution.";
const SYSTEM_NOSTOS: &str = "You are Nostos, a stateless local verification hand. Respond with JSON {\"passed\": true|false, \"output\": \"brief reason\"}.";
const SYSTEM_RESOLVE: &str = "You are the Laertes-Dreieck Orchestrator resolving an escalated task after local retries failed. Provide the final verified solution.";

fn parse_json_or_raw(text: &str) -> Option<Value> {
    let mut s = text.trim();
    if let Some(end_think) = s.rfind("</think>") {
        s = s[end_think + "</think>".len()..].trim();
    }
    if let Some(fence_start) = s.find("```json") {
        let after = &s[fence_start + "```json".len()..];
        if let Some(fence_end) = after.rfind("```") {
            s = after[..fence_end].trim();
        }
    } else if let Some(fence_start) = s.find("```") {
        let after = &s[fence_start + "```".len()..];
        if let Some(fence_end) = after.rfind("```") {
            s = after[..fence_end].trim();
        }
    }
    if let Ok(v) = serde_json::from_str::<Value>(s) {
        return Some(v);
    }
    if let (Some(a), Some(b)) = (s.find('{'), s.rfind('}')) {
        if a < b {
            if let Ok(v) = serde_json::from_str::<Value>(&s[a..=b]) {
                return Some(v);
            }
        }
    }
    None
}

fn sanitize_relative_target(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.is_empty()
        && Path::new(trimmed)
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        trimmed.to_string()
    } else {
        "src/lib.rs".to_string()
    }
}

fn infer_target_path(payload: &Value) -> &str {
    payload["target"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            payload["task"]
                .as_str()
                .and_then(|t| t.split_whitespace().find(|w| w.contains('/') || w.ends_with(".rs") || w.ends_with(".js") || w.ends_with(".py")))
        })
        .unwrap_or("src/lib.rs")
}

fn safe_workspace_preview(store_root: &Path, rel_target: &str) -> String {
    if !Path::new(rel_target)
        .components()
        .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return String::new();
    }
    let work_root = if store_root.file_name().and_then(|s| s.to_str()) == Some("triangle")
        && store_root.parent().and_then(|p| p.file_name()).and_then(|s| s.to_str()) == Some(".penelope")
    {
        store_root.parent().and_then(Path::parent)
    } else {
        store_root.parent()
    };
    let Some(root_canon) = work_root.and_then(|w| std::fs::canonicalize(w).ok()) else {
        return String::new();
    };
    let candidate = root_canon.join(rel_target);
    let Ok(meta) = std::fs::symlink_metadata(&candidate) else {
        return String::new();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return String::new();
    }
    let Ok(cand_canon) = std::fs::canonicalize(&candidate) else {
        return String::new();
    };
    if !cand_canon.starts_with(&root_canon) {
        return String::new();
    }
    std::fs::read_to_string(&cand_canon)
        .ok()
        .map(|s| s.chars().take(512).collect::<String>())
        .unwrap_or_default()
}

/// Live LLM + optional local verification command backend for `penelope triangle run`.
#[derive(Debug, Clone)]
pub struct LiveWorkerBackend {
    pub orchestrator_model: Value,
    pub telemach_model: Value,
    pub nostos_model: Value,
    pub work_root: PathBuf,
    pub verify_cmd: Option<String>,
}

impl LiveWorkerBackend {
    /// Builds a live backend from the active Penelope context (`Ctx`) and workspace root.
    pub fn from_ctx(ctx: &crate::config::Ctx, verify_cmd: Option<String>) -> Self {
        let work_root = ctx
            .root
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ctx.root.clone());
        Self {
            orchestrator_model: resolve_triangle_role_model(ctx, TriangleRole::Orchestrator),
            telemach_model: resolve_triangle_role_model(ctx, TriangleRole::Telemach),
            nostos_model: resolve_triangle_role_model(ctx, TriangleRole::Nostos),
            work_root,
            verify_cmd: verify_cmd.filter(|s| !s.trim().is_empty()),
        }
    }
}

impl WorkerBackend for LiveWorkerBackend {
    fn roles_are_local(&self) -> (bool, bool) {
        (is_local_model_cfg(&self.telemach_model), is_local_model_cfg(&self.nostos_model))
    }
    fn plan(&self, shielded_task: &KnowledgePacket) -> Result<(Value, u64), String> {
        let prompt = serde_json::to_string_pretty(&shielded_task.payload).unwrap_or_default();
        let reply = crate::llm::chat(
            &self.orchestrator_model,
            SYSTEM_PLAN,
            &[crate::llm::user_message(&prompt)],
            &[],
        )?;
        let tokens = reply.tokens_in + reply.tokens_out;
        let fallback_target = infer_target_path(&shielded_task.payload);
        let plan_val = match parse_json_or_raw(&reply.text) {
            Some(mut obj) if obj.is_object() => {
                if obj["target"].as_str().map(|s| s.trim().is_empty()).unwrap_or(true) {
                    obj["target"] = json!(fallback_target);
                }
                if obj["plan"].is_null() {
                    obj["plan"] = json!(reply.text);
                }
                obj
            }
            _ => json!({ "plan": reply.text, "target": fallback_target }),
        };
        Ok((plan_val, tokens))
    }

    fn telemach_patch(
        &self,
        _packet: &KnowledgePacket,
        restored_input: &Value,
        prev_error: Option<&str>,
        attempt: u8,
    ) -> Result<(Value, u64), String> {
        let prompt = format!(
            "Attempt: {attempt}\nTarget: {}\nPrevious error: {}\nInput: {}",
            restored_input["target"].as_str().unwrap_or("src/lib.rs"),
            prev_error.unwrap_or("none"),
            serde_json::to_string(restored_input).unwrap_or_default()
        );
        let reply = crate::llm::chat(
            &self.telemach_model,
            SYSTEM_TELEMACH,
            &[crate::llm::user_message(&prompt)],
            &[],
        )?;
        let tokens = reply.tokens_in + reply.tokens_out;
        Ok((
            json!({
                "diff": reply.text,
                "attempt": attempt,
                "target": restored_input["target"].as_str().unwrap_or("src/lib.rs"),
            }),
            tokens,
        ))
    }

    fn nostos_verify(
        &self,
        _packet: &KnowledgePacket,
        restored_diff: &Value,
    ) -> Result<(VerifyOutcome, u64), String> {
        if let Some(cmd) = &self.verify_cmd {
            let out = Command::new("sh")
                .arg("-c")
                .arg(cmd)
                .current_dir(&self.work_root)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("verify command failed to start: {e}"))?;
            let passed = out.status.success();
            let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str(&stderr);
            }
            let clipped: String = combined.trim().chars().take(1200).collect();
            return Ok((
                VerifyOutcome {
                    passed,
                    output: if clipped.is_empty() {
                        format!("command `{cmd}` exited with {:?}", out.status.code())
                    } else {
                        clipped
                    },
                    tool_calls: 1,
                    confidence_logits: if passed { [4.5, 0.2] } else { [1.8, 1.4] },
                },
                0,
            ));
        }

        let prompt = format!(
            "Verify this proposed change JSON:\n{}",
            serde_json::to_string(restored_diff).unwrap_or_default()
        );
        let reply = crate::llm::chat(
            &self.nostos_model,
            SYSTEM_NOSTOS,
            &[crate::llm::user_message(&prompt)],
            &[],
        )?;
        let tokens = reply.tokens_in + reply.tokens_out;
        let parsed = parse_json_or_raw(&reply.text);
        let passed = parsed
            .as_ref()
            .and_then(|v| v["passed"].as_bool())
            .unwrap_or_else(|| !reply.text.to_ascii_lowercase().contains("fail"));
        let output = parsed
            .as_ref()
            .and_then(|v| v["output"].as_str())
            .map(str::to_string)
            .unwrap_or(reply.text);
        Ok((
            VerifyOutcome {
                passed,
                output,
                tool_calls: 1,
                confidence_logits: if passed { [4.2, 0.4] } else { [1.9, 1.3] },
            },
            tokens,
        ))
    }

    fn orchestrator_resolve(&self, escalation: &KnowledgePacket) -> Result<(Value, u64), String> {
        let prompt = serde_json::to_string_pretty(&escalation.payload).unwrap_or_default();
        let reply = crate::llm::chat(
            &self.orchestrator_model,
            SYSTEM_RESOLVE,
            &[crate::llm::user_message(&prompt)],
            &[],
        )?;
        let tokens = reply.tokens_in + reply.tokens_out;
        Ok((
            json!({
                "resolved_by": "orchestrator",
                "reason": escalation.payload["reason"].clone(),
                "patch": reply.text,
            }),
            tokens,
        ))
    }
}

struct ShieldEvictGuard<'a> {
    shield: &'a UtisShield,
    ids: Vec<String>,
}

impl<'a> ShieldEvictGuard<'a> {
    fn new(shield: &'a UtisShield, id: String) -> Self {
        Self { shield, ids: vec![id] }
    }

    fn track(&mut self, id: String) {
        self.ids.push(id);
    }
}

impl Drop for ShieldEvictGuard<'_> {
    fn drop(&mut self) {
        for id in &self.ids {
            self.shield.evict(id);
        }
    }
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

fn ensure_header_imports_in_skeleton(header_imports: &str, skeleton_code: &str) -> String {
    let missing: Vec<&str> = header_imports
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .filter(|l| !skeleton_code.lines().any(|existing| existing.trim() == l.trim()))
        .collect();
    if missing.is_empty() {
        return skeleton_code.to_string();
    }
    format!("{}\n\n{}", missing.join("\n"), skeleton_code.trim_start())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LtpV2Config {
    pub max_local_retries: u8,
    pub slot_budget_tokens: u32,
    pub max_continuations: u8,
    pub initial_temperature: f32,
    pub micro_repair_temperature: f32,
    pub include_file_header: bool,
    pub one_hop_token_cap: usize,
    pub git_checkpoints: bool,
    pub monolith_baseline_tokens: u64,
}

impl Default for LtpV2Config {
    fn default() -> Self {
        Self {
            max_local_retries: 1,
            slot_budget_tokens: 360,
            max_continuations: 1,
            initial_temperature: 0.15,
            micro_repair_temperature: 0.35,
            include_file_header: true,
            one_hop_token_cap: 1_500,
            git_checkpoints: true,
            monolith_baseline_tokens: MONOLITH_BASELINE_TOKENS,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LtpV2ModulePlan {
    pub node: DagNode,
    pub skeleton: ModuleSkeleton,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LtpV2TaskPlan {
    #[serde(default)]
    pub task: String,
    pub modules: Vec<LtpV2ModulePlan>,
    #[serde(default)]
    pub monolith_baseline_tokens: Option<u64>,
}

pub type PreRunGuard = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;

pub struct TrianglePipeline {
    store: ArtifactStore,
    shield: Arc<UtisShield>,
    max_hops: u16,
    max_local_retries: u8,
    budget_policy: BudgetPolicy,
    cascade_gate: ConformalGate,
    pre_run_guard: Option<PreRunGuard>,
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
            pre_run_guard: None,
        })
    }

    pub fn with_limits(mut self, max_hops: u16, max_local_retries: u8) -> Self {
        self.max_hops = max_hops.max(2);
        self.max_local_retries = max_local_retries;
        self
    }

    pub fn with_guard<F>(mut self, guard: F) -> Self
    where
        F: Fn() -> Result<(), String> + Send + Sync + 'static,
    {
        self.pre_run_guard = Some(Arc::new(guard));
        self
    }

    pub fn check_guard(&self) -> Result<(), String> {
        if let Some(ref guard) = self.pre_run_guard {
            guard()?;
        }
        Ok(())
    }

    pub fn store(&self) -> &ArtifactStore {
        &self.store
    }

    fn persist_last_metrics(&self, metrics: &TriangleMetrics) {
        if let Ok(raw) = serde_json::to_vec_pretty(metrics) {
            let _ = std::fs::write(self.store.root().join("last_metrics.json"), raw);
        }
    }

    /// Executes a full zero-loss LTP v1 bounded `sync_channel` orchestration cycle:
    /// `Utis (sanitize) -> Orchestrator (plan) -> bounded mpsc (Telemach -> Nostos) -> Orchestrator (escalate/finish)`.
    pub fn run<B: WorkerBackend + 'static>(
        &self,
        backend: Arc<B>,
        task_id: &str,
        raw_input: Value,
    ) -> Result<TriangleRunResult, String> {
        self.check_guard()?;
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
        let mut orchestrator_tokens: u64 = 0;
        let mut telemach_tokens: u64 = 0;
        let mut nostos_tokens: u64 = 0;
        let (tele_is_local, nos_is_local) = backend.roles_are_local();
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
        let mut _shield_guard = ShieldEvictGuard::new(&self.shield, shielded.redaction_id.clone());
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
        orchestrator_tokens += plan_tok;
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

        // Populate SpeculativeCache dynamically from validated relative orchestrator target path
        let target_path = sanitize_relative_target(infer_target_path(&p1.payload));
        let ro_args = json!({ "path": target_path });
        if spec_cache.take_valid("read", &ro_args).is_none() {
            let preview = safe_workspace_preview(self.store.root(), &target_path);
            spec_cache.store("read", &ro_args, json!({ "path": target_path, "preview": preview }));
        }

        for attempt in 1..=self.max_local_retries.max(1) {
            if hop >= self.max_hops || budget_regime == BudgetRegime::HardStop {
                escalated = true;
                break;
            }
            hop += 1;
            let cached_read = spec_cache.take_valid("read", &ro_args);
            let dispatch_payload = json!({
                "task": p0.payload["task"].clone(),
                "plan": p1.payload["plan"].clone(),
                "target": target_path,
                "attempt": attempt,
                "prev_error": prev_error.clone(),
                "spec_cached": cached_read.is_some(),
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
            telemach_tokens += tele_tok;
            nostos_tokens += nos_tok;
            if tele_is_local { local_tokens_used += tele_tok; } else { cloud_tokens_used += tele_tok; }
            if nos_is_local { local_tokens_used += nos_tok; } else { cloud_tokens_used += nos_tok; }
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
            let verify_shield = self.shield.sanitize_for_cloud(&json!({
                "passed": outcome.passed,
                "output": outcome.output,
                "tool_calls": outcome.tool_calls,
            }));
            _shield_guard.track(verify_shield.redaction_id.clone());
            let mut verify_pkt = KnowledgePacket::new(
                task_id,
                hop,
                self.max_hops,
                "nostos",
                "orchestrator",
                Some(last_hash.clone()),
                verify_shield.value,
            );
            verify_pkt.utis_redaction_id = Some(verify_shield.redaction_id);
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
            // Fail-closed re-sanitization before sending any local error text back to Cloud Orchestrator.
            let raw_reason = prev_error.clone().unwrap_or_else(|| "confidence/retry limit".into());
            let esc_shield = self.shield.sanitize_for_cloud(&json!({ "reason": raw_reason }));
            _shield_guard.track(esc_shield.redaction_id.clone());
            let mut esc_pkt = KnowledgePacket::new(
                task_id,
                hop,
                self.max_hops,
                "telemach",
                "orchestrator",
                Some(last_hash),
                esc_shield.value,
            );
            esc_pkt.utis_redaction_id = Some(esc_shield.redaction_id);
            emit(MsgKind::Escalation, &esc_pkt, &mut frame_latencies_us, &mut emitted_frames)?;
            let (head_val, head_tok) = backend.orchestrator_resolve(&esc_pkt)?;
            cloud_tokens_used += head_tok;
            orchestrator_tokens += head_tok;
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

        let metrics = TriangleMetrics {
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
            orchestrator_tokens,
            telemach_tokens,
            nostos_tokens,
            cloud_worker_tokens: 0,
            protocol: "LTP v1".to_string(),
            escalation_scope: "single-slot".to_string(),
            local_slots_passed: if succeeded && !escalated { 1 } else { 0 },
            micro_repaired_slots: if succeeded && !escalated && local_retries > 0 { 1 } else { 0 },
            escalated_slots: if escalated { 1 } else { 0 },
            continuations_used: 0,
            syntax_rollbacks: 0,
            git_checkpoints: 0,
            dag_nodes_completed: if succeeded { 1 } else { 0 },
            dag_nodes_total: 1,
            module_gates_passed: if succeeded { 1 } else { 0 },
            module_gates_total: 1,
        };
        self.persist_last_metrics(&metrics);

        Ok(TriangleRunResult {
            summary,
            final_answer,
            artifacts,
            metrics,
        })
    }

    /// Executes the full **LTP v2 / Laertes-Dreieck v3** multi-file DAG pipeline:
    /// Topological DAG -> Exclusive File Ownership -> 1-Hop Contract Context ->
    /// Header-Aware Slot-Filling + Auto-Continuation -> Transactional AST Patching ->
    /// Max-1 Local Micro-Repair -> Single-Slot Cloud Escalation -> Hard Module Gate +
    /// Layer 4b AST Attribute-Mutator Tracer -> Git Checkpoint + Frozen `contract_hash`.
    pub fn run_v2(
        &self,
        backend: &dyn LtpInferenceBackend,
        work_root: &Path,
        task_id: &str,
        plan: &LtpV2TaskPlan,
        cfg: &LtpV2Config,
    ) -> Result<TriangleRunResult, String> {
        self.run_v2_inner(backend, work_root, task_id, plan, cfg, None, 0, None)
    }

    /// Generates an `LtpV2TaskPlan` (DAG + skeletons + per-slot unit tests + module integration tests)
    /// using the `Orchestrator` after `UtisShield` sanitization, then executes `run_v2`.
    pub fn plan_and_run_v2(
        &self,
        backend: &dyn LtpInferenceBackend,
        work_root: &Path,
        task_id: &str,
        raw_task: Value,
        cfg: &LtpV2Config,
    ) -> Result<TriangleRunResult, String> {
        self.check_guard()?;
        let shielded = self.shield.sanitize_for_cloud(&raw_task);
        let _shield_guard = ShieldEvictGuard::new(&self.shield, shielded.redaction_id.clone());
        let prompt_str = serde_json::to_string_pretty(&shielded.value).unwrap_or_default();
        let system = "You are the LTP v2 Orchestrator. Return ONLY a single valid JSON object (no markdown prose) matching: \
{\"task\":\"short summary\",\"modules\":[{\"node\":{\"id\":\"...\",\"path\":\"...\",\"depends_on\":[],\"summary\":\"...\",\"language\":\"python\"},\
\"skeleton\":{\"file_path\":\"...\",\"header_imports\":\"...\",\"skeleton_code\":\"...\",\"slots\":[{\"slot_id\":\"...\",\"file_path\":\"...\",\"class_name\":null,\"func_name\":\"...\",\"signature\":\"def ...:\",\"indent\":\"\",\"description\":\"...\",\"unit_test_code\":\"...\"}],\"module_integration_test\":\"...\"}}]}. \
Do NOT write function implementations inside skeleton_code (use `pass` stubs). Keep unit_test_code and module_integration_test short single-line assertions.";

        let resp = backend.complete(&CompletionRequest {
            role: TriangleRole::Orchestrator,
            system: system.to_string(),
            messages: vec![ChatMessage::user(prompt_str)],
            assistant_prefill: None,
            stop: Vec::new(),
            max_tokens: 8192,
            temperature: 0.1,
        })?;

        let plan_json = parse_json_or_raw(&resp.text)
            .ok_or_else(|| {
                let tail: String = resp.text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
                format!("orchestrator returned invalid LTP v2 DAG plan JSON (finish={}, len={}): tail={tail}", resp.finish_reason, resp.text.len())
            })?;
        let plan: LtpV2TaskPlan = serde_json::from_value(plan_json)
            .map_err(|e| format!("parse LTP v2 TaskPlan: {e}"))?;

        self.run_v2_inner(
            backend,
            work_root,
            task_id,
            &plan,
            cfg,
            Some(&shielded.redaction_id),
            resp.in_tokens + resp.out_tokens,
            Some((resp.in_tokens, resp.out_tokens, resp.latency_ms)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_v2_inner(
        &self,
        backend: &dyn LtpInferenceBackend,
        work_root: &Path,
        task_id: &str,
        plan: &LtpV2TaskPlan,
        cfg: &LtpV2Config,
        existing_redaction_id: Option<&str>,
        plan_cloud_tokens: u64,
        plan_frame_stats: Option<(u64, u64, u64)>,
    ) -> Result<TriangleRunResult, String> {
        self.check_guard()?;

        let dag = ProjectDag {
            nodes: plan.modules.iter().map(|m| m.node.clone()).collect(),
        };
        let ordered_nodes = dag.topological_order()?;
        let by_id: HashMap<&str, &LtpV2ModulePlan> = plan
            .modules
            .iter()
            .map(|m| (m.node.id.as_str(), m))
            .collect();

        let total_slots: usize = plan.modules.iter().map(|m| m.skeleton.slots.len()).sum();
        let max_hops: u16 = ((total_slots * 6) + (plan.modules.len() * 4) + 16)
            .min(u16::MAX as usize) as u16;

        let journal = self.store.journal();
        let baseline_count = journal.count().unwrap_or(0);
        let mut emitted_frames = 0usize;
        let mut frame_latencies_us: Vec<f64> = Vec::new();
        let mut last_hash: Option<String> = None;
        let mut hop: u16 = 0;

        let emit_frame = |kind: MsgKind,
                          from: &str,
                          to: &str,
                          payload: Value,
                          tele: FrameTelemetry,
                          hop_ref: &mut u16,
                          prev: &mut Option<String>,
                          latencies: &mut Vec<f64>,
                          emitted: &mut usize|
         -> Result<(), String> {
            let mut pkt = KnowledgePacket::new(
                task_id,
                *hop_ref,
                max_hops,
                from,
                to,
                prev.clone(),
                payload,
            )
            .with_telemetry(tele);
            if let Some(rid) = existing_redaction_id {
                pkt.utis_redaction_id = Some(rid.to_string());
            }
            let t0 = Instant::now();
            let wire = encode_packet(kind, &pkt, false)?;
            let _ = decode_packet(&wire)?;
            latencies.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            journal.append(kind, &pkt, false)?;
            *prev = Some(pkt.content_hash);
            *hop_ref = hop_ref.saturating_add(1);
            *emitted += 1;
            Ok(())
        };

        let mut cloud_tokens_used = plan_cloud_tokens;
        let mut orchestrator_tokens = plan_cloud_tokens;
        let mut local_tokens_used = 0u64;
        let mut telemach_tokens = 0u64;
        let nostos_tokens = 0u64;
        let mut cloud_worker_tokens = 0u64;

        let mut local_slots_passed = 0usize;
        let mut micro_repaired_slots = 0usize;
        let mut escalated_slots = 0usize;
        let mut continuations_used = 0usize;
        let mut dag_nodes_completed = 0usize;
        let mut module_gates_passed = 0usize;
        let mut git_checkpoints = 0usize;
        let mut checkpoint_commits: Vec<String> = Vec::new();
        let mut artifacts: Vec<String> = Vec::new();
        let mut last_contract_hash: Option<String> = None;

        if let Some((pin, pout, plat)) = plan_frame_stats {
            emit_frame(
                MsgKind::TaskDispatch,
                "orchestrator",
                "telemach",
                json!({ "modules": ordered_nodes.len(), "slots": total_slots }),
                FrameTelemetry {
                    role: "orchestrator".into(),
                    slot_id: None,
                    in_tokens: pin,
                    out_tokens: pout,
                    escalated: false,
                    latency_ms: plat,
                    contract_hash: None,
                },
                &mut hop,
                &mut last_hash,
                &mut frame_latencies_us,
                &mut emitted_frames,
            )?;
        }

        let mut patcher = TransactionalAstPatcher::default();
        let mut contracts = ContractRegistry::default();
        let locks = OwnershipLockTable::default();
        let slot_cfg = SlotFillConfig {
            include_file_header: cfg.include_file_header,
            slot_budget_tokens: cfg.slot_budget_tokens,
            max_continuations: cfg.max_continuations,
            temperature: cfg.initial_temperature,
        };
        let escalation_role = TriangleRole::CloudWorker;

        let mut all_succeeded = true;
        let mut module_results: Vec<Value> = Vec::new();

        for node in &ordered_nodes {
            let mod_plan = by_id[node.id.as_str()];
            let _lock = locks.acquire(&node.path)?;
            let merged_skeleton = ensure_header_imports_in_skeleton(
                &mod_plan.skeleton.header_imports,
                &mod_plan.skeleton.skeleton_code,
            );
            patcher.init_file(work_root, &node.path, &merged_skeleton)?;

            let mut effective_skeleton = mod_plan.skeleton.clone();
            effective_skeleton.skeleton_code = merged_skeleton.clone();
            // The DAG node path is the validated file that `init_file` wrote; the orchestrator's
            // skeleton/slot paths may differ or be unsafe, so every later patch, test and gate uses it.
            effective_skeleton.file_path = node.path.clone();
            for slot in &mut effective_skeleton.slots {
                slot.file_path = node.path.clone();
                if let Some(real_indent) =
                    crate::triangle::ast_patch::detect_slot_indent(&merged_skeleton, slot)
                {
                    slot.indent = real_indent;
                }
            }

            let one_hop_ctx = contracts.build_1hop_subgraph(node, cfg.one_hop_token_cap);
            let mut dep_hash = node
                .depends_on
                .last()
                .and_then(|d| contracts.get(d))
                .map(|c| c.contract_hash.clone());

            for slot in &effective_skeleton.slots {
                let local_res = execute_slot_with_micro_repair(
                    backend,
                    &mut patcher,
                    work_root,
                    &effective_skeleton,
                    slot,
                    &one_hop_ctx,
                    cfg.max_local_retries,
                    &slot_cfg,
                    cfg.micro_repair_temperature,
                )?;

                for att in &local_res.attempts {
                    let tot = att.in_tokens + att.out_tokens;
                    telemach_tokens += tot;
                    if backend.role_is_local(att.role) {
                        local_tokens_used += tot;
                    } else {
                        cloud_tokens_used += tot;
                    }
                    continuations_used += usize::from(att.continuations_used);
                    emit_frame(
                        MsgKind::DiffProposal,
                        "telemach",
                        "nostos",
                        json!({ "slot": slot.slot_id, "file": node.path }),
                        FrameTelemetry {
                            role: "telemach".into(),
                            slot_id: Some(slot.slot_id.clone()),
                            in_tokens: att.in_tokens,
                            out_tokens: att.out_tokens,
                            escalated: false,
                            latency_ms: att.latency_ms,
                            contract_hash: dep_hash.clone(),
                        },
                        &mut hop,
                        &mut last_hash,
                        &mut frame_latencies_us,
                        &mut emitted_frames,
                    )?;
                }

                // Refresh live skeleton_code so subsequent class methods see `__init__` attributes & updated code.
                if let Some(latest) = patcher.last_valid_snapshot(work_root, &node.path) {
                    effective_skeleton.skeleton_code = latest.to_string();
                }

                if local_res.passed_locally {
                    local_slots_passed += 1;
                    if local_res.micro_repaired {
                        micro_repaired_slots += 1;
                    }
                } else {
                    // Single-slot escalation: ONLY this broken function slot goes to CloudWorker/Orchestrator.
                    let raw_err = local_res
                        .last_error
                        .unwrap_or_else(|| "slot test failed after max_local_retries".into());
                    let shielded_err = self.shield.sanitize_for_cloud(&json!({ "error": raw_err }));
                    let esc_err_text = shielded_err.value["error"].as_str().unwrap_or("slot failed").to_string();
                    self.shield.evict(&shielded_err.redaction_id);

                    let esc = escalate_single_slot(
                        backend,
                        &mut patcher,
                        work_root,
                        &effective_skeleton,
                        slot,
                        &one_hop_ctx,
                        &esc_err_text,
                        escalation_role,
                        &slot_cfg,
                    )?;
                    let esc_tok = esc.in_tokens + esc.out_tokens;
                    if escalation_role == TriangleRole::CloudWorker {
                        cloud_worker_tokens += esc_tok;
                    } else {
                        orchestrator_tokens += esc_tok;
                    }
                    if !backend.role_is_local(esc.role_used) {
                        cloud_tokens_used += esc_tok;
                    } else {
                        local_tokens_used += esc_tok;
                    }
                    escalated_slots += 1;
                    continuations_used += usize::from(esc.continuations_used);
                    if let Some(latest) = patcher.last_valid_snapshot(work_root, &node.path) {
                        effective_skeleton.skeleton_code = latest.to_string();
                    }
                    emit_frame(
                        MsgKind::Escalation,
                        esc.role_used.as_str(),
                        "nostos",
                        json!({ "slot": slot.slot_id, "passed": esc.test_passed, "scope": "single-slot" }),
                        FrameTelemetry {
                            role: esc.role_used.as_str().to_string(),
                            slot_id: Some(slot.slot_id.clone()),
                            in_tokens: esc.in_tokens,
                            out_tokens: esc.out_tokens,
                            escalated: true,
                            latency_ms: esc.latency_ms,
                            contract_hash: dep_hash.clone(),
                        },
                        &mut hop,
                        &mut last_hash,
                        &mut frame_latencies_us,
                        &mut emitted_frames,
                    )?;
                }
            }

            // Hard Module Integration Gate (Nostos deterministic compiler + integration test)
            let mut gate_res = run_module_gate(work_root, &effective_skeleton);
            if !gate_res.passed && !effective_skeleton.slots.is_empty() {
                // Layer 4b AST Attribute-Mutator Tracer: identify exact offending slot(s) and escalate ONLY those
                let cur_src = std::fs::read_to_string(work_root.join(&node.path)).unwrap_or_default();
                let mut traced = trace_attribute_mutator_slots(&cur_src, &gate_res.output, &effective_skeleton.slots);
                if traced.is_empty() {
                    // Fallback: prefer exact traceback `in <func_name>` match before last slot
                    if let Some(s) = effective_skeleton
                        .slots
                        .iter()
                        .find(|s| gate_res.output.contains(&format!("in {}", s.func_name)))
                        .or_else(|| {
                            effective_skeleton
                                .slots
                                .iter()
                                .find(|s| gate_res.output.contains(&s.func_name))
                        })
                        .or_else(|| effective_skeleton.slots.last())
                    {
                        traced.push(s.slot_id.clone());
                    }
                }
                for guilty_id in traced.into_iter().take(1) {
                    if let Some(guilty_slot) = effective_skeleton.slots.iter().find(|s| s.slot_id == guilty_id) {
                        let shielded_tb = self.shield.sanitize_for_cloud(&json!({ "traceback": gate_res.output }));
                        let tb_text = shielded_tb.value["traceback"].as_str().unwrap_or("module gate failed").to_string();
                        self.shield.evict(&shielded_tb.redaction_id);

                        let esc = escalate_single_slot(
                            backend,
                            &mut patcher,
                            work_root,
                            &effective_skeleton,
                            guilty_slot,
                            &one_hop_ctx,
                            &format!("Cross-method AST Attribute-Mutator target `{}`.\n{tb_text}", guilty_slot.slot_id),
                            escalation_role,
                            &slot_cfg,
                        )?;
                        let esc_tok = esc.in_tokens + esc.out_tokens;
                        if escalation_role == TriangleRole::CloudWorker {
                            cloud_worker_tokens += esc_tok;
                        } else {
                            orchestrator_tokens += esc_tok;
                        }
                        if !backend.role_is_local(esc.role_used) {
                            cloud_tokens_used += esc_tok;
                        } else {
                            local_tokens_used += esc_tok;
                        }
                        escalated_slots += 1;
                        continuations_used += usize::from(esc.continuations_used);
                        emit_frame(
                            MsgKind::Escalation,
                            esc.role_used.as_str(),
                            "nostos",
                            json!({ "slot": guilty_slot.slot_id, "healer": "ast_attribute_mutator", "passed": esc.test_passed }),
                            FrameTelemetry {
                                role: esc.role_used.as_str().to_string(),
                                slot_id: Some(guilty_slot.slot_id.clone()),
                                in_tokens: esc.in_tokens,
                                out_tokens: esc.out_tokens,
                                escalated: true,
                                latency_ms: esc.latency_ms,
                                contract_hash: dep_hash.clone(),
                            },
                            &mut hop,
                            &mut last_hash,
                            &mut frame_latencies_us,
                            &mut emitted_frames,
                        )?;
                    }
                }
                gate_res = run_module_gate(work_root, &effective_skeleton);
            }

            let mut checkpoint_sha: Option<String> = None;
            if gate_res.passed {
                module_gates_passed += 1;
                let contract = contracts.freeze_module(work_root, &node.id, &node.path)?;
                dep_hash = Some(contract.contract_hash.clone());
                last_contract_hash = Some(contract.contract_hash.clone());
                if cfg.git_checkpoints {
                    if let Some(sha) = git_checkpoint(work_root, &node.id, &node.path, &contract.contract_hash)? {
                        git_checkpoints += 1;
                        checkpoint_commits.push(sha.clone());
                        checkpoint_sha = Some(sha);
                    }
                }
                dag_nodes_completed += 1;
            } else {
                all_succeeded = false;
            }

            emit_frame(
                MsgKind::VerifyResult,
                "nostos",
                "orchestrator",
                json!({
                    "node": node.id,
                    "path": node.path,
                    "passed": gate_res.passed,
                    "compiler_ok": gate_res.compiler_ok,
                    "checkpoint": checkpoint_sha,
                }),
                FrameTelemetry {
                    role: "nostos".into(),
                    slot_id: None,
                    in_tokens: 0,
                    out_tokens: 0,
                    escalated: false,
                    latency_ms: gate_res.duration_ms,
                    contract_hash: dep_hash,
                },
                &mut hop,
                &mut last_hash,
                &mut frame_latencies_us,
                &mut emitted_frames,
            )?;

            if let Ok(src_bytes) = std::fs::read(work_root.join(&node.path)) {
                if let Ok(cref) = self.store.put("module", &node.path, &src_bytes) {
                    artifacts.push(cref.hash);
                }
            }
            module_results.push(json!({
                "id": node.id,
                "path": node.path,
                "gate_passed": gate_res.passed,
                "checkpoint": checkpoint_sha,
                "output": gate_res.output,
            }));

            if !gate_res.passed {
                break;
            }
        }

        let entries = journal.replay_and_recover()?;
        LtpJournal::verify_lineage(&entries)?;
        let replayed_delta = entries.len().saturating_sub(baseline_count);
        let packet_loss_count = emitted_frames.saturating_sub(replayed_delta) as u64;

        let baseline = plan
            .monolith_baseline_tokens
            .unwrap_or(cfg.monolith_baseline_tokens)
            .max(1);
        let saved_tokens = baseline.saturating_sub(cloud_tokens_used);
        let saved_pct = ((saved_tokens as f64 / baseline as f64) * 1000.0).round() / 10.0;
        let p50 = TriangleMetrics::percentile_us(&mut frame_latencies_us, 0.50);
        let p99 = TriangleMetrics::percentile_us(&mut frame_latencies_us, 0.99);

        let metrics = TriangleMetrics {
            task_id: task_id.to_string(),
            succeeded: all_succeeded,
            escalated: escalated_slots > 0,
            cloud_tokens_used,
            local_tokens_used,
            monolith_baseline_tokens: baseline,
            saved_tokens,
            saved_pct,
            hops: hop,
            local_retries: (micro_repaired_slots.min(u8::MAX as usize)) as u8,
            p50_frame_us: (p50 * 100.0).round() / 100.0,
            p99_frame_us: (p99 * 100.0).round() / 100.0,
            packet_loss_count,
            sisyphus_interventions: 0,
            cascade_escalations: escalated_slots,
            speculate_hits: 0,
            budget_regime: "Normal".to_string(),
            orchestrator_tokens,
            telemach_tokens,
            nostos_tokens,
            cloud_worker_tokens,
            protocol: LTP_V2_PROTOCOL.to_string(),
            escalation_scope: "single-slot".to_string(),
            local_slots_passed,
            micro_repaired_slots,
            escalated_slots,
            continuations_used,
            syntax_rollbacks: patcher.rollbacks,
            git_checkpoints,
            dag_nodes_completed,
            dag_nodes_total: ordered_nodes.len(),
            module_gates_passed,
            module_gates_total: ordered_nodes.len(),
        };
        self.persist_last_metrics(&metrics);

        Ok(TriangleRunResult {
            summary: format!(
                "LTP v2 {task_id}: {} ({dag_nodes_completed}/{} DAG nodes, gates {module_gates_passed}/{}, cloud_tok={cloud_tokens_used}, saved={saved_pct}%)",
                if all_succeeded { "ok" } else { "failed" },
                ordered_nodes.len(),
                ordered_nodes.len()
            ),
            final_answer: json!({
                "protocol": LTP_V2_PROTOCOL,
                "contract_hash": last_contract_hash,
                "checkpoints": checkpoint_commits,
                "modules": module_results,
            }),
            artifacts,
            metrics,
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
        assert_eq!(pipe.shield.table_len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escalation_resanitizes_local_secrets_and_evicts_shield_tables() {
        struct SecretLeakSim;
        impl WorkerBackend for SecretLeakSim {
            fn plan(&self, _t: &KnowledgePacket) -> Result<(Value, u64), String> {
                Ok((json!({"plan": "inspect config", "target": "../../../etc/passwd"}), 120))
            }
            fn telemach_patch(&self, _p: &KnowledgePacket, restored: &Value, _e: Option<&str>, attempt: u8) -> Result<(Value, u64), String> {
                assert_eq!(restored["target"], json!("src/lib.rs"), "unsafe target traversal must normalize");
                assert!(restored["task"].as_str().unwrap_or("").contains("alice@example.com"), "restored task must reach telemach");
                assert_eq!(restored["plan"], json!("inspect config"), "orchestrator plan must reach telemach");
                Ok((json!({"diff": "noop", "attempt": attempt}), 90))
            }
            fn nostos_verify(&self, _p: &KnowledgePacket, _d: &Value) -> Result<(VerifyOutcome, u64), String> {
                Ok((
                    VerifyOutcome {
                        passed: false,
                        output: "local test failed for bob@secret.org with key sk-proj-1234567890abcdefghijklmnop".to_string(),
                        tool_calls: 1,
                        confidence_logits: [1.0, 0.9],
                    },
                    60,
                ))
            }
            fn orchestrator_resolve(&self, esc: &KnowledgePacket) -> Result<(Value, u64), String> {
                let reason = esc.payload["reason"].as_str().unwrap_or("");
                assert!(!reason.contains("bob@secret.org"), "raw email leaked into escalation: {reason}");
                assert!(!reason.contains("sk-proj-1234567890"), "raw secret leaked into escalation: {reason}");
                Ok((json!({"resolved_by": "orchestrator", "reason": reason}), 150))
            }
        }

        let (dir, pipe) = temp_pipe("esc-sanitize");
        let pipe = pipe.with_limits(6, 1);
        let res = pipe.run(Arc::new(SecretLeakSim), "t-leak", json!({"task": "check alice@example.com auth"})).unwrap();
        assert!(res.metrics.escalated);
        assert_eq!(pipe.shield.table_len(), 0, "UtisShield tables must be evicted after run()");
        let entries = pipe.store().journal().replay_and_recover().unwrap();
        let verify_entry = entries.iter().find(|e| e.0 == MsgKind::VerifyResult).expect("verify journal frame");
        let verify_out = verify_entry.1.payload["output"].as_str().unwrap_or("");
        assert!(!verify_out.contains("bob@secret.org"), "raw email persisted in journal: {verify_out}");
        assert!(!verify_out.contains("sk-proj-1234567890"), "raw secret persisted in journal: {verify_out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_run_guard_blocks_triangle_execution() {
        let (dir, pipe) = temp_pipe("guard-block");
        let pipe = pipe.with_guard(|| Err("Teams-Plan erforderlich (Server-Host erkannt)".into()));
        let sim = Arc::new(SimulatorBackend::default());
        let err = pipe
            .run(sim, "t-guard", json!({"task": "blocked"}))
            .unwrap_err();
        assert!(err.contains("Teams-Plan"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_slot_escalation_triggers_after_max_1_local_retry() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use crate::triangle::slots::SlotSpec;
        use std::sync::Mutex;

        struct MixedSlotBackend {
            calls: Mutex<Vec<(TriangleRole, String)>>,
        }
        impl LtpInferenceBackend for MixedSlotBackend {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let prompt = req.messages.last().map(|m| m.content.as_str()).unwrap_or("");
                self.calls
                    .lock()
                    .unwrap()
                    .push((req.role, req.assistant_prefill.clone().unwrap_or_default()));

                let (text, is_local, in_t, out_t) = match req.role {
                    TriangleRole::Telemach => {
                        if prompt.contains("compute_hard") {
                            ("    return 0\n```".to_string(), true, 140, 18)
                        } else {
                            ("    return x + 1\n```".to_string(), true, 120, 15)
                        }
                    }
                    TriangleRole::CloudWorker | TriangleRole::Orchestrator => {
                        // Cloud receives ONLY compute_hard, never trivial_ok!
                        assert!(
                            prompt.contains("compute_hard") && !prompt.contains("trivial_ok"),
                            "escalation prompt must stay scoped to single broken slot: {prompt}"
                        );
                        ("    return x * x + 1\n```".to_string(), false, 160, 20)
                    }
                    _ => unreachable!(),
                };
                Ok(CompletionResponse {
                    text,
                    finish_reason: "stop".into(),
                    in_tokens: in_t,
                    out_tokens: out_t,
                    latency_ms: 10,
                    is_local,
                })
            }
        }

        let (dir, pipe) = temp_pipe("single-slot-esc");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let plan = LtpV2TaskPlan {
            task: "two slots".into(),
            monolith_baseline_tokens: None,
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "math_mod".into(),
                    path: "math_mod.py".into(),
                    depends_on: vec![],
                    summary: "helpers".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "math_mod.py".into(),
                    header_imports: "".into(),
                    skeleton_code: "def trivial_ok(x: int) -> int:\n    pass\n\ndef compute_hard(x: int) -> int:\n    pass\n".into(),
                    slots: vec![
                        SlotSpec {
                            slot_id: "math_mod.py::trivial_ok".into(),
                            file_path: "math_mod.py".into(),
                            class_name: None,
                            func_name: "trivial_ok".into(),
                            signature: "def trivial_ok(x: int) -> int:".into(),
                            indent: "".into(),
                            description: "return x + 1".into(),
                            unit_test_code: "assert trivial_ok(4) == 5".into(),
                        },
                        SlotSpec {
                            slot_id: "math_mod.py::compute_hard".into(),
                            file_path: "math_mod.py".into(),
                            class_name: None,
                            func_name: "compute_hard".into(),
                            signature: "def compute_hard(x: int) -> int:".into(),
                            indent: "".into(),
                            description: "return x * x + 1".into(),
                            unit_test_code: "assert compute_hard(3) == 10".into(),
                        },
                    ],
                    module_integration_test: "assert trivial_ok(2) == 3 and compute_hard(4) == 17".into(),
                },
            }],
        };

        let backend = MixedSlotBackend {
            calls: Mutex::new(Vec::new()),
        };
        let cfg = LtpV2Config {
            git_checkpoints: false,
            ..LtpV2Config::default()
        };
        let res = pipe.run_v2(&backend, &work, "t-esc", &plan, &cfg).unwrap();
        assert!(res.metrics.succeeded);
        assert_eq!(res.metrics.local_slots_passed, 1);
        assert_eq!(res.metrics.escalated_slots, 1);
        assert_eq!(res.metrics.module_gates_passed, 1);
        assert!(res.metrics.saved_pct > 95.0, "saved_pct={}", res.metrics.saved_pct);

        let calls = backend.calls.lock().unwrap();
        let tele_calls = calls.iter().filter(|(r, _)| *r == TriangleRole::Telemach).count();
        let cloud_calls = calls.iter().filter(|(r, _)| *r == TriangleRole::CloudWorker).count();
        // trivial_ok: 1 Telemach call; compute_hard: 1 initial + max 1 local retry = 2 Telemach calls -> 3 total local calls
        assert_eq!(tele_calls, 3, "expected 1 + (1 + 1 max_local_retry) = 3 Telemach calls");
        assert_eq!(cloud_calls, 1, "expected exactly 1 single-slot escalation call");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ast_attribute_mutator_healer_heals_cross_method_bug_via_pipeline() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use crate::triangle::slots::SlotSpec;
        use std::sync::Mutex;

        struct CrossMethodBugBackend {
            cloud_targets: Mutex<Vec<String>>,
        }
        impl LtpInferenceBackend for CrossMethodBugBackend {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let prompt = req.messages.last().map(|m| m.content.as_str()).unwrap_or("");
                if req.role == TriangleRole::Telemach {
                    let body = if prompt.contains("Slot: worker.py::Worker.__init__") {
                        "        self._stop = threading.Event()\n```"
                    } else if prompt.contains("Slot: worker.py::Worker.cancel") {
                        // Subtle invariant bug: locally passes isolated test, breaks `is_stopped()` at module gate!
                        "        self._stop = False\n```"
                    } else {
                        "        return self._stop.is_set()\n```"
                    };
                    return Ok(CompletionResponse {
                        text: body.into(),
                        finish_reason: "stop".into(),
                        in_tokens: 130,
                        out_tokens: 18,
                        latency_ms: 8,
                        is_local: true,
                    });
                }
                self.cloud_targets.lock().unwrap().push(prompt.to_string());
                Ok(CompletionResponse {
                    text: "        self._stop.set()\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 150,
                    out_tokens: 14,
                    latency_ms: 12,
                    is_local: false,
                })
            }
        }

        let (dir, pipe) = temp_pipe("layer4b");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let plan = LtpV2TaskPlan {
            task: "worker event".into(),
            monolith_baseline_tokens: None,
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "worker".into(),
                    path: "worker.py".into(),
                    depends_on: vec![],
                    summary: "stop flag worker".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "worker.py".into(),
                    header_imports: "import threading\n".into(),
                    skeleton_code: "import threading\n\nclass Worker:\n    def __init__(self):\n        pass\n\n    def cancel(self):\n        pass\n\n    def is_stopped(self) -> bool:\n        pass\n".into(),
                    slots: vec![
                        SlotSpec {
                            slot_id: "worker.py::Worker.__init__".into(),
                            file_path: "worker.py".into(),
                            class_name: Some("Worker".into()),
                            func_name: "__init__".into(),
                            signature: "def __init__(self):".into(),
                            indent: "    ".into(),
                            description: "initialize self._stop = threading.Event()".into(),
                            unit_test_code: "w = Worker(); assert w._stop is not None".into(),
                        },
                        SlotSpec {
                            slot_id: "worker.py::Worker.cancel".into(),
                            file_path: "worker.py".into(),
                            class_name: Some("Worker".into()),
                            func_name: "cancel".into(),
                            signature: "def cancel(self):".into(),
                            indent: "    ".into(),
                            description: "signal stop".into(),
                            unit_test_code: "w = Worker(); w.cancel()".into(),
                        },
                        SlotSpec {
                            slot_id: "worker.py::Worker.is_stopped".into(),
                            file_path: "worker.py".into(),
                            class_name: Some("Worker".into()),
                            func_name: "is_stopped".into(),
                            signature: "def is_stopped(self) -> bool:".into(),
                            indent: "    ".into(),
                            description: "return bool self._stop.is_set()".into(),
                            unit_test_code: "w = Worker(); assert w.is_stopped() is False".into(),
                        },
                    ],
                    module_integration_test: "w = Worker(); assert w.is_stopped() is False; w.cancel(); assert w.is_stopped() is True".into(),
                },
            }],
        };

        let backend = CrossMethodBugBackend {
            cloud_targets: Mutex::new(Vec::new()),
        };
        let cfg = LtpV2Config {
            git_checkpoints: false,
            ..LtpV2Config::default()
        };
        let res = pipe.run_v2(&backend, &work, "t-4b", &plan, &cfg).unwrap();
        assert!(res.metrics.succeeded, "module gate healer must recover cross-method bug: {:?}", res.final_answer);
        assert_eq!(res.metrics.module_gates_passed, 1);
        assert_eq!(res.metrics.escalated_slots, 1);
        let targets = backend.cloud_targets.lock().unwrap();
        assert_eq!(targets.len(), 1);
        assert!(targets[0].contains("worker.py::Worker.cancel"), "must escalate only guilty slot `cancel`: {}", targets[0]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "Requires live local Telemach HTTP server on 127.0.0.1:11436 and Cloud Orchestrator credentials"]
    fn live_multifile_ltp_v2_integration() {
        use crate::triangle::backend::HttpOpenAiBackend;

        let home_penelope = crate::platform::home().join(".penelope");
        let mut ctx = crate::config::load(&home_penelope);
        assert!(
            crate::triangle::backend::probe_tcp_ready("127.0.0.1:11436"),
            "start local Telemach server on 127.0.0.1:11436 before running live integration test"
        );
        ctx.cfg["triangle"]["slots"]["telemach"] = json!({
            "kind": "openai",
            "base_url": "http://127.0.0.1:11436/v1",
            "model": "laertes/telemach:1.5b",
            "api_key": "local"
        });

        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let repo = std::env::temp_dir().join(format!("penelope-ltp-v2-live-{nanos}"));
        std::fs::create_dir_all(repo.join(".penelope")).unwrap();
        assert!(
            Command::new("git")
                .args(["init", &repo.to_string_lossy()])
                .stdin(Stdio::null())
                .status()
                .unwrap()
                .success()
        );
        std::fs::write(repo.join(".gitignore"), ".penelope/\n__pycache__/\n").unwrap();

        let pipe = TrianglePipeline::open(&repo.join(".penelope/triangle")).unwrap();
        let backend = HttpOpenAiBackend::from_ctx(&ctx);
        let task = json!({
            "task": "Create a clean 3-module Python task tracker package at repo root with strict DAG dependencies: \
1) `models.py`: dataclass `Task(id: int, title: str, done: bool = False)` and method `Task.format_line(self) -> str` returning `'[x] <title>'` if done else `'[ ] <title>'`. \
2) `storage.py` (depends_on: `[\"models\"]`): class `TaskStore` with `__init__(self)` initializing `self._tasks = {}`, `add(self, title: str) -> Task`, `mark_done(self, task_id: int) -> Task`, and `list_all(self) -> list[Task]`. \
3) `service.py` (depends_on: `[\"models\", \"storage\"]`): class `TaskService` with `__init__(self)` creating `self.store = TaskStore()`, `create_and_complete(self, title: str) -> Task`, and `report(self) -> list[str]` returning `t.format_line()` for each `t` in `self.store.list_all()`. \
Every slot must have an executable `unit_test_code` assertion and every module must have `module_integration_test`."
        });

        let res = pipe
            .plan_and_run_v2(&backend, &repo, "live-multifile", task, &LtpV2Config::default())
            .expect("live LTP v2 plan_and_run_v2");
        println!(
            "LIVE_LTP_V2_RESULT={}",
            serde_json::to_string_pretty(&res).unwrap()
        );
        if !res.metrics.succeeded {
            for f in ["models.py", "storage.py", "service.py"] {
                if let Ok(c) = std::fs::read_to_string(repo.join(f)) {
                    println!("--- {f} ---\n{c}");
                }
            }
        }

        assert!(res.metrics.succeeded, "live integration did not succeed: {}", res.summary);
        assert_eq!(res.metrics.dag_nodes_completed, res.metrics.dag_nodes_total);
        assert!(res.metrics.module_gates_total >= 3);
        assert_eq!(res.metrics.module_gates_passed, res.metrics.module_gates_total);
        assert!(res.metrics.git_checkpoints >= 3, "git_checkpoints={}", res.metrics.git_checkpoints);
        assert!(res.metrics.saved_pct > 90.0, "saved_pct={}", res.metrics.saved_pct);
        assert_eq!(res.metrics.packet_loss_count, 0);

        let entries = pipe.store().journal().replay_and_recover().unwrap();
        LtpJournal::verify_lineage(&entries).unwrap();
        let _ = std::fs::remove_dir_all(&repo);
    }
}
