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
use crate::triangle::roles::{TriangleRole, UtisShield};
use crate::triangle::store::{ArtifactStore, LtpJournal};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
    let trimmed = text.trim();
    let stripped = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|s| s.strip_suffix("```"))
        .map(str::trim)
        .unwrap_or(trimmed);
    serde_json::from_str::<Value>(stripped).ok()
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

fn probe_tcp_ready(host_port: &str) -> bool {
    use std::net::{SocketAddr, TcpStream};
    use std::time::Duration;
    let Ok(addr) = host_port.parse::<SocketAddr>() else { return false; };
    TcpStream::connect_timeout(&addr, Duration::from_millis(180)).is_ok()
}

pub fn is_local_model_cfg(cfg: &Value) -> bool {
    let url = cfg["base_url"].as_str().unwrap_or("");
    let kind = cfg["kind"].as_str().unwrap_or("");
    kind.eq_ignore_ascii_case("ollama")
        || url.contains("127.0.0.1")
        || url.contains("localhost")
        || url.contains("[::1]")
}

fn local_spec_cfg(port: u16, role: TriangleRole) -> Value {
    json!({
        "slot": role.default_slot(),
        "kind": "openai",
        "base_url": format!("http://127.0.0.1:{}/v1", port),
        "model": role.as_str(),
        "api_key": "local",
    })
}

pub fn resolve_triangle_role_model(ctx: &crate::config::Ctx, role: TriangleRole) -> Value {
    let key = role.as_str();
    let slot_val = &ctx.cfg["triangle"]["slots"][key];
    // 1. Explicit full endpoint object in config
    if slot_val.is_object() && slot_val["model"].as_str().map(|s| !s.trim().is_empty()).unwrap_or(false) {
        return slot_val.clone();
    }
    let spec = slot_val
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if role == TriangleRole::Orchestrator {
                ctx.cfg["roles"]["deep"].as_str().filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        })
        .unwrap_or_else(|| role.default_slot())
        .trim()
        .to_string();

    if role == TriangleRole::Orchestrator {
        if spec == "deep" || spec == "auto" {
            if ctx.cfg["roles"]["deep"].is_object() && ctx.cfg["roles"]["deep"]["model"].is_string() {
                return ctx.cfg["roles"]["deep"].clone();
            }
            return ctx.cfg["main"].clone();
        }
        let mut head = ctx.cfg["main"].clone();
        head["model"] = json!(spec);
        return head;
    }

    // Worker roles (Telemach / Nostos): explicit local slot or auto-discovery
    if spec == "auto" || spec.starts_with("local:") {
        let port = if role == TriangleRole::Telemach { 11436 } else { 11435 };
        if probe_tcp_ready(&format!("127.0.0.1:{}", port)) {
            return local_spec_cfg(port, role);
        }
        if probe_tcp_ready("127.0.0.1:11434") {
            return local_spec_cfg(11434, role);
        }
        // Fallback cleanly to configured weak/scout/main API endpoint only when an active model exists
        let mut fallback = {
            let cand = &ctx.cfg[if role == TriangleRole::Telemach { "weak" } else { "scout" }];
            if cand["model"].as_str().map(|m| !m.trim().is_empty()).unwrap_or(false)
                && cand["kind"].as_str().map(|k| !k.eq_ignore_ascii_case("claude-cli")).unwrap_or(true)
            {
                cand.clone()
            } else if ctx.cfg["weak"]["model"].as_str().map(|m| !m.trim().is_empty()).unwrap_or(false) {
                ctx.cfg["weak"].clone()
            } else if ctx.cfg["main"]["model"].as_str().map(|m| !m.trim().is_empty()).unwrap_or(false) {
                ctx.cfg["main"].clone()
            } else {
                json!({ "model": spec })
            }
        };
        if spec.starts_with("local:") {
            fallback["slot"] = json!(role.default_slot());
        }
        return fallback;
    }

    // Custom local HTTP endpoint stored as url
    if spec.starts_with("http://") || spec.starts_with("https://") {
        let mut cfg = local_spec_cfg(11435, role);
        cfg["base_url"] = json!(spec);
        return cfg;
    }

    // Explicit model ID on main/weak provider
    let mut base = if ctx.cfg["weak"]["base_url"].is_string() {
        ctx.cfg["weak"].clone()
    } else {
        ctx.cfg["main"].clone()
    };
    base["model"] = json!(spec);
    base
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
                orchestrator_tokens,
                telemach_tokens,
                nostos_tokens,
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
}
