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
use crate::triangle::backend::{
    perform_latent_plug_handoff, ChatMessage, CompletionRequest, LtpInferenceBackend,
};
use crate::triangle::dag::{ContractRegistry, DagNode, OwnershipLockTable, ProjectDag};
use crate::triangle::escalation::{escalate_single_slot_with_check, escalate_single_slot_with_context};
use crate::triangle::gate::{git_checkpoint_batch, run_module_gate_with_check, trace_attribute_mutator_slots};
use crate::triangle::metrics::TriangleMetrics;
use crate::triangle::protocol::{
    decode_packet, encode_context_projection_plug, encode_packet, DualModeHandoff,
    FrameTelemetry, KnowledgePacket, MsgKind, LTP_V2_PROTOCOL,
};
use crate::triangle::repair::{execute_slot_with_micro_repair_checked_with_mode, ExecutionMode};
use crate::triangle::roles::{TriangleRole, UtisShield};
use crate::triangle::slots::{ModuleSkeleton, SlotFillConfig, SlotSpec};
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
#[cfg(test)]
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

fn extract_fenced_code_v1(raw: &str) -> Option<String> {
    let mut best: Option<&str> = None;
    let mut rest = raw;
    while let Some(open) = rest.find("```") {
        let after_open = &rest[open + 3..];
        let body_start = after_open.find('\n').map(|i| i + 1).unwrap_or(0);
        let after_lang = &after_open[body_start..];
        if let Some(close) = after_lang.find("```") {
            let block = after_lang[..close].trim();
            if !block.is_empty() {
                best = Some(block);
            }
            rest = &after_lang[close + 3..];
        } else {
            let tail = after_lang.trim();
            if !tail.is_empty() {
                best = Some(tail);
            }
            break;
        }
    }
    best.map(|s| format!("{s}\n"))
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
        let extracted = restored_diff["diff"].as_str().and_then(extract_fenced_code_v1);
        let rel_target = sanitize_relative_target(
            restored_diff["target"].as_str().unwrap_or("src/lib.rs"),
        );
        if let Some(cmd) = &self.verify_cmd {
            let target_abs = self.work_root.join(&rel_target);
            let mut backup: Option<(PathBuf, Option<Vec<u8>>)> = None;
            if let Some(ref candidate) = extracted {
                if let Err(syn_err) = crate::triangle::ast_patch::validate_syntax_string(&target_abs, candidate) {
                    return Ok((
                        VerifyOutcome {
                            passed: false,
                            output: format!("syntax error in proposed patch for {rel_target}: {syn_err}"),
                            tool_calls: 1,
                            confidence_logits: [1.5, 1.8],
                        },
                        0,
                    ));
                }
                let prev = std::fs::read(&target_abs).ok();
                if let Some(parent) = target_abs.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                if std::fs::write(&target_abs, candidate.as_bytes()).is_ok() {
                    backup = Some((target_abs.clone(), prev));
                }
            }
            let (code, output, dur) = crate::triangle::repair::run_shell_command_bounded(
                &self.work_root,
                cmd,
                60,
            );
            let passed = code == Some(0);
            if !passed {
                if let Some((path, prev)) = backup {
                    match prev {
                        Some(bytes) => {
                            let _ = std::fs::write(path, bytes);
                        }
                        None => {
                            let _ = std::fs::remove_file(path);
                        }
                    }
                }
            }
            let clipped: String = output.trim().chars().take(1200).collect();
            return Ok((
                VerifyOutcome {
                    passed,
                    output: if clipped.is_empty() {
                        format!("command `{cmd}` exited with {:?}", code)
                    } else {
                        clipped
                    },
                    tool_calls: 1,
                    confidence_logits: if passed { [4.5, 0.2] } else { [1.8, 1.4] },
                },
                dur,
            ));
        }

        if let Some(ref candidate) = extracted {
            if let Err(syn_err) = crate::triangle::ast_patch::validate_syntax_string(Path::new(&rel_target), candidate) {
                return Ok((
                    VerifyOutcome {
                        passed: false,
                        output: format!("syntax error in proposed patch: {syn_err}"),
                        tool_calls: 1,
                        confidence_logits: [1.6, 1.7],
                    },
                    0,
                ));
            }
        }

        let prompt = format!(
            "Verify this proposed change JSON strictly. Set \"passed\": false if anything is truncated, incomplete, or fails requirements:\n{}",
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
            .unwrap_or_else(|| {
                let low = reply.text.to_ascii_lowercase();
                extracted.is_some() && !low.contains("fail") && !low.contains("missing") && !low.contains("error")
            });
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
    let trimmed = skeleton_code.trim_start();
    // Preserve mandatory leading directives (`package ...;`, `#![...]`, `from __future__`, `'use strict'`, shebang)
    let mut preamble = Vec::new();
    let mut rest_lines = Vec::new();
    let mut in_preamble = true;
    for line in trimmed.lines() {
        let t = line.trim();
        if in_preamble
            && (t.is_empty()
                || t.starts_with("#!")
                || t.starts_with("#![")
                || t.starts_with("package ")
                || t.starts_with("from __future__ ")
                || t == "'use strict';"
                || t == "\"use strict\";"
                || t == "'use client';"
                || t == "\"use client\";")
        {
            preamble.push(line);
        } else {
            in_preamble = false;
            rest_lines.push(line);
        }
    }
    let preamble_clean: Vec<&str> = preamble.into_iter().filter(|l| !l.trim().is_empty()).collect();
    if preamble_clean.is_empty() {
        format!("{}\n\n{}", missing.join("\n"), trimmed)
    } else {
        format!(
            "{}\n\n{}\n\n{}",
            preamble_clean.join("\n"),
            missing.join("\n"),
            rest_lines.join("\n").trim_start()
        )
    }
}

fn default_true() -> bool {
    true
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
    #[serde(default = "default_true")]
    pub overwrite_existing_files: bool,
    #[serde(default)]
    pub external_check_cmd: Option<String>,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
}

impl Default for LtpV2Config {
    fn default() -> Self {
        Self {
            max_local_retries: 1,
            slot_budget_tokens: 360,
            max_continuations: 2,
            initial_temperature: 0.15,
            micro_repair_temperature: 0.35,
            include_file_header: true,
            one_hop_token_cap: 1_500,
            // A commit on the branch of the person is theirs to order. Four of these stood on a research branch.
            git_checkpoints: false,
            monolith_baseline_tokens: MONOLITH_BASELINE_TOKENS,
            overwrite_existing_files: true,
            external_check_cmd: None,
            execution_mode: ExecutionMode::Batch,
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
        let (origin_t, origin_n) = (crate::ask::thread_origin(), crate::ask::thread_origin());
        let telemach_thread = std::thread::spawn(move || {
            crate::ask::adopt_origin(origin_t);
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
            crate::ask::adopt_origin(origin_n);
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
        let mut last_diff: Option<String> = None;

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
            last_diff = Some(diff_str);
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
            let esc_shield = self.shield.sanitize_for_cloud(&json!({
                "task": p0.payload["task"].clone(),
                "plan": p1.payload["plan"].clone(),
                "target": target_path,
                "last_diff": last_diff.clone().unwrap_or_default(),
                "reason": raw_reason,
            }));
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

        let (saved_tokens, saved_pct) = if !tele_is_local && !nos_is_local {
            (0, 0.0)
        } else {
            let st = MONOLITH_BASELINE_TOKENS.saturating_sub(cloud_tokens_used);
            let sp = ((st as f64 / MONOLITH_BASELINE_TOKENS as f64) * 1000.0).round() / 10.0;
            (st, sp)
        };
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
            cloud_in_tokens: cloud_tokens_used,
            cloud_out_tokens: 0,
            baseline_source: "fixed".to_string(),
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

    /// Extracts compact 1-hop declarations for symbols imported from existing workspace files
    /// (`from pkg.mod import Sym`, `from .mod import Sym`, `use crate::mod::Sym`, `from './mod'`).
    fn extract_imported_workspace_context(
        work_root: &Path,
        header_imports: &str,
        target_rel_path: &str,
        max_chars: usize,
    ) -> String {
        if header_imports.trim().is_empty() {
            return String::new();
        }
        let settled_root = work_root
            .canonicalize()
            .unwrap_or_else(|_| work_root.to_path_buf());
        let target_dir = Path::new(target_rel_path)
            .parent()
            .map(|p| work_root.join(p))
            .unwrap_or_else(|| work_root.to_path_buf());

        let resolve_safe_file = |candidates: Vec<PathBuf>| -> Option<PathBuf> {
            for cand in candidates {
                if !cand.is_file() {
                    continue;
                }
                if let Ok(canon) = cand.canonicalize() {
                    if canon.starts_with(&settled_root) {
                        return Some(canon);
                    }
                }
            }
            None
        };

        let extract_sym_block = |src: &str, sym: &str| -> Option<String> {
            let lines: Vec<&str> = src.lines().collect();
            let class_pats = [format!("class {sym}"), format!("struct {sym}"), format!("pub struct {sym}"), format!("interface {sym}")];
            let fn_pats = [format!("def {sym}("), format!("async def {sym}("), format!("fn {sym}("), format!("pub fn {sym}("), format!("function {sym}(")];
            for (idx, line) in lines.iter().enumerate() {
                let t = line.trim_start();
                let is_class = class_pats.iter().any(|p| {
                    t.starts_with(p.as_str())
                        && t[p.len()..].chars().next().map(|c| matches!(c, '(' | ':' | '{' | '<' | ' ')).unwrap_or(true)
                });
                let is_fn = fn_pats.iter().any(|p| t.starts_with(p.as_str()));
                if is_class || is_fn {
                    let max_lines = if is_class { 15 } else { 4 };
                    let end = (idx + max_lines).min(lines.len());
                    return Some(lines[idx..end].join("\n"));
                }
            }
            None
        };

        let mut chunks = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for raw_line in header_imports.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
                continue;
            }
            // Python: `from pkg.mod import Sym1, Sym2` or `from .mod import Sym1`
            if let Some(rest) = line.strip_prefix("from ") {
                if let Some((mod_part, sym_part)) = rest.split_once(" import ") {
                    let mod_name = mod_part.trim();
                    let sym_clean = sym_part.trim().trim_matches(|c| matches!(c, '(' | ')'));
                    // JS/TS relative import `... from './mod'` is skipped here cleanly
                    if mod_name.starts_with('\'') || mod_name.starts_with('"') {
                        continue;
                    }
                    let dots = mod_name.chars().take_while(|c| *c == '.').count();
                    let mod_tail = &mod_name[dots..];
                    let base_dir = if dots > 0 {
                        let mut d = target_dir.clone();
                        for _ in 1..dots {
                            if let Some(p) = d.parent() {
                                d = p.to_path_buf();
                            }
                        }
                        d
                    } else {
                        work_root.to_path_buf()
                    };
                    let rel_mod = mod_tail.replace('.', "/");
                    let candidates = if rel_mod.is_empty() {
                        vec![base_dir.join("__init__.py")]
                    } else {
                        vec![
                            base_dir.join(format!("{rel_mod}.py")),
                            base_dir.join(&rel_mod).join("__init__.py"),
                        ]
                    };
                    if let Some(file_path) = resolve_safe_file(candidates) {
                        if let Ok(src) = std::fs::read_to_string(&file_path) {
                            let rel_label = file_path
                                .strip_prefix(&settled_root)
                                .unwrap_or(&file_path)
                                .to_string_lossy()
                                .to_string();
                            for raw_s in sym_clean.split(',') {
                                let sym = raw_s.split(" as ").next().unwrap_or("").trim();
                                if sym.is_empty() || sym == "*" || !seen.insert((rel_label.clone(), sym.to_string())) {
                                    continue;
                                }
                                if let Some(block) = extract_sym_block(&src, sym) {
                                    chunks.push(format!("# Imported `{sym}` from {rel_label}:\n{block}"));
                                }
                            }
                        }
                    }
                    continue;
                }
            }
            // Rust: `use crate::foo::bar;`
            if let Some(rest) = line.strip_prefix("use crate::") {
                let cleaned = rest.trim_end_matches(';').trim();
                if let Some((mod_seg, sym_raw)) = cleaned.rsplit_once("::") {
                    let mod_rel = mod_seg.replace("::", "/");
                    let candidates = vec![
                        work_root.join("src").join(format!("{mod_rel}.rs")),
                        work_root.join("src").join(&mod_rel).join("mod.rs"),
                    ];
                    if let Some(file_path) = resolve_safe_file(candidates) {
                        if let Ok(src) = std::fs::read_to_string(&file_path) {
                            let rel_label = file_path
                                .strip_prefix(&settled_root)
                                .unwrap_or(&file_path)
                                .to_string_lossy()
                                .to_string();
                            for raw_s in sym_raw.trim_matches(|c| matches!(c, '{' | '}')).split(',') {
                                let sym = raw_s.split(" as ").next().unwrap_or("").trim();
                                if sym.is_empty() || !seen.insert((rel_label.clone(), sym.to_string())) {
                                    continue;
                                }
                                if let Some(block) = extract_sym_block(&src, sym) {
                                    chunks.push(format!("// Imported `{sym}` from {rel_label}:\n{block}"));
                                }
                            }
                        }
                    }
                }
            }
        }

        let joined = chunks.join("\n\n");
        if joined.chars().count() <= max_chars {
            joined
        } else {
            joined.chars().take(max_chars).collect()
        }
    }

    /// Normalizes `depends_on` before DAG sorting: maps path references to matching planned node IDs
    /// Expands a dependency reference (file path, extensionless path, Python dotted module, or
    /// Rust `crate::mod` path) into safe workspace-relative candidate file paths.
    fn module_dep_candidates(dep: &str) -> Vec<String> {
        let mut out = Vec::new();
        let trimmed = dep.trim().trim_start_matches("./");
        if trimmed.is_empty() {
            return out;
        }
        let push_rel = |cand: String, vec: &mut Vec<String>| {
            if !cand.is_empty()
                && Path::new(&cand)
                    .components()
                    .all(|c| matches!(c, std::path::Component::Normal(_)))
                && !vec.contains(&cand)
            {
                vec.push(cand);
            }
        };
        push_rel(trimmed.to_string(), &mut out);

        let slash_base = if trimmed.contains("::") {
            trimmed
                .trim_start_matches("crate::")
                .trim_start_matches("self::")
                .trim_start_matches("super::")
                .replace("::", "/")
        } else if !trimmed.contains('/')
            && trimmed.contains('.')
            && !matches!(
                trimmed.rsplit('.').next(),
                Some("py" | "rs" | "ts" | "tsx" | "js" | "jsx" | "go" | "java" | "json" | "toml")
            )
        {
            trimmed.replace('.', "/")
        } else if trimmed.contains('/')
            && Path::new(trimmed).extension().is_none()
        {
            trimmed.to_string()
        } else {
            String::new()
        };

        if !slash_base.is_empty() {
            for suffix in [
                ".py",
                "/__init__.py",
                ".rs",
                "/mod.rs",
                ".ts",
                ".tsx",
                ".js",
                ".jsx",
            ] {
                push_rel(format!("{slash_base}{suffix}"), &mut out);
            }
            if trimmed.contains("::") {
                for suffix in [".rs", "/mod.rs"] {
                    push_rel(format!("src/{slash_base}{suffix}"), &mut out);
                }
            }
        }
        out
    }

    /// Rewrites `depends_on` references that use planned module paths (or dotted/crate module
    /// notation) instead of `node.id`, strips references to already-existing files on disk
    /// that were excluded from `modules`, and auto-infers intra-plan DAG edges from `header_imports`.
    fn normalize_plan_dependencies(work_root: &Path, plan: &mut LtpV2TaskPlan) {
        let id_set: std::collections::HashSet<String> = plan
            .modules
            .iter()
            .map(|m| m.node.id.trim().to_string())
            .collect();
        let path_to_id: HashMap<String, String> = plan
            .modules
            .iter()
            .map(|m| (m.node.path.trim().to_string(), m.node.id.trim().to_string()))
            .collect();
        for m in &mut plan.modules {
            let mut next_deps = Vec::with_capacity(m.node.depends_on.len());
            let push_unique = |val: String, vec: &mut Vec<String>| {
                if !vec.contains(&val) {
                    vec.push(val);
                }
            };
            for raw_dep in &m.node.depends_on {
                let d = raw_dep.trim();
                if d.is_empty() || d == m.node.id.trim() {
                    continue;
                }
                if id_set.contains(d) {
                    push_unique(d.to_string(), &mut next_deps);
                    continue;
                }
                if let Some(mapped_id) = path_to_id.get(d) {
                    if mapped_id != m.node.id.trim() {
                        push_unique(mapped_id.clone(), &mut next_deps);
                    }
                    continue;
                }
                let candidates = Self::module_dep_candidates(d);
                if let Some(mapped_id) = candidates.iter().find_map(|c| path_to_id.get(c)) {
                    if mapped_id != m.node.id.trim() {
                        push_unique(mapped_id.clone(), &mut next_deps);
                    }
                    continue;
                }
                if candidates.iter().any(|c| work_root.join(c).exists()) {
                    // Existing workspace file/module already satisfied on disk; omit from DAG edges.
                    continue;
                }
                push_unique(d.to_string(), &mut next_deps);
            }
            m.node.depends_on = next_deps;
        }

        // Auto-infer missing intra-plan edges from module `header_imports` and `skeleton_code`
        // while verifying no topological cycle is introduced.
        let path_aliases: Vec<(String, Vec<String>)> = plan
            .modules
            .iter()
            .map(|m| {
                let norm = m.node.path.trim().replace('\\', "/");
                let no_ext = norm
                    .rsplit_once('.')
                    .map(|(b, _)| b)
                    .unwrap_or(&norm)
                    .trim_end_matches("/__init__")
                    .trim_end_matches("/mod");
                let dotted = no_ext.replace('/', ".");
                let crate_mod = no_ext.trim_start_matches("src/").replace('/', "::");
                let stem = Path::new(no_ext)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let mut aliases = Vec::new();
                for a in [dotted, crate_mod, stem, norm] {
                    if a.len() >= 2 && !aliases.contains(&a) {
                        aliases.push(a);
                    }
                }
                (m.node.id.trim().to_string(), aliases)
            })
            .collect();

        for idx in 0..plan.modules.len() {
            let cur_id = plan.modules[idx].node.id.trim().to_string();
            let ext = Path::new(&plan.modules[idx].node.path)
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("py");
            let combined_src = format!(
                "{}\n{}",
                plan.modules[idx].skeleton.header_imports,
                plan.modules[idx].skeleton.skeleton_code
            );
            let imports = crate::triangle::dag::extract_imports(&combined_src, ext);
            if imports.is_empty() {
                continue;
            }
            for (cand_id, aliases) in &path_aliases {
                if *cand_id == cur_id || plan.modules[idx].node.depends_on.contains(cand_id) {
                    continue;
                }
                let matches_import = imports.iter().any(|imp| {
                    aliases.iter().any(|alias| {
                        let mut from = 0usize;
                        while let Some(rel) = imp[from..].find(alias.as_str()) {
                            let pos = from + rel;
                            let end = pos + alias.len();
                            let ok_before = pos == 0
                                || !imp[..pos]
                                    .chars()
                                    .next_back()
                                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                            let ok_after = end == imp.len()
                                || !imp[end..]
                                    .chars()
                                    .next()
                                    .is_some_and(|c| c.is_alphanumeric() || c == '_');
                            if ok_before && ok_after {
                                return true;
                            }
                            from = end;
                        }
                        false
                    })
                });
                if !matches_import {
                    continue;
                }
                plan.modules[idx].node.depends_on.push(cand_id.clone());
                let test_dag = ProjectDag {
                    nodes: plan.modules.iter().map(|m| m.node.clone()).collect(),
                };
                if test_dag.topological_order().is_err() {
                    plan.modules[idx].node.depends_on.pop();
                }
            }
        }
    }

    /// Compacts source/test file previews by stripping trailing whitespace, collapsing consecutive
    /// blank lines, and skipping decorative divider comments while preserving code, types, and asserts.
    fn compact_source_preview(content: &str, max_chars: usize) -> String {
        if max_chars == 0 {
            return String::new();
        }
        let mut out_lines = Vec::new();
        let mut prev_blank = false;
        for raw_line in content.lines() {
            let line = raw_line.trim_end();
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if !prev_blank && !out_lines.is_empty() {
                    out_lines.push("");
                }
                prev_blank = true;
                continue;
            }
            let is_divider_comment = (trimmed.starts_with('#')
                || trimmed.starts_with("//")
                || trimmed.starts_with("/*"))
                && trimmed
                    .trim_start_matches(|c: char| matches!(c, '#' | '/' | '*' | ' '))
                    .trim_end_matches(|c: char| matches!(c, '*' | '/' | ' '))
                    .chars()
                    .all(|c| matches!(c, '-' | '=' | '_' | '~' | '*'));
            if is_divider_comment {
                continue;
            }
            prev_blank = false;
            out_lines.push(line);
        }
        let mut out = String::new();
        for l in out_lines {
            let extra = l.chars().count() + usize::from(!out.is_empty());
            if out.chars().count() + extra > max_chars {
                break;
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(l);
        }
        if out.is_empty() {
            content.chars().take(max_chars).collect()
        } else {
            out
        }
    }

    /// Preserves a compact prefix of a test file plus a deduplicated index of all trailing
    /// test definitions, symbol headers, and assertion signatures if the file exceeds `max_chars`.
    fn smart_test_preview(content: &str, max_chars: usize) -> String {
        let full_compact = Self::compact_source_preview(content, usize::MAX);
        if full_compact.chars().count() <= max_chars || max_chars < 1600 {
            return Self::compact_source_preview(content, max_chars);
        }
        let prefix_budget = max_chars.saturating_sub(1250);
        let prefix = Self::compact_source_preview(content, prefix_budget);
        let mut def_lines: Vec<String> = Vec::new();
        let mut assert_lines: Vec<String> = Vec::new();
        for raw in full_compact.lines() {
            let t = raw.trim();
            if t.is_empty() || prefix.contains(t) {
                continue;
            }
            let is_def = t.starts_with("def test_")
                || t.starts_with("async def test_")
                || t.starts_with("def ")
                || t.starts_with("class ")
                || t.starts_with("fn ")
                || t.starts_with("pub fn ")
                || t.starts_with("test(")
                || t.starts_with("it(");
            let is_assert = t.starts_with("assert ")
                || t.starts_with("assert!(")
                || t.starts_with("assert_eq!(");
            if is_def {
                let s = t.to_string();
                if !def_lines.contains(&s) {
                    def_lines.push(s);
                }
            } else if is_assert {
                let s = t.to_string();
                if !assert_lines.contains(&s) {
                    assert_lines.push(s);
                }
            }
        }
        if def_lines.is_empty() && assert_lines.is_empty() {
            return prefix;
        }
        let mut tail = String::from("# Remaining Test & Symbol Index:\n");
        for line in def_lines.into_iter().chain(assert_lines) {
            if tail.chars().count() + line.chars().count() + 1 > 1220 {
                break;
            }
            tail.push_str(&line);
            tail.push('\n');
        }
        format!("{prefix}\n\n{tail}")
    }

    /// Reads a workspace-relative file only if it canonicalizes strictly inside `settled_root` (blocking symlink escapes).
    fn read_settled_workspace_file(
        work_root: &Path,
        settled_root: &Path,
        rel: &Path,
    ) -> Option<String> {
        if rel.is_absolute()
            || !rel
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
        {
            return None;
        }
        let abs = work_root.join(rel);
        let canon = abs.canonicalize().ok()?;
        if !canon.starts_with(settled_root) || !canon.is_file() {
            return None;
        }
        std::fs::read_to_string(&canon).ok()
    }

    /// Reads up to `max_files` safe workspace-relative test files named inside `external_check_cmd`.
    fn collect_external_test_files(
        work_root: &Path,
        external_check_cmd: Option<&str>,
        max_files: usize,
    ) -> Vec<(String, String, bool)> {
        let cmd = external_check_cmd.unwrap_or("").trim();
        if cmd.is_empty() || max_files == 0 {
            return Vec::new();
        }
        let Ok(settled_root) = work_root.canonicalize() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for tok in cmd.split_whitespace() {
            if out.len() >= max_files {
                break;
            }
            let clean = tok.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
            if clean.is_empty()
                || out.iter().any(|(p, _, _): &(String, String, bool)| p == clean)
            {
                continue;
            }
            if let Some(text) = Self::read_settled_workspace_file(work_root, &settled_root, Path::new(clean)) {
                out.push((clean.to_string(), text, clean.ends_with(".py")));
            }
        }
        out
    }

    /// Extracts exported symbols required by `test_src` for the planned `module_path`
    /// (`from pkg.mod import a, b` and `use crate::mod::{a, b}`).
    fn extract_required_test_symbols(test_src: &str, module_path: &str) -> Vec<String> {
        let norm = module_path.trim().replace('\\', "/");
        let no_ext = norm
            .rsplit_once('.')
            .map(|(b, _)| b)
            .unwrap_or(&norm)
            .trim_end_matches("/__init__")
            .trim_end_matches("/mod");
        let dotted = no_ext.replace('/', ".");
        let crate_mod = no_ext.trim_start_matches("src/").replace('/', "::");
        let stem = Path::new(no_ext)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        let mut symbols: Vec<String> = Vec::new();
        let mut push_sym = |raw: &str| {
            let tok = raw
                .trim()
                .split(" as ")
                .next()
                .unwrap_or("")
                .trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            let is_upper_const = !tok.is_empty()
                && tok.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
            if !tok.is_empty()
                && tok != "*"
                && !is_upper_const
                && !symbols.contains(&tok.to_string())
            {
                symbols.push(tok.to_string());
            }
        };

        let mut in_paren_import = false;
        for line in test_src.lines() {
            let t = line.trim();
            if in_paren_import {
                let (part, done) = match t.split_once(')') {
                    Some((before, _)) => (before, true),
                    None => (t, false),
                };
                for item in part.split(',') {
                    push_sym(item);
                }
                if done {
                    in_paren_import = false;
                }
                continue;
            }
            if !dotted.is_empty() {
                let prefix_full = format!("from {dotted} import ");
                let prefix_rel = if !stem.is_empty() {
                    format!("from .{stem} import ")
                } else {
                    String::new()
                };
                let imported = t
                    .strip_prefix(&prefix_full)
                    .or_else(|| if prefix_rel.is_empty() { None } else { t.strip_prefix(&prefix_rel) });
                if let Some(rest) = imported {
                    let rest_t = rest.trim();
                    if let Some(after_open) = rest_t.strip_prefix('(') {
                        if let Some((inside, _)) = after_open.split_once(')') {
                            for item in inside.split(',') {
                                push_sym(item);
                            }
                        } else {
                            for item in after_open.split(',') {
                                push_sym(item);
                            }
                            in_paren_import = true;
                        }
                    } else {
                        for item in rest_t.split(',') {
                            push_sym(item);
                        }
                    }
                    continue;
                }
            }
            if !crate_mod.is_empty() && t.starts_with("use ") {
                if let Some(pos) = t.find(&format!("{crate_mod}::")) {
                    let after = &t[pos + crate_mod.len() + 2..];
                    if let Some(inside) = after.strip_prefix('{').and_then(|s| s.split('}').next()) {
                        for item in inside.split(',') {
                            push_sym(item);
                        }
                    } else if let Some(single) = after.split(';').next() {
                        push_sym(single);
                    }
                }
            }
        }
        symbols
    }

    /// Stage-1/2 Plan-Completeness-Guard: checks that every planned module has non-empty slots,
    /// matches `skeleton_code`, and covers all callable symbols imported by `external_check_cmd`.
    fn validate_plan_completeness(
        work_root: &Path,
        plan: &LtpV2TaskPlan,
        cfg: &LtpV2Config,
    ) -> Vec<String> {
        let mut issues = Vec::new();
        let test_files = Self::collect_external_test_files(
            work_root,
            cfg.external_check_cmd.as_deref(),
            3,
        );
        for m in &plan.modules {
            if m.skeleton.slots.is_empty() {
                issues.push(format!(
                    "module '{}' has 0 function/method slots",
                    m.node.path
                ));
                continue;
            }
            for s in &m.skeleton.slots {
                let fn_name = s.func_name.trim();
                if fn_name.is_empty() || !m.skeleton.skeleton_code.contains(fn_name) {
                    issues.push(format!(
                        "slot '{}' (`{}`) is missing from skeleton_code of '{}'",
                        s.slot_id, fn_name, m.node.path
                    ));
                }
            }
            for (_, test_src, _) in &test_files {
                for sym in Self::extract_required_test_symbols(test_src, &m.node.path) {
                    let in_slots = m.skeleton.slots.iter().any(|s| {
                        s.func_name.trim() == sym || s.class_name.as_deref().map(str::trim) == Some(sym.as_str())
                    });
                    let in_class_decl = m.skeleton.skeleton_code.contains(&format!("class {sym}"))
                        || m.skeleton.skeleton_code.contains(&format!("struct {sym}"))
                        || m.skeleton.skeleton_code.contains(&format!("enum {sym}"));
                    if !in_slots && !in_class_decl {
                        issues.push(format!(
                            "external test imports required symbol `{sym}` from '{}', but it is missing from planned skeleton/slots",
                            m.node.path
                        ));
                    }
                }
            }
        }
        issues
    }

    /// Extracts matching external unit tests for `func_name` directly from the workspace test files
    /// referenced by `external_check_cmd` (0 cloud tokens), including indented `unittest.TestCase` methods.
    fn extract_external_slot_tests(
        work_root: &Path,
        external_check_cmd: Option<&str>,
        func_name: &str,
        max_chars: usize,
    ) -> String {
        let func = func_name.trim();
        if func.is_empty() || max_chars == 0 {
            return String::new();
        }
        let test_files = Self::collect_external_test_files(work_root, external_check_cmd, 3);
        if test_files.is_empty() {
            return String::new();
        }
        let call_pat = format!("{func}(");
        let mut matched_blocks: Vec<String> = Vec::new();

        for (_, text, is_py) in test_files {
            let lines: Vec<&str> = text.lines().collect();
            if is_py {
                let mut i = 0usize;
                while i < lines.len() {
                    let line = lines[i];
                    let t = line.trim_start();
                    let ind = line.len().saturating_sub(t.len());
                    if t.starts_with("def test_") || t.starts_with("async def test_") {
                        let mut end = i + 1;
                        while end < lines.len() {
                            let nxt = lines[end];
                            let nt = nxt.trim_start();
                            let n_ind = nxt.len().saturating_sub(nt.len());
                            if !nt.is_empty()
                                && (n_ind < ind
                                    || (n_ind == ind
                                        && (nt.starts_with("def ")
                                            || nt.starts_with("async def ")
                                            || nt.starts_with("class ")
                                            || nt.starts_with('@'))))
                            {
                                break;
                            }
                            end += 1;
                        }
                        let raw_block = lines[i..end]
                            .iter()
                            .map(|l| {
                                if l.as_bytes().get(..ind).is_some_and(|b| b.iter().all(|&c| c == b' ')) {
                                    &l[ind..]
                                } else {
                                    l.trim_end()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                            .trim_end()
                            .to_string();
                        if t.contains(func) || raw_block.contains(&call_pat) {
                            matched_blocks.push(raw_block);
                        }
                        i = end;
                        continue;
                    }
                    i += 1;
                }
            } else {
                let mut i = 0usize;
                while i < lines.len() {
                    let t = lines[i].trim_start();
                    let is_test_start = t.starts_with("fn test")
                        || t.starts_with("async fn test")
                        || t.starts_with("test(")
                        || t.starts_with("it(")
                        || t.starts_with("void test");
                    if is_test_start {
                        let mut depth: i32 = 0;
                        let mut saw_open = false;
                        let mut end = i;
                        while end < lines.len() {
                            for ch in lines[end].chars() {
                                if ch == '{' {
                                    depth += 1;
                                    saw_open = true;
                                } else if ch == '}' {
                                    depth -= 1;
                                }
                            }
                            end += 1;
                            if saw_open && depth <= 0 {
                                break;
                            }
                        }
                        let block = lines[i..end].join("\n").trim_end().to_string();
                        if t.contains(func) || block.contains(&call_pat) {
                            matched_blocks.push(block);
                        }
                        i = end;
                        continue;
                    }
                    i += 1;
                }
            }
        }

        let joined = matched_blocks.join("\n\n");
        if joined.chars().count() <= max_chars {
            joined
        } else {
            joined.chars().take(max_chars).collect()
        }
    }

    /// Extracts bounded workspace-relative file previews explicitly named in `task`/`prompt`
    /// while rejecting absolute paths and `..` traversal.
    fn extract_prompt_referenced_files(
        work_root: &Path,
        raw_task: &Value,
        skip_path: Option<&str>,
        max_files: usize,
        max_chars: usize,
    ) -> serde_json::Map<String, Value> {
        let mut refs = serde_json::Map::new();
        let prompt_text = raw_task["task"]
            .as_str()
            .or_else(|| raw_task["prompt"].as_str())
            .unwrap_or("");
        let Ok(settled_root) = work_root.canonicalize() else {
            return refs;
        };
        for tok in prompt_text.split_whitespace() {
            if refs.len() >= max_files {
                break;
            }
            let clean = tok.trim_matches(|c: char| {
                matches!(c, '"' | '\'' | ',' | ';' | ':' | '(' | ')' | '[' | ']' | '`')
            });
            if clean.is_empty() || !clean.contains('.') || refs.contains_key(clean) {
                continue;
            }
            if skip_path == Some(clean) {
                continue;
            }
            if let Some(content) = Self::read_settled_workspace_file(work_root, &settled_root, Path::new(clean)) {
                let preview = Self::compact_source_preview(&content, max_chars);
                refs.insert(clean.to_string(), json!(preview));
            }
        }
        refs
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
        let settled_root = work_root.canonicalize().ok();
        let existing_files = crate::files::workspace_files(&work_root.to_string_lossy(), 35);
        let mut enriched_task = raw_task.clone();
        if let Some(obj) = enriched_task.as_object_mut() {
            if !existing_files.is_empty() {
                obj.insert("existing_files".to_string(), json!(existing_files));
            }
            obj.insert("overwrite_existing_files".to_string(), json!(cfg.overwrite_existing_files));
            let mut ext_test_path = None::<String>;
            if let Some(cmd) = cfg.external_check_cmd.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                obj.insert("external_check_cmd".to_string(), json!(cmd));
                // Include up to one compact referenced test file from the check command so skeletons match its contract.
                if let Some(ref s_root) = settled_root {
                    for tok in cmd.split_whitespace() {
                        let clean = tok.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
                        if !clean.is_empty() {
                            if let Some(content) = Self::read_settled_workspace_file(work_root, s_root, Path::new(clean)) {
                                let preview = Self::smart_test_preview(&content, 7000);
                                ext_test_path = Some(clean.to_string());
                                obj.insert(
                                    "external_test_file".to_string(),
                                    json!({ "path": clean, "content": preview }),
                                );
                                break;
                            }
                        }
                    }
                }
            }
            let referenced = Self::extract_prompt_referenced_files(
                work_root,
                &raw_task,
                ext_test_path.as_deref(),
                3,
                2200,
            );
            if !referenced.is_empty() {
                obj.insert("referenced_files".to_string(), Value::Object(referenced));
            }
            if cfg.overwrite_existing_files && !existing_files.is_empty() {
                let mut existing_sources = serde_json::Map::new();
                if let Some(ref s_root) = settled_root {
                    for rel in &existing_files {
                        if existing_sources.len() >= 3 {
                            break;
                        }
                        if ext_test_path.as_deref() == Some(rel.as_str()) {
                            continue;
                        }
                        if let Some(content) = Self::read_settled_workspace_file(work_root, s_root, Path::new(rel)) {
                            let preview = Self::compact_source_preview(&content, 2800);
                            existing_sources.insert(rel.clone(), json!(preview));
                        }
                    }
                }
                if !existing_sources.is_empty() {
                    obj.insert("existing_sources".to_string(), Value::Object(existing_sources));
                }
            }
        }
        let shielded = self.shield.sanitize_for_cloud(&enriched_task);
        let _shield_guard = ShieldEvictGuard::new(&self.shield, shielded.redaction_id.clone());
        let prompt_str = serde_json::to_string(&shielded.value).unwrap_or_default();
        let system = "You are the LTP v2 Orchestrator. Pick the real target language from the prompt/existing_files and return ONLY a single valid JSON object (no markdown prose) matching: \
{\"task\":\"short summary\",\"modules\":[{\"node\":{\"id\":\"...\",\"path\":\"...\",\"depends_on\":[],\"summary\":\"...\",\"language\":\"python|rust|typescript|javascript|java|go\"},\
\"skeleton\":{\"file_path\":\"...\",\"header_imports\":\"...\",\"skeleton_code\":\"...\",\"rules\":\"...\",\"slots\":[{\"slot_id\":\"...\",\"file_path\":\"...\",\"class_name\":null,\"func_name\":\"...\",\"signature\":\"...\",\"indent\":\"\",\"description\":\"...\",\"unit_test_code\":\"...\"}],\"module_integration_test\":\"...\"}}]}. \
Generate every NEW target module requested in the prompt inside \"modules\" with complete skeleton and function slots; NEVER return an empty \"modules\": [] array when the requested target file is not yet in `existing_files`. Do NOT invent new modules for files already listed in `existing_files` unless `overwrite_existing_files` is true. Preserve exact function names, return dict keys, rounding rules, parameter types and function signatures from `existing_sources`, `referenced_files` and `external_test_file`. Every Python slot.signature MUST start with 'def ' or 'async def ' matching skeleton_code. In skeleton.rules copy, word for word, every sentence of the task that binds this module (formats, error types and messages, exit codes, edge cases, ordering, rounding); the workers see only these rules and the slot description. Keep slot descriptions concise (<= 25 words) and unit_test_code to 1-2 short asserts. Do NOT write function implementations inside skeleton_code (use minimal stubs like `pass`, `todo!()`, `throw new Error('todo')`, or `throw new UnsupportedOperationException()`). Keep unit_test_code and module_integration_test short standalone top-level assert statements (NEVER use `self.assert*` and NEVER write shell commands like `python3 -m unittest` in module_integration_test).";

        let mut resp = backend.complete(&CompletionRequest {
            role: TriangleRole::Orchestrator,
            system: system.to_string(),
            messages: vec![ChatMessage::user(prompt_str.clone())],
            assistant_prefill: None,
            stop: Vec::new(),
            max_tokens: 8192,
            temperature: 0.1,
            latent_plug_id: None,
        })?;
        let mut total_plan_in = resp.in_tokens;
        let mut total_plan_out = resp.out_tokens;
        let mut total_plan_ms = resp.latency_ms;

        let mut parsed_plan = match parse_json_or_raw(&resp.text)
            .and_then(|v| serde_json::from_value::<LtpV2TaskPlan>(v).ok())
            .filter(|p| !p.modules.is_empty())
        {
            Some(p) => p,
            None => {
                // One targeted JSON/non-empty-DAG repair retry before failing back to interactive chat.
                let fix_prompt = format!(
                    "Your previous LTP v2 DAG plan output was invalid JSON, incomplete, or had an empty \"modules\": [] array (finish={}). Output ONLY the complete repaired JSON object with at least one module entry in \"modules\" (non-empty skeleton and slots) for the requested module(s):\n\nPrevious tail:\n{}\n\nTask:\n{}",
                    resp.finish_reason,
                    resp.text.chars().rev().take(500).collect::<Vec<_>>().into_iter().rev().collect::<String>(),
                    prompt_str
                );
                resp = backend.complete(&CompletionRequest {
                    role: TriangleRole::Orchestrator,
                    system: system.to_string(),
                    messages: vec![ChatMessage::user(fix_prompt)],
                    assistant_prefill: None,
                    stop: Vec::new(),
                    max_tokens: 8192,
                    temperature: 0.05,
                    latent_plug_id: None,
                })?;
                total_plan_in += resp.in_tokens;
                total_plan_out += resp.out_tokens;
                total_plan_ms += resp.latency_ms;
                let repaired_json = parse_json_or_raw(&resp.text).ok_or_else(|| {
                    let tail: String = resp.text.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
                    format!("orchestrator returned invalid LTP v2 DAG plan JSON (finish={}, len={}): tail={tail}", resp.finish_reason, resp.text.len())
                })?;
                let repaired_plan = serde_json::from_value::<LtpV2TaskPlan>(repaired_json)
                    .map_err(|e| format!("parse LTP v2 TaskPlan: {e}"))?;
                if repaired_plan.modules.is_empty() {
                    return Err("LTP v2 Orchestrator returned empty modules list (0 DAG nodes planned).".into());
                }
                repaired_plan
            }
        };
        Self::normalize_plan_dependencies(work_root, &mut parsed_plan);

        let completeness_issues = Self::validate_plan_completeness(work_root, &parsed_plan, cfg);
        if !completeness_issues.is_empty() {
            let current_json = serde_json::to_string(&parsed_plan).unwrap_or_default();
            let guard_prompt = format!(
                "PLAN COMPLETENESS GUARD FAILED before execution. Fix ALL missing slots/functions in your LTP v2 JSON plan and return ONLY the complete updated JSON object:\nIssues:\n- {}\n\nCurrent Plan JSON:\n{}",
                completeness_issues.join("\n- "),
                current_json
            );
            if let Ok(guard_resp) = backend.complete(&CompletionRequest {
                role: TriangleRole::Orchestrator,
                system: system.to_string(),
                messages: vec![ChatMessage::user(guard_prompt)],
                assistant_prefill: None,
                stop: Vec::new(),
                max_tokens: 8192,
                temperature: 0.05,
                latent_plug_id: None,
            }) {
                total_plan_in += guard_resp.in_tokens;
                total_plan_out += guard_resp.out_tokens;
                total_plan_ms += guard_resp.latency_ms;
                if let Some(fixed_plan) = parse_json_or_raw(&guard_resp.text)
                    .and_then(|v| serde_json::from_value::<LtpV2TaskPlan>(v).ok())
                    .filter(|p| !p.modules.is_empty())
                {
                    let mut fixed_plan = fixed_plan;
                    Self::normalize_plan_dependencies(work_root, &mut fixed_plan);
                    let remaining = Self::validate_plan_completeness(work_root, &fixed_plan, cfg);
                    if remaining.len() <= completeness_issues.len() {
                        parsed_plan = fixed_plan;
                    }
                }
            }
        }

        // Pre-flight check existing-file collisions BEFORE creating/touching any file on disk.
        if !cfg.overwrite_existing_files {
            for m in &parsed_plan.modules {
                let existing = work_root.join(&m.node.path);
                if existing.is_file()
                    && std::fs::metadata(&existing).map(|meta| meta.len() > 0).unwrap_or(false)
                {
                    return Err(format!(
                        "EXISTING_FILE_GUARD: '{}' exists and is non-empty; call telemach_code + edit for surgical changes to existing files (or pass overwrite_existing: true only for full rewrites).",
                        m.node.path
                    ));
                }
            }
        }

        self.run_v2_inner(
            backend,
            work_root,
            task_id,
            &parsed_plan,
            cfg,
            Some(&shielded.redaction_id),
            total_plan_in + total_plan_out,
            Some((total_plan_in, total_plan_out, total_plan_ms)),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_verified_feedback(
        &self,
        task_id: &str,
        slot: &SlotSpec,
        language: &str,
        prompt: &str,
        failed_code: Option<&str>,
        traceback: Option<&str>,
        verified_code: &str,
        resolved_by: &str,
        contract_hash: Option<&str>,
    ) -> Option<crate::triangle::protocol::ContextRef> {
        let rec = json!({
            "schema": "ltp.feedback.v1",
            "task_id": task_id,
            "slot_id": slot.slot_id,
            "file_path": slot.file_path,
            "language": language,
            "signature": slot.signature,
            "prompt": prompt,
            "failed_code": failed_code,
            "traceback": traceback,
            "verified_code": verified_code,
            "resolved_by": resolved_by,
            "contract_hash": contract_hash,
            "verified": true,
        });
        let bytes = serde_json::to_vec(&rec).ok()?;
        self.store.put("verified_feedback", &slot.slot_id, &bytes).ok()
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
        if plan.modules.is_empty() {
            return Err("LTP v2 plan contains 0 modules; refusing empty build.".into());
        }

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
        // The plan call is the one cloud call whose output is known apart: `plan_frame_stats` is (in, out, latency).
        let mut cloud_out_tokens = plan_frame_stats.map(|(_, pout, _)| pout.min(plan_cloud_tokens)).unwrap_or(0);
        let mut orchestrator_tokens = plan_cloud_tokens;
        let mut local_tokens_used = 0u64;
        let mut telemach_tokens = 0u64;
        // A v2 run makes no Nostos call: the frames to "nostos" are labels of the protocol. The count stays 0 on purpose.
        let nostos_tokens = 0u64;
        let mut cloud_worker_tokens = 0u64;

        let mut local_slots_passed = 0usize;
        let mut micro_repaired_slots = 0usize;
        let mut escalated_slots = 0usize;
        let mut continuations_used = 0usize;
        let mut sisyphus_interventions = 0usize;
        let mut cascade_escalations = 0usize;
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
            latent_plug_id: None,
        };
        let escalation_role = TriangleRole::CloudWorker;

        let mut all_succeeded = true;
        let mut module_results: Vec<Value> = Vec::new();
        let total_nodes = ordered_nodes.len();
        let max_par = crate::workflows::default_max_parallel().max(1);
        let cp_ranks = dag.critical_path_ranks_with(|n| {
            by_id
                .get(n.id.as_str())
                .map(|m| m.skeleton.slots.len().max(1) as u64)
                .unwrap_or(1)
        })?;

        struct PendingFrame {
            kind: MsgKind,
            from: String,
            to: String,
            payload: Value,
            tele: FrameTelemetry,
        }

        struct NodeOutcome<'a> {
            node: &'a DagNode,
            node_patcher: TransactionalAstPatcher,
            frames: Vec<PendingFrame>,
            gate_res: crate::triangle::gate::ModuleGateResult,
            slot_errors: Vec<String>,
            dep_hash: Option<String>,
            telemach_tokens: u64,
            cloud_worker_tokens: u64,
            orchestrator_tokens: u64,
            local_tokens_used: u64,
            cloud_tokens_used: u64,
            cloud_out_tokens: u64,
            local_slots_passed: usize,
            micro_repaired_slots: usize,
            escalated_slots: usize,
            continuations_used: usize,
            sisyphus_interventions: usize,
            cascade_escalations: usize,
            effective_skeleton: ModuleSkeleton,
        }

        let node_by_id: std::collections::HashMap<&str, &DagNode> =
            ordered_nodes.iter().map(|&n| (n.id.as_str(), n)).collect();
        let mut remaining_deps: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::with_capacity(total_nodes);
        let mut dependents: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::with_capacity(total_nodes);
        let mut ready: std::collections::BinaryHeap<(u64, std::cmp::Reverse<&str>)> =
            std::collections::BinaryHeap::new();
        for &node in &ordered_nodes {
            let mut uniq = std::collections::HashSet::new();
            for dep in &node.depends_on {
                let d = dep.trim();
                if uniq.insert(d) {
                    dependents.entry(d).or_default().push(node.id.as_str());
                }
            }
            let deg = uniq.len();
            remaining_deps.insert(node.id.as_str(), deg);
            if deg == 0 {
                let rank = cp_ranks.get(node.id.as_str()).copied().unwrap_or(1);
                ready.push((rank, std::cmp::Reverse(node.id.as_str())));
            }
        }

        let mut completed_so_far = 0usize;
        let mut deferred_last: Option<(usize, ModuleSkeleton)> = None;
        let run_deferred_external = total_nodes > 1 && cfg.external_check_cmd.is_some();

        std::thread::scope(|scope| -> Result<(), String> {
            let (tx, rx) = std::sync::mpsc::channel::<Result<NodeOutcome<'_>, String>>();
            let mut in_flight = 0usize;
            let mut active_locks: std::collections::HashMap<
                String,
                crate::triangle::dag::FileOwnershipGuard<'_>,
            > = std::collections::HashMap::new();

            while (all_succeeded && !ready.is_empty()) || in_flight > 0 {
                let mut to_dispatch: Vec<&DagNode> = Vec::new();
                while all_succeeded && in_flight + to_dispatch.len() < max_par {
                    let Some((_, std::cmp::Reverse(node_id))) = ready.pop() else {
                        break;
                    };
                    let node = node_by_id[node_id];
                    let guard = locks.acquire(&node.path)?;
                    if !cfg.overwrite_existing_files {
                        let existing = work_root.join(&node.path);
                        if existing.is_file()
                            && std::fs::metadata(&existing).map(|m| m.len() > 0).unwrap_or(false)
                        {
                            return Err(format!(
                                "EXISTING_FILE_GUARD: '{}' exists and is non-empty; call telemach_code + edit for surgical changes to existing files (or pass overwrite_existing: true only for full rewrites).",
                                node.path
                            ));
                        }
                    }
                    active_locks.insert(node.id.clone(), guard);
                    to_dispatch.push(node);
                }

                for node in to_dispatch {
                    let mod_plan = by_id[node.id.as_str()];
                    let slot_cfg_ref = &slot_cfg;
                    let dag_ctx = contracts.build_1hop_subgraph(node, cfg.one_hop_token_cap);
                    let dep_hash = contracts.compose_upstream_hash(&node.depends_on);
                    let node_external_check = if !run_deferred_external {
                        cfg.external_check_cmd.as_deref()
                    } else {
                        None
                    };
                    let tx_worker = tx.clone();
                    let origin = crate::ask::thread_origin();
                    scope.spawn(move || {
                        crate::ask::adopt_origin(origin);
                        let res = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                            || -> Result<NodeOutcome<'_>, String> {
                                let mut node_patcher = TransactionalAstPatcher::default();
                            let merged_skeleton = ensure_header_imports_in_skeleton(
                                &mod_plan.skeleton.header_imports,
                                &mod_plan.skeleton.skeleton_code,
                            );
                            node_patcher.init_file(work_root, &node.path, &merged_skeleton)?;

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
                                if let Some(real_sig) =
                                    crate::triangle::ast_patch::detect_slot_signature(&merged_skeleton, slot)
                                {
                                    let trimmed = slot.signature.trim();
                                    let is_py = slot.file_path.trim().ends_with(".py");
                                    let needs_repair = trimmed.is_empty()
                                        || if is_py {
                                            !trimmed.starts_with("def ") && !trimmed.starts_with("async def ")
                                        } else {
                                            !["fn ", "pub ", "async ", "unsafe ", "function ", "export ", "func ", "public ", "private ", "protected ", "static "]
                                                .iter()
                                                .any(|p| trimmed.starts_with(p))
                                        };
                                    if needs_repair {
                                        slot.signature = real_sig;
                                    }
                                }
                                if slot.external_test_context.trim().is_empty() {
                                    let ext_ctx = Self::extract_external_slot_tests(
                                        work_root,
                                        cfg.external_check_cmd.as_deref(),
                                        &slot.func_name,
                                        1100,
                                    );
                                    if !ext_ctx.is_empty() {
                                        slot.external_test_context = ext_ctx;
                                    }
                                }
                            }

                            let imported_ctx = Self::extract_imported_workspace_context(
                                work_root,
                                &effective_skeleton.header_imports,
                                &node.path,
                                900,
                            );
                            let one_hop_raw = match (dag_ctx.trim().is_empty(), imported_ctx.trim().is_empty()) {
                                (true, true) => String::new(),
                                (false, true) => dag_ctx,
                                (true, false) => imported_ctx,
                                (false, false) => format!("{dag_ctx}\n\n{imported_ctx}"),
                            };
                            let one_hop_ctx = Self::compact_source_preview(&one_hop_raw, 4800);

                            let mut frames: Vec<PendingFrame> = Vec::new();
                            let mut node_slot_cfg = slot_cfg_ref.clone();
                            let handoff = match encode_context_projection_plug(&one_hop_ctx, 4, 64, 32, true) {
                                Ok(plug_payload) => perform_latent_plug_handoff(
                                    backend,
                                    TriangleRole::Utis,
                                    TriangleRole::Telemach,
                                    &plug_payload,
                                    false,
                                ),
                                Err(e) => crate::triangle::backend::LatentPlugHandoff {
                                    mode: DualModeHandoff::HybridLtpV2PreWarm,
                                    plug_id: None,
                                    fallback_reason: Some(format!("lplg_proj_error: {e}")),
                                },
                            };
                            match handoff.mode {
                                DualModeHandoff::WhiteBoxLatentPlug if handoff.plug_id.is_some() => {
                                    node_slot_cfg.latent_plug_id = handoff.plug_id.clone();
                                    frames.push(PendingFrame {
                                        kind: MsgKind::LatentPlug,
                                        from: "utis".into(),
                                        to: "telemach".into(),
                                        payload: json!({
                                            "node": node.id,
                                            "mode": "WhiteBoxLatentPlug",
                                            "plug_id": handoff.plug_id,
                                        }),
                                        tele: FrameTelemetry {
                                            role: "utis".into(),
                                            slot_id: None,
                                            in_tokens: 0,
                                            out_tokens: 0,
                                            escalated: false,
                                            latency_ms: 0,
                                            contract_hash: dep_hash.clone(),
                                        },
                                    });
                                }
                                _ => {
                                    frames.push(PendingFrame {
                                        kind: MsgKind::ContextDelta,
                                        from: "utis".into(),
                                        to: "telemach".into(),
                                        payload: json!({
                                            "node": node.id,
                                            "mode": "HybridLtpV2PreWarm",
                                            "fallback_reason": handoff.fallback_reason,
                                        }),
                                        tele: FrameTelemetry {
                                            role: "utis".into(),
                                            slot_id: None,
                                            in_tokens: 0,
                                            out_tokens: 0,
                                            escalated: false,
                                            latency_ms: 0,
                                            contract_hash: dep_hash.clone(),
                                        },
                                    });
                                }
                            }

                            let mut w_telemach_tokens = 0u64;
                            let mut w_cloud_worker_tokens = 0u64;
                            let mut w_orchestrator_tokens = 0u64;
                            let mut w_local_tokens_used = 0u64;
                            let mut w_cloud_tokens_used = 0u64;
                            let mut w_cloud_out_tokens = 0u64;
                            let mut w_local_slots_passed = 0usize;
                            let mut w_micro_repaired_slots = 0usize;
                            let mut w_escalated_slots = 0usize;
                            let mut w_continuations_used = 0usize;
                            let mut w_sisyphus_interventions = 0usize;
                            let mut w_cascade_escalations = 0usize;
                            let mut sisyphus = SisyphusMonitor::default();

                            let mut slot_errors: Vec<String> = Vec::new();
                            let mut escalated_in_slot_loop: std::collections::HashSet<String> = std::collections::HashSet::new();
                            for slot in &effective_skeleton.slots {
                                let local_res = execute_slot_with_micro_repair_checked_with_mode(
                                    backend,
                                    &mut node_patcher,
                                    work_root,
                                    &effective_skeleton,
                                    slot,
                                    &one_hop_ctx,
                                    cfg.max_local_retries,
                                    &node_slot_cfg,
                                    cfg.micro_repair_temperature,
                                    node_external_check,
                                    cfg.execution_mode,
                                )?;

                                for att in &local_res.attempts {
                                    let (_, s_act) = sisyphus.record(StepRecord::new(
                                        "edit",
                                        &json!({"path": node.path, "slot": slot.slot_id}),
                                        att.error.is_none(),
                                        att.error.as_deref(),
                                    ));
                                    if !matches!(s_act, StrategyAction::Continue) {
                                        w_sisyphus_interventions += 1;
                                    }
                                }

                                let repair_feedback_ref = if local_res.passed_locally && local_res.micro_repaired {
                                    let first_fail = local_res.attempts.first();
                                    let passed_att = local_res.attempts.last();
                                    if let (Some(fail), Some(pass)) = (first_fail, passed_att) {
                                        self.persist_verified_feedback(
                                            task_id,
                                            slot,
                                            &node.language,
                                            &pass.prompt,
                                            Some(&fail.code),
                                            fail.error.as_deref(),
                                            &pass.code,
                                            "telemach_micro_repair",
                                            dep_hash.as_deref(),
                                        )
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };

                                for (att_idx, att) in local_res.attempts.iter().enumerate() {
                                    let tot = att.in_tokens + att.out_tokens;
                                    w_telemach_tokens += tot;
                                    if backend.role_is_local(att.role) {
                                        w_local_tokens_used += tot;
                                    } else {
                                        w_cloud_tokens_used += tot;
                                        w_cloud_out_tokens += att.out_tokens;
                                    }
                                    w_continuations_used += usize::from(att.continuations_used);
                                    let mut frame_payload = json!({ "slot": slot.slot_id, "file": node.path });
                                    if att_idx + 1 == local_res.attempts.len() {
                                        if let Some(cref) = &repair_feedback_ref {
                                            frame_payload["feedback_ref"] = json!(cref);
                                        }
                                    }
                                    frames.push(PendingFrame {
                                        kind: MsgKind::DiffProposal,
                                        from: "telemach".into(),
                                        to: "nostos".into(),
                                        payload: frame_payload,
                                        tele: FrameTelemetry {
                                            role: "telemach".into(),
                                            slot_id: Some(slot.slot_id.clone()),
                                            in_tokens: att.in_tokens,
                                            out_tokens: att.out_tokens,
                                            escalated: false,
                                            latency_ms: att.latency_ms,
                                            contract_hash: dep_hash.clone(),
                                        },
                                    });
                                }

                                if let Some(latest) = node_patcher.last_valid_snapshot(work_root, &node.path) {
                                    effective_skeleton.skeleton_code = latest.to_string();
                                }

                                let last_cont = local_res.attempts.last().map(|a| a.continuations_used).unwrap_or(0);
                                let gate_logits = if !local_res.passed_locally {
                                    [0.5_f32, 0.5_f32]
                                } else if last_cont >= 2 {
                                    [1.4_f32, 0.4_f32]
                                } else if local_res.micro_repaired || last_cont > 0 {
                                    [2.6_f32, 0.0_f32]
                                } else {
                                    [3.2_f32, 0.0_f32]
                                };
                                let conformal_escalate = matches!(
                                    self.cascade_gate.decide(&gate_logits),
                                    CascadeDecision::Escalate { .. }
                                );
                                if conformal_escalate {
                                    w_cascade_escalations += 1;
                                }

                                if local_res.passed_locally && !conformal_escalate {
                                    w_local_slots_passed += 1;
                                    if local_res.micro_repaired {
                                        w_micro_repaired_slots += 1;
                                    }
                                } else {
                                    let raw_err = local_res
                                        .last_error
                                        .unwrap_or_else(|| if conformal_escalate {
                                            "ConformalGate abstained on local slot confidence".into()
                                        } else {
                                            "slot test failed after max_local_retries".into()
                                        });
                                    slot_errors.push(format!("{}: {}", slot.slot_id, raw_err));
                                    let shielded_err = self.shield.sanitize_for_cloud(&json!({ "error": raw_err }));
                                    let esc_err_text = shielded_err.value["error"].as_str().unwrap_or("slot failed").to_string();
                                    self.shield.evict(&shielded_err.redaction_id);

                                    let esc = escalate_single_slot_with_context(
                                        backend,
                                        &mut node_patcher,
                                        work_root,
                                        &effective_skeleton,
                                        slot,
                                        &one_hop_ctx,
                                        &esc_err_text,
                                        local_res.last_code.as_deref(),
                                        escalation_role,
                                        &node_slot_cfg,
                                        node_external_check,
                                    )?;
                                    escalated_in_slot_loop.insert(slot.slot_id.clone());
                                    if !esc.test_passed {
                                        slot_errors.push(format!("{} (escalated): {}", slot.slot_id, esc.output));
                                    }
                                    let esc_tok = esc.in_tokens + esc.out_tokens;
                                    if esc.role_used == TriangleRole::CloudWorker {
                                        w_cloud_worker_tokens += esc_tok;
                                    } else {
                                        w_orchestrator_tokens += esc_tok;
                                    }
                                    if !backend.role_is_local(esc.role_used) {
                                        w_cloud_tokens_used += esc_tok;
                                        w_cloud_out_tokens += esc.out_tokens;
                                    } else {
                                        w_local_tokens_used += esc_tok;
                                    }
                                    w_escalated_slots += 1;
                                    w_continuations_used += usize::from(esc.continuations_used);
                                    if let Some(latest) = node_patcher.last_valid_snapshot(work_root, &node.path) {
                                        effective_skeleton.skeleton_code = latest.to_string();
                                    }
                                    let esc_feedback_ref = if esc.test_passed {
                                        if let Some(fixed) = esc.fixed_code.as_deref() {
                                            self.persist_verified_feedback(
                                                task_id,
                                                slot,
                                                &node.language,
                                                &esc.prompt,
                                                local_res.last_code.as_deref(),
                                                Some(&raw_err),
                                                fixed,
                                                esc.role_used.as_str(),
                                                dep_hash.as_deref(),
                                            )
                                        } else {
                                            None
                                        }
                                    } else {
                                        None
                                    };
                                    let mut esc_payload = json!({ "slot": slot.slot_id, "passed": esc.test_passed, "scope": "single-slot" });
                                    if let Some(cref) = esc_feedback_ref {
                                        esc_payload["feedback_ref"] = json!(cref);
                                    }
                                    frames.push(PendingFrame {
                                        kind: MsgKind::Escalation,
                                        from: esc.role_used.as_str().to_string(),
                                        to: "nostos".into(),
                                        payload: esc_payload,
                                        tele: FrameTelemetry {
                                            role: esc.role_used.as_str().to_string(),
                                            slot_id: Some(slot.slot_id.clone()),
                                            in_tokens: esc.in_tokens,
                                            out_tokens: esc.out_tokens,
                                            escalated: true,
                                            latency_ms: esc.latency_ms,
                                            contract_hash: dep_hash.clone(),
                                        },
                                    });
                                }
                            }

                            let mut gate_res = run_module_gate_with_check(
                                work_root,
                                &effective_skeleton,
                                node_external_check,
                            );
                            let mut escalated_on_module_gate: std::collections::HashSet<String> =
                                std::collections::HashSet::new();
                            let max_gate_rounds = if node_external_check.is_some() {
                                effective_skeleton.slots.len().clamp(1, 3)
                            } else {
                                2
                            };
                            for _gate_round in 0..max_gate_rounds {
                                if gate_res.passed || effective_skeleton.slots.is_empty() {
                                    break;
                                }
                                let (_, gate_s_act) = sisyphus.record(StepRecord::new(
                                    "run",
                                    &json!({"command": node.path}),
                                    false,
                                    Some(&gate_res.output),
                                ));
                                match gate_s_act {
                                    StrategyAction::Continue => {}
                                    StrategyAction::InjectOrthogonalHint { .. } => {
                                        w_sisyphus_interventions += 1;
                                    }
                                    StrategyAction::Escalate { .. } => {
                                        w_sisyphus_interventions += 1;
                                        break;
                                    }
                                }
                                let cur_src = std::fs::read_to_string(work_root.join(&node.path)).unwrap_or_default();
                                let mut traced = trace_attribute_mutator_slots(&cur_src, &gate_res.output, &effective_skeleton.slots);
                                for s in &effective_skeleton.slots {
                                    if (gate_res.output.contains(&format!("in {}", s.func_name))
                                        || gate_res.output.contains(&s.func_name))
                                        && !traced.contains(&s.slot_id)
                                    {
                                        traced.push(s.slot_id.clone());
                                    }
                                }
                                if traced.is_empty() {
                                    if let Some(last) = effective_skeleton.slots.last() {
                                        traced.push(last.slot_id.clone());
                                    }
                                }
                                let next_target = traced.into_iter().find(|id| {
                                    !escalated_on_module_gate.contains(id)
                                        && !(cfg.external_check_cmd.is_none() && escalated_in_slot_loop.contains(id))
                                });
                                let Some(guilty_id) = next_target else {
                                    break;
                                };
                                let Some(guilty_slot) = effective_skeleton.slots.iter().find(|s| s.slot_id == guilty_id) else {
                                    break;
                                };
                                escalated_on_module_gate.insert(guilty_id.clone());
                                let shielded_tb = self.shield.sanitize_for_cloud(&json!({ "traceback": gate_res.output }));
                                let tb_text = shielded_tb.value["traceback"].as_str().unwrap_or("module gate failed").to_string();
                                self.shield.evict(&shielded_tb.redaction_id);

                                let gate_esc_role = if escalated_in_slot_loop.contains(&guilty_id) {
                                    TriangleRole::Orchestrator
                                } else {
                                    escalation_role
                                };

                                let esc = escalate_single_slot_with_check(
                                    backend,
                                    &mut node_patcher,
                                    work_root,
                                    &effective_skeleton,
                                    guilty_slot,
                                    &one_hop_ctx,
                                    &format!("Cross-method/module gate target `{}`.\n{tb_text}", guilty_slot.slot_id),
                                    gate_esc_role,
                                    &node_slot_cfg,
                                    node_external_check,
                                )?;
                                if let Some(latest) = node_patcher.last_valid_snapshot(work_root, &node.path) {
                                    effective_skeleton.skeleton_code = latest.to_string();
                                }
                                let esc_tok = esc.in_tokens + esc.out_tokens;
                                if esc.role_used == TriangleRole::CloudWorker {
                                    w_cloud_worker_tokens += esc_tok;
                                } else {
                                    w_orchestrator_tokens += esc_tok;
                                }
                                if !backend.role_is_local(esc.role_used) {
                                    w_cloud_tokens_used += esc_tok;
                                    w_cloud_out_tokens += esc.out_tokens;
                                } else {
                                    w_local_tokens_used += esc_tok;
                                }
                                w_escalated_slots += 1;
                                w_continuations_used += usize::from(esc.continuations_used);
                                let healer_feedback_ref = if esc.test_passed {
                                    if let Some(fixed) = esc.fixed_code.as_deref() {
                                        self.persist_verified_feedback(
                                            task_id,
                                            guilty_slot,
                                            &node.language,
                                            &esc.prompt,
                                            None,
                                            Some(&tb_text),
                                            fixed,
                                            esc.role_used.as_str(),
                                            dep_hash.as_deref(),
                                        )
                                    } else {
                                        None
                                    }
                                } else {
                                    None
                                };
                                let mut healer_payload = json!({ "slot": guilty_slot.slot_id, "healer": "ast_attribute_mutator", "passed": esc.test_passed });
                                if let Some(cref) = healer_feedback_ref {
                                    healer_payload["feedback_ref"] = json!(cref);
                                }
                                frames.push(PendingFrame {
                                    kind: MsgKind::Escalation,
                                    from: esc.role_used.as_str().to_string(),
                                    to: "nostos".into(),
                                    payload: healer_payload,
                                    tele: FrameTelemetry {
                                        role: esc.role_used.as_str().to_string(),
                                        slot_id: Some(guilty_slot.slot_id.clone()),
                                        in_tokens: esc.in_tokens,
                                        out_tokens: esc.out_tokens,
                                        escalated: true,
                                        latency_ms: esc.latency_ms,
                                        contract_hash: dep_hash.clone(),
                                    },
                                });
                                gate_res = run_module_gate_with_check(
                                    work_root,
                                    &effective_skeleton,
                                    node_external_check,
                                );
                            }

                            Ok(NodeOutcome {
                                node,
                                node_patcher,
                                frames,
                                gate_res,
                                slot_errors,
                                dep_hash,
                                telemach_tokens: w_telemach_tokens,
                                cloud_worker_tokens: w_cloud_worker_tokens,
                                orchestrator_tokens: w_orchestrator_tokens,
                                local_tokens_used: w_local_tokens_used,
                                cloud_tokens_used: w_cloud_tokens_used,
                                cloud_out_tokens: w_cloud_out_tokens,
                                local_slots_passed: w_local_slots_passed,
                                micro_repaired_slots: w_micro_repaired_slots,
                                escalated_slots: w_escalated_slots,
                                continuations_used: w_continuations_used,
                                sisyphus_interventions: w_sisyphus_interventions,
                                cascade_escalations: w_cascade_escalations,
                                effective_skeleton,
                            })
                        })) {
                            Ok(r) => r,
                            Err(payload) => {
                                let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                                    (*s).to_string()
                                } else if let Some(s) = payload.downcast_ref::<String>() {
                                    s.clone()
                                } else {
                                    "unknown panic".to_string()
                                };
                                Err(format!("triangle DAG worker panicked: {}", msg))
                            }
                        };
                        let _ = tx_worker.send(res);
                    });
                    in_flight += 1;
                }

                if in_flight == 0 {
                    break;
                }

                let first = rx
                    .recv()
                    .map_err(|_| "triangle DAG worker panicked".to_string())?;
                let mut batch_outcomes = vec![first?];
                while let Ok(next) = rx.try_recv() {
                    batch_outcomes.push(next?);
                }
                in_flight -= batch_outcomes.len();
                batch_outcomes.sort_by(|a, b| a.node.id.cmp(&b.node.id));

                let mut passed_contracts: Vec<(String, String, String)> = Vec::new();
                let mut pending_verify: Vec<(usize, NodeOutcome<'_>, Option<String>, bool)> =
                    Vec::with_capacity(batch_outcomes.len());

                for outcome in batch_outcomes {
                    let node = outcome.node;
                    active_locks.remove(&node.id);
                    patcher.merge_from(outcome.node_patcher);
                    telemach_tokens += outcome.telemach_tokens;
                    cloud_worker_tokens += outcome.cloud_worker_tokens;
                    orchestrator_tokens += outcome.orchestrator_tokens;
                    local_tokens_used += outcome.local_tokens_used;
                    cloud_tokens_used += outcome.cloud_tokens_used;
                    cloud_out_tokens += outcome.cloud_out_tokens;
                    local_slots_passed += outcome.local_slots_passed;
                    micro_repaired_slots += outcome.micro_repaired_slots;
                    escalated_slots += outcome.escalated_slots;
                    continuations_used += outcome.continuations_used;
                    sisyphus_interventions += outcome.sisyphus_interventions;
                    cascade_escalations += outcome.cascade_escalations;

                    for f in outcome.frames {
                        emit_frame(
                            f.kind,
                            &f.from,
                            &f.to,
                            f.payload,
                            f.tele,
                            &mut hop,
                            &mut last_hash,
                            &mut frame_latencies_us,
                            &mut emitted_frames,
                        )?;
                    }

                    let mut dep_hash = outcome.dep_hash.clone();
                    let passed = outcome.gate_res.passed;
                    if passed {
                        module_gates_passed += 1;
                        let contract = contracts.freeze_module(work_root, &node.id, &node.path)?;
                        dep_hash = Some(contract.contract_hash.clone());
                        last_contract_hash = Some(contract.contract_hash.clone());
                        dag_nodes_completed += 1;
                        passed_contracts.push((
                            node.id.clone(),
                            node.path.clone(),
                            contract.contract_hash.clone(),
                        ));
                        if let Some(children) = dependents.get(node.id.as_str()) {
                            for &child_id in children {
                                if let Some(deg) = remaining_deps.get_mut(child_id) {
                                    *deg = deg.saturating_sub(1);
                                    if *deg == 0 {
                                        let rank = cp_ranks.get(child_id).copied().unwrap_or(1);
                                        ready.push((rank, std::cmp::Reverse(child_id)));
                                    }
                                }
                            }
                        }
                    } else {
                        all_succeeded = false;
                    }
                    let outcome_no_patcher = NodeOutcome {
                        node,
                        node_patcher: TransactionalAstPatcher::default(),
                        frames: Vec::new(),
                        gate_res: outcome.gate_res,
                        slot_errors: outcome.slot_errors,
                        dep_hash: dep_hash.clone(),
                        telemach_tokens: 0,
                        cloud_worker_tokens: 0,
                        orchestrator_tokens: 0,
                        local_tokens_used: 0,
                        cloud_tokens_used: 0,
                        cloud_out_tokens: 0,
                        local_slots_passed: 0,
                        micro_repaired_slots: 0,
                        escalated_slots: 0,
                        continuations_used: 0,
                        sisyphus_interventions: 0,
                        cascade_escalations: 0,
                        effective_skeleton: outcome.effective_skeleton,
                    };
                    let idx = module_results.len() + pending_verify.len();
                    pending_verify.push((idx, outcome_no_patcher, dep_hash, passed));
                    completed_so_far += 1;
                }

                if !passed_contracts.is_empty() {
                    let _ = contracts.save_lockfile(&self.store.root().join("contracts.lock.json"));
                }
                let batch_sha = if cfg.git_checkpoints && !passed_contracts.is_empty() {
                    let refs: Vec<(&str, &str, &str)> = passed_contracts
                        .iter()
                        .map(|(id, path, h)| (id.as_str(), path.as_str(), h.as_str()))
                        .collect();
                    if let Some(sha) = git_checkpoint_batch(work_root, &refs)? {
                        git_checkpoints += passed_contracts.len();
                        checkpoint_commits.push(sha.clone());
                        Some(sha)
                    } else {
                        None
                    }
                } else {
                    None
                };

                for (idx, mut outcome, dep_hash, passed) in pending_verify {
                    let node = outcome.node;
                    let checkpoint_sha = if passed { batch_sha.clone() } else { None };
                    if run_deferred_external && passed && completed_so_far == total_nodes && all_succeeded {
                        let final_gate = run_module_gate_with_check(
                            work_root,
                            &outcome.effective_skeleton,
                            cfg.external_check_cmd.as_deref(),
                        );
                        if !final_gate.passed {
                            all_succeeded = false;
                            module_gates_passed = module_gates_passed.saturating_sub(1);
                        }
                        outcome.gate_res = final_gate;
                    }
                    let _ = &mut deferred_last;
                    emit_frame(
                        MsgKind::VerifyResult,
                        "nostos",
                        "orchestrator",
                        json!({
                            "node": node.id,
                            "path": node.path,
                            "passed": outcome.gate_res.passed,
                            "compiler_ok": outcome.gate_res.compiler_ok,
                            "checkpoint": checkpoint_sha,
                        }),
                        FrameTelemetry {
                            role: "nostos".into(),
                            slot_id: None,
                            in_tokens: 0,
                            out_tokens: 0,
                            escalated: false,
                            latency_ms: outcome.gate_res.duration_ms,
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
                    let _ = idx;
                    module_results.push(json!({
                        "id": node.id,
                        "path": node.path,
                        "gate_passed": outcome.gate_res.passed,
                        "checkpoint": checkpoint_sha,
                        "output": outcome.gate_res.output,
                        "gate_output": outcome.gate_res.output,
                        "slot_errors": outcome.slot_errors,
                    }));
                }
            }
            Ok(())
        })?;

        let entries = journal.replay_and_recover()?;
        LtpJournal::verify_lineage(&entries)?;
        let replayed_delta = entries.len().saturating_sub(baseline_count);
        let packet_loss_count = emitted_frames.saturating_sub(replayed_delta) as u64;

        // `saved_pct` is measured against a baseline that the plan names. Without one, the constant of the pipeline
        // stands in, and `baseline_source` says so: that percentage is not a measurement for this task.
        let baseline_source = if plan.monolith_baseline_tokens.is_some() { "plan" } else { "fixed" };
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
            sisyphus_interventions,
            cascade_escalations: cascade_escalations.max(escalated_slots),
            speculate_hits: 0,
            budget_regime: "Normal".to_string(),
            orchestrator_tokens,
            telemach_tokens,
            nostos_tokens,
            cloud_worker_tokens,
            cloud_in_tokens: cloud_tokens_used.saturating_sub(cloud_out_tokens),
            cloud_out_tokens: cloud_out_tokens.min(cloud_tokens_used),
            baseline_source: baseline_source.to_string(),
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

        let first_failure = module_results
            .iter()
            .find(|m| m["gate_passed"].as_bool() == Some(false))
            .map(|m| {
                let p = m["path"].as_str().unwrap_or("module");
                let out: String = m["gate_output"]
                    .as_str()
                    .or_else(|| m["output"].as_str())
                    .unwrap_or("gate failed")
                    .lines()
                    .next()
                    .unwrap_or("gate failed")
                    .chars()
                    .take(180)
                    .collect();
                format!(" ({p}: {out})")
            })
            .unwrap_or_default();

        Ok(TriangleRunResult {
            summary: format!(
                "LTP v2 {task_id}: {} ({dag_nodes_completed}/{} DAG nodes, gates {module_gates_passed}/{}, cloud_tok={cloud_tokens_used}, saved={saved_pct}%){}",
                if all_succeeded { "ok" } else { "failed" },
                ordered_nodes.len(),
                ordered_nodes.len(),
                if all_succeeded { String::new() } else { first_failure }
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
                        if prompt.contains("Slot: math_mod.py::compute_hard") {
                            ("    return 0\n```".to_string(), true, 140, 18)
                        } else {
                            ("    return x + 1\n```".to_string(), true, 120, 15)
                        }
                    }
                    TriangleRole::CloudWorker | TriangleRole::Orchestrator => {
                        // Cloud receives ONLY compute_hard, never trivial_ok's slot or implementation!
                        assert!(
                            prompt.contains("Slot: math_mod.py::compute_hard")
                                && !prompt.contains("Slot: math_mod.py::trivial_ok")
                                && !prompt.contains("return x + 1"),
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
                            ..Default::default()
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
                            ..Default::default()
                        },
                    ],
                    rules: String::new(),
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
                            ..Default::default()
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
                            ..Default::default()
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
                            ..Default::default()
                        },
                    ],
                    rules: String::new(),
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

    #[test]
    fn overwrite_existing_files_guard_protects_non_empty_files() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};

        struct DummyBackend;
        impl LtpInferenceBackend for DummyBackend {
            fn complete(&self, _req: &CompletionRequest) -> Result<CompletionResponse, String> {
                unreachable!("must fail before calling worker backend when file exists")
            }
        }

        let (dir, pipe) = temp_pipe("overwrite-guard");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let existing = work.join("existing.py");
        std::fs::write(&existing, "def keep_me():\n    return 42\n").unwrap();

        let plan = LtpV2TaskPlan {
            task: "overwrite check".into(),
            monolith_baseline_tokens: None,
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "existing".into(),
                    path: "existing.py".into(),
                    depends_on: vec![],
                    summary: "existing".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "existing.py".into(),
                    header_imports: "".into(),
                    skeleton_code: "def replaced():\n    pass\n".into(),
                    slots: vec![],
                    rules: String::new(),
                    module_integration_test: "assert True".into(),
                },
            }],
        };

        let cfg = LtpV2Config {
            overwrite_existing_files: false,
            git_checkpoints: false,
            ..LtpV2Config::default()
        };
        let err = pipe
            .run_v2(&DummyBackend, &work, "t-guard-file", &plan, &cfg)
            .unwrap_err();
        assert!(err.contains("EXISTING_FILE_GUARD"), "{err}");
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "def keep_me():\n    return 42\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_escalation_includes_task_plan_target_and_zeroes_savings_when_all_cloud() {
        struct CloudFallbackSim;
        impl WorkerBackend for CloudFallbackSim {
            fn roles_are_local(&self) -> (bool, bool) {
                (false, false)
            }
            fn plan(&self, _t: &KnowledgePacket) -> Result<(Value, u64), String> {
                Ok((json!({"plan": "edit target fn", "target": "app/main.py"}), 120))
            }
            fn telemach_patch(&self, _p: &KnowledgePacket, _r: &Value, _e: Option<&str>, attempt: u8) -> Result<(Value, u64), String> {
                Ok((json!({"diff": "def f(): return 0", "attempt": attempt}), 90))
            }
            fn nostos_verify(&self, _p: &KnowledgePacket, _d: &Value) -> Result<(VerifyOutcome, u64), String> {
                Ok((
                    VerifyOutcome {
                        passed: false,
                        output: "assertion failed".into(),
                        tool_calls: 1,
                        confidence_logits: [1.0, 0.9],
                    },
                    60,
                ))
            }
            fn orchestrator_resolve(&self, esc: &KnowledgePacket) -> Result<(Value, u64), String> {
                assert_eq!(esc.payload["task"], json!("implement f in app/main.py"));
                assert_eq!(esc.payload["plan"], json!("edit target fn"));
                assert_eq!(esc.payload["target"], json!("app/main.py"));
                assert!(esc.payload["last_diff"].as_str().unwrap_or("").contains("def f(): return 0"));
                assert_eq!(esc.payload["reason"], json!("assertion failed"));
                Ok((json!({"resolved_by": "orchestrator", "patch": "def f(): return 1"}), 150))
            }
        }

        let (dir, pipe) = temp_pipe("v1-esc-ctx");
        let pipe = pipe.with_limits(6, 1);
        let res = pipe
            .run(Arc::new(CloudFallbackSim), "t-ctx", json!({"task": "implement f in app/main.py"}))
            .unwrap();
        assert!(res.metrics.escalated);
        assert_eq!(res.metrics.saved_tokens, 0);
        assert_eq!(res.metrics.saved_pct, 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_prompt_referenced_files_discovers_local_and_blocks_traversal() {
        let (dir, _pipe) = temp_pipe("prompt-refs");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("billing")).unwrap();
        std::fs::write(work.join("billing/models.py"), "class UsageEvent:\n    pass\n").unwrap();
        let refs = TrianglePipeline::extract_prompt_referenced_files(
            &work,
            &json!({ "task": "Inspect billing/models.py and ignore ../etc/passwd and /abs/file.py." }),
            None,
            4,
            4000,
        );
        assert!(refs.contains_key("billing/models.py"), "{:?}", refs);
        assert!(!refs.contains_key("../etc/passwd"));
        assert!(!refs.contains_key("/abs/file.py"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_and_run_v2_rejects_empty_modules_after_retry() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};

        struct EmptyPlanBackend;
        impl LtpInferenceBackend for EmptyPlanBackend {
            fn complete(&self, _req: &CompletionRequest) -> Result<CompletionResponse, String> {
                Ok(CompletionResponse {
                    text: r#"{"task":"empty","modules":[]}"#.into(),
                    finish_reason: "stop".into(),
                    in_tokens: 100,
                    out_tokens: 12,
                    latency_ms: 10,
                    is_local: false,
                })
            }
        }

        let (dir, pipe) = temp_pipe("empty-mods");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let err = pipe
            .plan_and_run_v2(
                &EmptyPlanBackend,
                &work,
                "t-empty",
                json!({ "task": "create new mod.py" }),
                &LtpV2Config::default(),
            )
            .unwrap_err();
        assert!(err.contains("empty modules list"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_plan_dependencies_drops_existing_disk_files_and_maps_planned_paths() {
        let (dir, _pipe) = temp_pipe("norm-deps");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("billing")).unwrap();
        std::fs::write(work.join("billing/models.py"), "class UsageEvent:\n    pass\n").unwrap();
        let mut plan = LtpV2TaskPlan {
            task: "deps".into(),
            monolith_baseline_tokens: None,
            modules: vec![
                LtpV2ModulePlan {
                    node: DagNode {
                        id: "core_mod".into(),
                        path: "billing/core.py".into(),
                        depends_on: vec!["billing/models.py".into(), "billing.models".into()],
                        summary: "core".into(),
                        language: "python".into(),
                    },
                    skeleton: ModuleSkeleton {
                        file_path: "billing/core.py".into(),
                        header_imports: "".into(),
                        skeleton_code: "".into(),
                        slots: vec![],
                        rules: String::new(),
                        module_integration_test: "".into(),
                    },
                },
                LtpV2ModulePlan {
                    node: DagNode {
                        id: "api_mod".into(),
                        path: "billing/summary.py".into(),
                        depends_on: vec![
                            "billing/core.py".into(),
                            "billing.core".into(),
                            "billing.models".into(),
                        ],
                        summary: "api".into(),
                        language: "python".into(),
                    },
                    skeleton: ModuleSkeleton {
                        file_path: "billing/summary.py".into(),
                        header_imports: "".into(),
                        skeleton_code: "".into(),
                        slots: vec![],
                        rules: String::new(),
                        module_integration_test: "".into(),
                    },
                },
            ],
        };
        TrianglePipeline::normalize_plan_dependencies(&work, &mut plan);
        assert!(plan.modules[0].node.depends_on.is_empty());
        assert_eq!(plan.modules[1].node.depends_on, vec!["core_mod".to_string()]);
        let dag = ProjectDag {
            nodes: plan.modules.iter().map(|m| m.node.clone()).collect(),
        };
        assert_eq!(dag.topological_order().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn module_gate_healer_promotes_already_cloud_worker_failed_slot_to_orchestrator_and_caps_rounds() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use std::sync::Mutex;

        struct PromotionBackend {
            calls: Mutex<Vec<TriangleRole>>,
        }

        impl LtpInferenceBackend for PromotionBackend {
            fn role_is_local(&self, role: TriangleRole) -> bool {
                role == TriangleRole::Telemach
            }

            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                self.calls.lock().unwrap().push(req.role);
                let body = match req.role {
                    TriangleRole::Telemach => "    return x\n```",
                    TriangleRole::CloudWorker => "    return x + 1\n```",
                    TriangleRole::Orchestrator => "    return x * 2\n```",
                    _ => "    return 0\n```",
                };
                Ok(CompletionResponse {
                    text: body.into(),
                    finish_reason: "stop".into(),
                    in_tokens: 50,
                    out_tokens: 10,
                    latency_ms: 5,
                    is_local: req.role == TriangleRole::Telemach,
                })
            }
        }

        let (dir, pipe) = temp_pipe("healer-promote");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let plan = LtpV2TaskPlan {
            task: "calc".into(),
            monolith_baseline_tokens: None,
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "calc".into(),
                    path: "calc.py".into(),
                    depends_on: vec![],
                    summary: "calc".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "calc.py".into(),
                    header_imports: "".into(),
                    skeleton_code: "def double(x):\n    pass\n".into(),
                    slots: vec![crate::triangle::slots::SlotSpec {
                        slot_id: "calc.py::double".into(),
                        file_path: "calc.py".into(),
                        class_name: None,
                        func_name: "double".into(),
                        signature: "def double(x):".into(),
                        indent: "".into(),
                        description: "return x * 2".into(),
                        unit_test_code: "assert double(3) == 6".into(),
                        ..Default::default()
                    }],
                    rules: String::new(),
                    module_integration_test: "".into(),
                },
            }],
        };

        // Run a failing external command after slot loop so the module-gate healer triggers.
        // A file, because `cmd` on Windows does not know the single quotes of `python3 -c '...'`.
        std::fs::write(work.join("check_calc.py"), "import calc\nassert calc.double(3) == 6\n").unwrap();
        let cfg = LtpV2Config {
            git_checkpoints: false,
            external_check_cmd: Some("python3 check_calc.py".into()),
            ..LtpV2Config::default()
        };
        let backend = PromotionBackend {
            calls: Mutex::new(Vec::new()),
        };
        let res = pipe.run_v2(&backend, &work, "t-promo", &plan, &cfg).unwrap();
        assert!(res.metrics.succeeded);
        let calls = backend.calls.lock().unwrap().clone();
        // Telemach (2 local attempts) -> CloudWorker (slot loop) -> Orchestrator (module gate healer)
        assert_eq!(
            calls,
            vec![
                TriangleRole::Telemach,
                TriangleRole::Telemach,
                TriangleRole::CloudWorker,
                TriangleRole::Orchestrator
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_imported_workspace_context_resolves_local_model_fields_and_skips_stdlib() {
        let (dir, _pipe) = temp_pipe("imp-ctx");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("billing")).unwrap();
        std::fs::write(
            work.join("billing/models.py"),
            "class UsageEvent(models.Model):\n    at = models.DateTimeField()\n    tokens_in = models.PositiveBigIntegerField()\n",
        )
        .unwrap();
        let ctx = TrianglePipeline::extract_imported_workspace_context(
            &work,
            "from datetime import datetime\nfrom billing.models import UsageEvent\n",
            "billing/triangle_analytics.py",
            900,
        );
        assert!(ctx.contains("UsageEvent"), "{ctx}");
        assert!(ctx.contains("at = models.DateTimeField()"), "{ctx}");
        assert!(!ctx.contains("datetime"), "{ctx}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_source_preview_and_missing_def_signature_repair_work_end_to_end() {
        let noisy = "# =====================\n\ndef foo(x):\n\n\n    # -----------\n    return x * 2   \n";
        let compact = TrianglePipeline::compact_source_preview(noisy, 200);
        assert!(!compact.contains("====="), "{compact}");
        assert!(!compact.contains("-----"), "{compact}");
        assert!(compact.contains("return x * 2"), "{compact}");

        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use crate::triangle::slots::SlotSpec;
        struct DoubleBackend;
        impl LtpInferenceBackend for DoubleBackend {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let prefill = req.assistant_prefill.as_deref().unwrap_or("");
                assert!(
                    prefill.contains("def double_val(x: int) -> int:"),
                    "prefill must recover `def ` from skeleton: {prefill}"
                );
                Ok(CompletionResponse {
                    text: "    return x * 2\n```".into(),
                    finish_reason: "stop".into(),
                    in_tokens: 80,
                    out_tokens: 12,
                    latency_ms: 5,
                    is_local: true,
                })
            }
        }
        let (dir, pipe) = temp_pipe("sig-repair");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let plan = LtpV2TaskPlan {
            task: "repair missing def in slot.signature".into(),
            monolith_baseline_tokens: None,
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "dbl".into(),
                    path: "dbl.py".into(),
                    depends_on: vec![],
                    summary: "dbl".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "dbl.py".into(),
                    header_imports: "".into(),
                    skeleton_code: "def double_val(x: int) -> int:\n    pass\n".into(),
                    slots: vec![SlotSpec {
                        slot_id: "dbl.py::double_val".into(),
                        file_path: "dbl.py".into(),
                        class_name: None,
                        func_name: "double_val".into(),
                        signature: "double_val(x: int) -> int:".into(),
                        indent: "".into(),
                        description: "return x * 2".into(),
                        unit_test_code: "assert double_val(5) == 10".into(),
                        ..Default::default()
                    }],
                    rules: String::new(),
                    module_integration_test: "assert double_val(7) == 14".into(),
                },
            }],
        };
        let cfg = LtpV2Config {
            git_checkpoints: false,
            ..LtpV2Config::default()
        };
        let res = pipe.run_v2(&DoubleBackend, &work, "t-sig", &plan, &cfg).unwrap();
        assert!(res.metrics.succeeded, "{:?}", res);
        assert_eq!(res.metrics.syntax_rollbacks, 0);
        assert_eq!(res.metrics.local_slots_passed, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_test_preview_and_external_slot_test_extractor_preserve_trailing_contracts() {
        let mut long_tests = String::new();
        for i in 0..45 {
            long_tests.push_str(&format!(
                "def test_filler_{i}():\n    x = {i}\n    assert x == {i}\n\n"
            ));
        }
        long_tests.push_str(
            "def test_is_local_event():\n    assert is_local_event('ollama', 'm', 'r') is True\n\ndef test_summarize_user_month_db(customer):\n    res = summarize_user_month(customer, 2026, 5)\n    assert res['period'] == '2026-05'\n",
        );
        let preview = TrianglePipeline::smart_test_preview(&long_tests, 1800);
        assert!(preview.contains("Remaining Test & Symbol Index"), "{preview}");
        assert!(preview.contains("def test_summarize_user_month_db"), "{preview}");
        assert!(preview.contains("def test_is_local_event"), "{preview}");

        let (dir, _pipe) = temp_pipe("ext-slot-tests");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("tests")).unwrap();
        std::fs::write(work.join("tests/test_mod.py"), &long_tests).unwrap();
        let extracted = TrianglePipeline::extract_external_slot_tests(
            &work,
            Some(".venv/bin/pytest tests/test_mod.py -k 'not api' -q"),
            "is_local_event",
            1100,
        );
        assert!(extracted.contains("def test_is_local_event():"), "{extracted}");
        assert!(extracted.contains("is_local_event('ollama', 'm', 'r') is True"), "{extracted}");
        assert!(!extracted.contains("test_filler_0"), "{extracted}");
        assert!(!extracted.contains("test_summarize_user_month_db"), "{extracted}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_infers_dag_imports_and_extracts_indented_unittest_methods() {
        let (dir, _pipe) = temp_pipe("auto-dag-ut");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("tests")).unwrap();
        std::fs::write(
            work.join("tests/test_ut.py"),
            "import unittest\nfrom core import helper_fn\n\nclass MyTests(unittest.TestCase):\n    def test_helper(self):\n        self.assertEqual(helper_fn(2), 4)\n",
        )
        .unwrap();

        let extracted = TrianglePipeline::extract_external_slot_tests(
            &work,
            Some("python3 -m unittest tests/test_ut.py"),
            "helper_fn",
            1000,
        );
        assert!(extracted.contains("def test_helper(self):"), "{extracted}");
        assert!(extracted.contains("self.assertEqual(helper_fn(2), 4)"), "{extracted}");

        let mut plan = LtpV2TaskPlan {
            task: "infer".into(),
            monolith_baseline_tokens: None,
            modules: vec![
                LtpV2ModulePlan {
                    node: DagNode {
                        id: "core_id".into(),
                        path: "core.py".into(),
                        depends_on: vec![],
                        summary: "core".into(),
                        language: "python".into(),
                    },
                    skeleton: ModuleSkeleton {
                        file_path: "core.py".into(),
                        header_imports: "".into(),
                        skeleton_code: "def helper_fn(x: int) -> int:\n    pass\n".into(),
                        slots: vec![],
                        rules: String::new(),
                        module_integration_test: "".into(),
                    },
                },
                LtpV2ModulePlan {
                    node: DagNode {
                        id: "svc_id".into(),
                        path: "service.py".into(),
                        depends_on: vec![], // purposefully omitted by orchestrator!
                        summary: "svc".into(),
                        language: "python".into(),
                    },
                    skeleton: ModuleSkeleton {
                        file_path: "service.py".into(),
                        header_imports: "from core import helper_fn\n".into(),
                        skeleton_code: "def run(x: int) -> int:\n    pass\n".into(),
                        slots: vec![],
                        rules: String::new(),
                        module_integration_test: "".into(),
                    },
                },
            ],
        };
        TrianglePipeline::normalize_plan_dependencies(&work, &mut plan);
        assert_eq!(plan.modules[1].node.depends_on, vec!["core_id".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plan_completeness_guard_repairs_missing_symbol_and_persists_feedback_and_lockfile() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct GuardAndEscBackend {
            orch_calls: AtomicUsize,
        }
        impl LtpInferenceBackend for GuardAndEscBackend {
            fn role_is_local(&self, role: TriangleRole) -> bool {
                role == TriangleRole::Telemach
            }
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                match req.role {
                    TriangleRole::Orchestrator => {
                        let n = self.orch_calls.fetch_add(1, Ordering::SeqCst);
                        let json_plan = if n == 0 {
                            // First plan omits `aggregate_fn` required by tests/test_calc.py!
                            serde_json::json!({
                                "task": "calc",
                                "modules": [{
                                    "node": {"id": "calc", "path": "calc.py", "depends_on": [], "summary": "calc", "language": "python"},
                                    "skeleton": {
                                        "file_path": "calc.py",
                                        "header_imports": "",
                                        "skeleton_code": "def add_one(x: int) -> int:\n    pass\n",
                                        "slots": [{
                                            "slot_id": "calc.py::add_one",
                                            "file_path": "calc.py",
                                            "class_name": null,
                                            "func_name": "add_one",
                                            "signature": "def add_one(x: int) -> int:",
                                            "indent": "",
                                            "description": "return x + 1",
                                            "unit_test_code": "assert add_one(1) == 2"
                                        }],
                                        "module_integration_test": "assert add_one(2) == 3"
                                    }
                                }]
                            })
                        } else {
                            // Completeness guard repair adds missing `aggregate_fn`
                            serde_json::json!({
                                "task": "calc",
                                "modules": [{
                                    "node": {"id": "calc", "path": "calc.py", "depends_on": [], "summary": "calc", "language": "python"},
                                    "skeleton": {
                                        "file_path": "calc.py",
                                        "header_imports": "",
                                        "skeleton_code": "def add_one(x: int) -> int:\n    pass\n\ndef aggregate_fn(xs: list[int]) -> int:\n    pass\n",
                                        "slots": [
                                            {
                                                "slot_id": "calc.py::add_one",
                                                "file_path": "calc.py",
                                                "class_name": null,
                                                "func_name": "add_one",
                                                "signature": "def add_one(x: int) -> int:",
                                                "indent": "",
                                                "description": "return x + 1",
                                                "unit_test_code": "assert add_one(1) == 2"
                                            },
                                            {
                                                "slot_id": "calc.py::aggregate_fn",
                                                "file_path": "calc.py",
                                                "class_name": null,
                                                "func_name": "aggregate_fn",
                                                "signature": "def aggregate_fn(xs: list[int]) -> int:",
                                                "indent": "",
                                                "description": "return sum(xs)",
                                                "unit_test_code": "assert aggregate_fn([1, 2]) == 3"
                                            }
                                        ],
                                        "module_integration_test": "assert add_one(2) == 3 and aggregate_fn([1, 2]) == 3"
                                    }
                                }]
                            })
                        };
                        Ok(CompletionResponse {
                            text: json_plan.to_string(),
                            finish_reason: "stop".into(),
                            in_tokens: 100,
                            out_tokens: 80,
                            latency_ms: 5,
                            is_local: false,
                        })
                    }
                    TriangleRole::Telemach => {
                        let p = req.messages.last().map(|m| m.content.as_str()).unwrap_or("");
                        let body = if p.contains("calc.py::add_one") {
                            "    return x + 1\n```"
                        } else {
                            // Force escalation on aggregate_fn so verified feedback tuple is recorded
                            "    return 0\n```"
                        };
                        Ok(CompletionResponse {
                            text: body.into(),
                            finish_reason: "stop".into(),
                            in_tokens: 60,
                            out_tokens: 10,
                            latency_ms: 3,
                            is_local: true,
                        })
                    }
                    _ => Ok(CompletionResponse {
                        text: "    return sum(xs)\n```".into(),
                        finish_reason: "stop".into(),
                        in_tokens: 70,
                        out_tokens: 12,
                        latency_ms: 4,
                        is_local: false,
                    }),
                }
            }
        }

        let (dir, pipe) = temp_pipe("completeness-fb");
        let work = dir.join("ws");
        std::fs::create_dir_all(work.join("tests")).unwrap();
        std::fs::write(
            work.join("tests/test_calc.py"),
            "from calc import add_one, aggregate_fn\n\ndef test_all():\n    assert add_one(1) == 2\n    assert aggregate_fn([2, 3]) == 5\n\nif __name__ == \"__main__\":\n    test_all()\n",
        )
        .unwrap();

        let backend = GuardAndEscBackend {
            orch_calls: AtomicUsize::new(0),
        };
        let cfg = LtpV2Config {
            git_checkpoints: false,
            external_check_cmd: Some("python3 -m tests.test_calc tests/test_calc.py".into()),
            max_local_retries: 0,
            ..LtpV2Config::default()
        };
        let res = pipe
            .plan_and_run_v2(&backend, &work, "t-guard-fb", json!({"task": "implement calc.py"}), &cfg)
            .unwrap();
        assert!(res.metrics.succeeded, "{:?}", res);
        assert_eq!(backend.orch_calls.load(Ordering::SeqCst), 2, "completeness guard must fire 1 repair call");
        assert!(pipe.store().root().join("contracts.lock.json").is_file(), "contracts.lock.json must be written");

        let export_out = dir.join("feedback.jsonl");
        let stats = pipe
            .store()
            .journal()
            .export_verified_jsonl(pipe.store(), &export_out, true, true)
            .unwrap();
        assert_eq!(stats.exported_records, 1, "{:?}", stats);
        let content = std::fs::read_to_string(&export_out).unwrap();
        assert!(content.contains("calc.py::aggregate_fn"), "{content}");
        assert!(content.contains("\"verified\":true"), "{content}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_blocked_for_external_test_files() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-symlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let work = dir.join("work");
        let outside = dir.join("outside_secret.py");
        std::fs::create_dir_all(work.join("tests")).unwrap();
        std::fs::write(&outside, "SECRET_MARKER = 'do_not_leak'\n").unwrap();
        std::os::unix::fs::symlink(&outside, work.join("tests/escape.py")).unwrap();
        std::fs::write(work.join("tests/safe.py"), "def test_ok():\n    assert True\n").unwrap();

        let files = TrianglePipeline::collect_external_test_files(
            &work,
            Some("pytest tests/escape.py tests/safe.py"),
            4,
        );
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, "tests/safe.py");
        assert!(!files.iter().any(|(_, txt, _)| txt.contains("SECRET_MARKER")));

        let settled = work.canonicalize().unwrap();
        assert!(TrianglePipeline::read_settled_workspace_file(&work, &settled, Path::new("tests/escape.py")).is_none());
        assert!(TrianglePipeline::read_settled_workspace_file(&work, &settled, Path::new("tests/safe.py")).is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_v2_executes_disjoint_dag_waves_concurrently_and_wires_live_lplg_with_fallback() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::{Arc, Barrier, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // First 2 requests return 200 with plug_id, 3rd returns 404 to test fallback
        let server = std::thread::spawn(move || {
            for (idx, stream) in listener.incoming().take(3).enumerate() {
                let stream = stream.unwrap();
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    if let Some(n) = line.trim().to_ascii_lowercase().strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap_or(0);
                    }
                }
                let mut req_body = vec![0u8; len];
                let _ = reader.read_exact(&mut req_body);
                if idx < 2 {
                    let dec = crate::triangle::protocol::decode_latent_plug(&req_body)
                        .expect("pipeline must emit canonical LPLG frame");
                    assert_eq!(dec.sub_ver, crate::triangle::protocol::LPLG_SUB_VERSION_V2);
                    let deq = crate::triangle::protocol::dequantize_rotated_subq4_e8m0_payload(&dec)
                        .expect("pipeline must emit valid rotated_subq4_e8m0 body");
                    assert!(!deq.is_empty());
                }
                let mut stream = reader.into_inner();
                if idx < 2 {
                    let body = json!({"plug_id": format!("live-plug-{idx}")}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                    let _ = stream.write_all(resp.as_bytes());
                }
                let _ = stream.flush();
            }
        });

        let parallel_width = crate::workflows::default_max_parallel().clamp(1, 2);
        struct WaveLplgBackend {
            base_url: String,
            barrier: Arc<Barrier>,
            alpha_entered: AtomicBool,
            beta_entered: AtomicBool,
            seen_plugs: Mutex<Vec<Option<String>>>,
        }
        impl LtpInferenceBackend for WaveLplgBackend {
            fn role_is_local(&self, role: TriangleRole) -> bool {
                matches!(role, TriangleRole::Utis | TriangleRole::Telemach | TriangleRole::Nostos)
            }
            fn role_base_url(&self, role: TriangleRole) -> Option<String> {
                if self.role_is_local(role) {
                    Some(self.base_url.clone())
                } else {
                    None
                }
            }
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                self.seen_plugs.lock().unwrap().push(req.latent_plug_id.clone());
                let user = req.messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
                let is_gamma = user.contains("def gamma");
                let text = if !is_gamma && user.contains("def alpha") {
                    if !self.alpha_entered.swap(true, Ordering::SeqCst) {
                        self.barrier.wait();
                    }
                    "    return 10".to_string()
                } else if !is_gamma && user.contains("def beta") {
                    if !self.beta_entered.swap(true, Ordering::SeqCst) {
                        self.barrier.wait();
                    }
                    "    return 20".to_string()
                } else {
                    "    return alpha() + beta()".to_string()
                };
                Ok(CompletionResponse {
                    text,
                    finish_reason: "stop".into(),
                    in_tokens: 10,
                    out_tokens: 5,
                    latency_ms: 2,
                    is_local: true,
                })
            }
        }

        let (dir, pipe) = temp_pipe("wave-lplg");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let backend = WaveLplgBackend {
            base_url: format!("http://{addr}/v1"),
            barrier: Arc::new(Barrier::new(parallel_width)),
            alpha_entered: AtomicBool::new(false),
            beta_entered: AtomicBool::new(false),
            seen_plugs: Mutex::new(Vec::new()),
        };

        let mod_a = LtpV2ModulePlan {
            node: DagNode {
                id: "alpha".into(),
                path: "alpha.py".into(),
                depends_on: vec![],
                summary: "alpha mod".into(),
                language: "python".into(),
            },
            skeleton: ModuleSkeleton {
                file_path: "alpha.py".into(),
                header_imports: String::new(),
                skeleton_code: "def alpha() -> int:\n    pass\n".into(),
                slots: vec![SlotSpec {
                    slot_id: "alpha.py::alpha".into(),
                    file_path: "alpha.py".into(),
                    class_name: None,
                    func_name: "alpha".into(),
                    signature: "def alpha() -> int:".into(),
                    indent: "    ".into(),
                    description: "return 10".into(),
                    unit_test_code: "assert alpha() == 10".into(),
                    external_test_context: String::new(),
                }],
                rules: String::new(),
                module_integration_test: "assert alpha() == 10".into(),
            },
        };
        let mod_b = LtpV2ModulePlan {
            node: DagNode {
                id: "beta".into(),
                path: "beta.py".into(),
                depends_on: vec![],
                summary: "beta mod".into(),
                language: "python".into(),
            },
            skeleton: ModuleSkeleton {
                file_path: "beta.py".into(),
                header_imports: String::new(),
                skeleton_code: "def beta() -> int:\n    pass\n".into(),
                slots: vec![SlotSpec {
                    slot_id: "beta.py::beta".into(),
                    file_path: "beta.py".into(),
                    class_name: None,
                    func_name: "beta".into(),
                    signature: "def beta() -> int:".into(),
                    indent: "    ".into(),
                    description: "return 20".into(),
                    unit_test_code: "assert beta() == 20".into(),
                    external_test_context: String::new(),
                }],
                rules: String::new(),
                module_integration_test: "assert beta() == 20".into(),
            },
        };
        let mod_c = LtpV2ModulePlan {
            node: DagNode {
                id: "gamma".into(),
                path: "gamma.py".into(),
                depends_on: vec!["alpha".into(), "beta".into()],
                summary: "gamma mod".into(),
                language: "python".into(),
            },
            skeleton: ModuleSkeleton {
                file_path: "gamma.py".into(),
                header_imports: "from alpha import alpha\nfrom beta import beta".into(),
                skeleton_code: "def gamma() -> int:\n    pass\n".into(),
                slots: vec![SlotSpec {
                    slot_id: "gamma.py::gamma".into(),
                    file_path: "gamma.py".into(),
                    class_name: None,
                    func_name: "gamma".into(),
                    signature: "def gamma() -> int:".into(),
                    indent: "    ".into(),
                    description: "return alpha() + beta()".into(),
                    unit_test_code: String::new(),
                    external_test_context: String::new(),
                }],
                rules: String::new(),
                module_integration_test: "assert gamma() == 30".into(),
            },
        };

        let plan = LtpV2TaskPlan {
            task: "three modules".into(),
            modules: vec![mod_a, mod_b, mod_c],
            monolith_baseline_tokens: Some(1000),
        };
        let cfg = LtpV2Config {
            git_checkpoints: false,
            overwrite_existing_files: true,
            ..LtpV2Config::default()
        };
        let res = pipe.run_v2_inner(&backend, &work, "t-wave-lplg", &plan, &cfg, None, 0, None).unwrap();
        server.join().unwrap();

        assert!(res.metrics.succeeded, "{:?}", res);
        assert_eq!(res.metrics.dag_nodes_completed, 3);
        assert_eq!(res.metrics.packet_loss_count, 0);

        let seen = backend.seen_plugs.lock().unwrap();
        assert!(seen.iter().any(|p| p.as_deref() == Some("live-plug-0")), "{seen:?}");
        assert!(seen.iter().any(|p| p.as_deref() == Some("live-plug-1")), "{seen:?}");
        // Third node received 404 and fell back cleanly with plug_id == None
        assert!(seen.iter().any(|p| p.is_none()), "{seen:?}");

        let entries = pipe.store().journal().replay_and_recover().unwrap();
        assert!(entries.iter().any(|(k, _)| *k == MsgKind::LatentPlug));
        assert!(entries.iter().any(|(k, _)| *k == MsgKind::ContextDelta));

        // Same-file overlap in wave 1 must be rejected by OwnershipLockTable
        let mut dup_b = plan.modules[1].clone();
        dup_b.node.path = "alpha.py".into();
        let bad_plan = LtpV2TaskPlan {
            task: "conflict".into(),
            modules: vec![plan.modules[0].clone(), dup_b],
            monolith_baseline_tokens: None,
        };
        let err = pipe.run_v2_inner(&backend, &work, "t-conflict", &bad_plan, &cfg, None, 0, None).unwrap_err();
        assert!(err.contains("already locked"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_v2_ready_queue_unlocks_successor_before_unrelated_slow_branch_and_batches_git_checkpoints() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use std::sync::{Condvar, Mutex};
        use std::time::Duration;

        if crate::workflows::default_max_parallel() < 2 {
            return;
        }

        struct WorkStealBackend {
            child_started: Mutex<bool>,
            cv: Condvar,
        }
        impl LtpInferenceBackend for WorkStealBackend {
            fn role_is_local(&self, role: TriangleRole) -> bool {
                matches!(role, TriangleRole::Utis | TriangleRole::Telemach | TriangleRole::Nostos)
            }
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let user = req.messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
                let text = if user.contains("def sink") {
                    "    return fast_child() + slow_mod()".to_string()
                } else if user.contains("def slow_mod") {
                    // Slow branch blocks until `fast_child` actually starts; a wave barrier would deadlock here.
                    let guard = self.child_started.lock().unwrap();
                    let (_g, timed_out) = self
                        .cv
                        .wait_timeout_while(guard, Duration::from_secs(5), |done| !*done)
                        .unwrap();
                    assert!(!timed_out.timed_out(), "fast_child never started while slow_mod ran (wave barrier regression)");
                    "    return 100".to_string()
                } else if user.contains("def fast_child") {
                    *self.child_started.lock().unwrap() = true;
                    self.cv.notify_all();
                    "    return fast_root() + 1".to_string()
                } else {
                    "    return 41".to_string()
                };
                Ok(CompletionResponse {
                    text,
                    finish_reason: "stop".into(),
                    in_tokens: 12,
                    out_tokens: 4,
                    latency_ms: 1,
                    is_local: true,
                })
            }
        }

        let (dir, pipe) = temp_pipe("cp-worksteal");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let _ = std::process::Command::new("git").args(["init", "-q"]).current_dir(&work).status();
        std::fs::write(work.join(".gitignore"), ".penelope/\n").unwrap();

        let mk_mod = |id: &str, path: &str, deps: Vec<String>, header: &str, sig: &str, test: &str| LtpV2ModulePlan {
            node: DagNode {
                id: id.into(),
                path: path.into(),
                depends_on: deps,
                summary: id.into(),
                language: "python".into(),
            },
            skeleton: ModuleSkeleton {
                file_path: path.into(),
                header_imports: header.into(),
                skeleton_code: format!("{sig}\n    pass\n"),
                slots: vec![SlotSpec {
                    slot_id: format!("{path}::{id}"),
                    file_path: path.into(),
                    class_name: None,
                    func_name: id.into(),
                    signature: sig.into(),
                    indent: "    ".into(),
                    description: id.into(),
                    unit_test_code: test.into(),
                    external_test_context: String::new(),
                }],
                rules: String::new(),
                module_integration_test: test.into(),
            },
        };

        let plan = LtpV2TaskPlan {
            task: "asymmetric work-stealing diamond".into(),
            modules: vec![
                mk_mod("fast_root", "fast_root.py", vec![], "", "def fast_root() -> int:", "assert fast_root() == 41"),
                mk_mod("slow_mod", "slow_mod.py", vec![], "", "def slow_mod() -> int:", "assert slow_mod() == 100"),
                mk_mod("fast_child", "fast_child.py", vec!["fast_root".into()], "from fast_root import fast_root", "def fast_child() -> int:", "assert fast_child() == 42"),
                mk_mod("sink", "sink.py", vec!["fast_child".into(), "slow_mod".into()], "from fast_child import fast_child\nfrom slow_mod import slow_mod", "def sink() -> int:", "assert sink() == 142"),
            ],
            monolith_baseline_tokens: Some(1200),
        };
        let cfg = LtpV2Config {
            git_checkpoints: true,
            overwrite_existing_files: true,
            ..LtpV2Config::default()
        };
        let backend = WorkStealBackend {
            child_started: Mutex::new(false),
            cv: Condvar::new(),
        };
        let res = pipe.run_v2_inner(&backend, &work, "t-cp-worksteal", &plan, &cfg, None, 0, None).unwrap();
        assert!(res.metrics.succeeded, "{:?}", res);
        assert_eq!(res.metrics.dag_nodes_completed, 4);
        assert_eq!(res.metrics.git_checkpoints, 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_v2_wires_sisyphus_monitor_and_conformal_gate_into_metrics() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};

        struct SisyphusLoopBackend;
        impl LtpInferenceBackend for SisyphusLoopBackend {
            fn role_is_local(&self, role: TriangleRole) -> bool {
                !matches!(role, TriangleRole::CloudWorker | TriangleRole::Orchestrator)
            }
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let text = match req.role {
                    TriangleRole::Telemach => "    return a - b".to_string(),
                    _ => "    return a + b".to_string(),
                };
                Ok(CompletionResponse {
                    text,
                    finish_reason: "stop".into(),
                    in_tokens: 15,
                    out_tokens: 5,
                    latency_ms: 2,
                    is_local: self.role_is_local(req.role),
                })
            }
        }

        let (dir, pipe) = temp_pipe("v2-sisyphus-conformal");
        let work = dir.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let plan = LtpV2TaskPlan {
            task: "sisyphus + conformal".into(),
            modules: vec![LtpV2ModulePlan {
                node: DagNode {
                    id: "calc".into(),
                    path: "calc.py".into(),
                    depends_on: vec![],
                    summary: "calc".into(),
                    language: "python".into(),
                },
                skeleton: ModuleSkeleton {
                    file_path: "calc.py".into(),
                    header_imports: String::new(),
                    skeleton_code: "def add(a: int, b: int) -> int:\n    pass\n".into(),
                    slots: vec![SlotSpec {
                        slot_id: "calc.py::add".into(),
                        file_path: "calc.py".into(),
                        class_name: None,
                        func_name: "add".into(),
                        signature: "def add(a: int, b: int) -> int:".into(),
                        indent: "    ".into(),
                        description: "add".into(),
                        unit_test_code: "assert add(2, 3) == 5".into(),
                        external_test_context: String::new(),
                    }],
                    rules: String::new(),
                    module_integration_test: "assert add(2, 3) == 5".into(),
                },
            }],
            monolith_baseline_tokens: Some(1000),
        };
        let cfg = LtpV2Config {
            max_local_retries: 2,
            git_checkpoints: false,
            overwrite_existing_files: true,
            execution_mode: ExecutionMode::Batch,
            ..LtpV2Config::default()
        };
        let res = pipe.run_v2_inner(&SisyphusLoopBackend, &work, "t-v2-sis", &plan, &cfg, None, 0, None).unwrap();
        assert!(res.metrics.succeeded, "{:?}", res);
        assert!(res.metrics.sisyphus_interventions >= 1, "expected SisyphusMonitor intervention in metrics: {:?}", res.metrics);
        assert!(res.metrics.cascade_escalations >= 1, "expected ConformalGate escalation in metrics: {:?}", res.metrics);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Item 1 and 2: the metrics split the cloud tokens in input and output, name where the baseline comes from, and
    /// count no Nostos tokens in a v2 run (it has no Nostos calls).
    #[test]
    fn v2_metrics_split_cloud_tokens_and_name_the_baseline_source() {
        use crate::triangle::backend::{CompletionResponse, LtpInferenceBackend};
        use crate::triangle::slots::SlotSpec;

        struct Hard;
        impl LtpInferenceBackend for Hard {
            fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
                let (text, is_local, in_t, out_t) = match req.role {
                    TriangleRole::Telemach => ("    return 0\n```".to_string(), true, 140, 18),
                    _ => ("    return x * x + 1\n```".to_string(), false, 160, 20),
                };
                Ok(CompletionResponse { text, finish_reason: "stop".into(), in_tokens: in_t, out_tokens: out_t, latency_ms: 10, is_local })
            }
        }
        let plan = |baseline: Option<u64>| LtpV2TaskPlan {
            task: "one hard slot".into(),
            monolith_baseline_tokens: baseline,
            modules: vec![LtpV2ModulePlan {
                node: DagNode { id: "math_mod".into(), path: "math_mod.py".into(), depends_on: vec![], summary: "helpers".into(), language: "python".into() },
                skeleton: ModuleSkeleton {
                    file_path: "math_mod.py".into(),
                    header_imports: "".into(),
                    skeleton_code: "def compute_hard(x: int) -> int:\n    pass\n".into(),
                    slots: vec![SlotSpec {
                        slot_id: "math_mod.py::compute_hard".into(),
                        file_path: "math_mod.py".into(),
                        class_name: None,
                        func_name: "compute_hard".into(),
                        signature: "def compute_hard(x: int) -> int:".into(),
                        indent: "".into(),
                        description: "return x * x + 1".into(),
                        unit_test_code: "assert compute_hard(3) == 10".into(),
                        ..Default::default()
                    }],
                    rules: String::new(),
                    module_integration_test: "assert compute_hard(4) == 17".into(),
                },
            }],
        };
        let cfg = LtpV2Config { git_checkpoints: false, ..LtpV2Config::default() };
        let (dir, pipe) = temp_pipe("metrics-split");
        let work = dir.join("ws");
        std::fs::create_dir_all(&work).unwrap();
        let fixed = pipe.run_v2(&Hard, &work, "t-split", &plan(None), &cfg).unwrap();
        let m = &fixed.metrics;
        println!("cloud_tokens_used={} cloud_in={} cloud_out={} nostos={} baseline_source={} saved_pct={}", m.cloud_tokens_used, m.cloud_in_tokens, m.cloud_out_tokens, m.nostos_tokens, m.baseline_source, m.saved_pct);
        assert_eq!((m.cloud_in_tokens, m.cloud_out_tokens), (160, 20), "the escalation call: 160 in, 20 out");
        assert_eq!(m.cloud_in_tokens + m.cloud_out_tokens, m.cloud_tokens_used);
        assert_eq!(m.nostos_tokens, 0, "a v2 run makes no Nostos call");
        assert_eq!(m.baseline_source, "fixed", "no baseline in the plan: the constant");
        let (dir2, pipe2) = temp_pipe("metrics-split2");
        let work2 = dir2.join("ws");
        std::fs::create_dir_all(&work2).unwrap();
        let planned = pipe2.run_v2(&Hard, &work2, "t-split2", &plan(Some(1000)), &cfg).unwrap();
        assert_eq!(planned.metrics.baseline_source, "plan");
        assert_eq!(planned.metrics.monolith_baseline_tokens, 1000);
        let json = serde_json::to_value(&planned.metrics).unwrap();
        assert_eq!(json["baseline_source"], "plan");
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn extract_external_slot_tests_handles_multibyte_utf8_lines_without_panicking() {
        let dir = std::env::temp_dir().join(format!(
            "penelope-tri-utf8-slot-tests-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // `ind = 4` for `def test_calc`; `\u{2003}\u{2003}` is 6 bytes of Unicode whitespace (`n_ind = 6 >= 4`),
        // so byte index 4 splits the second `\u{2003}` char if sliced naively as `&l[..ind]`.
        let test_src = "class CalcTest:\n    def test_calc(self):\n\u{2003}\u{2003}assert calc(2) == 4\n";
        std::fs::write(dir.join("test_calc.py"), test_src).unwrap();

        let extracted = TrianglePipeline::extract_external_slot_tests(
            &dir,
            Some("pytest test_calc.py"),
            "calc",
            4096,
        );
        assert!(extracted.contains("def test_calc(self):"), "{}", extracted);
        assert!(extracted.contains("assert calc(2) == 4"), "{}", extracted);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
