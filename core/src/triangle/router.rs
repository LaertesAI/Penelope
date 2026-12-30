//! Compiled-Rust Intent & Specialist Router for LTP v2 (`Laertes-Dreieck v3`).
//!
//! Probes local specialist endpoints (`Telemach`, `Nostos`, `Utis`) and deterministically routes
//! each user prompt to either local specialists or fast/smaller cloud models of the currently
//! selected provider according to `triangle.worker_mode`. Trade-secret routing logic stays
//! exclusively in compiled Rust.

use crate::config::Ctx;
use crate::triangle::backend::{
    active_provider_label, is_local_model_cfg, local_spec_cfg, probe_tcp_ready,
    provider_fallback_model,
};
use crate::triangle::roles::TriangleRole;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TriangleWorkerMode {
    #[default]
    Ask,
    LocalBoth,
    NostosOnly,
    CloudProvider,
}

impl TriangleWorkerMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::LocalBoth => "local_both",
            Self::NostosOnly => "nostos_only",
            Self::CloudProvider => "cloud_provider",
        }
    }
}

pub fn worker_mode_from_ctx(ctx: &Ctx) -> TriangleWorkerMode {
    match ctx.cfg["triangle"]["worker_mode"]
        .as_str()
        .unwrap_or("ask")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "local_both" | "local" | "both" => TriangleWorkerMode::LocalBoth,
        "nostos_only" | "nostos" => TriangleWorkerMode::NostosOnly,
        "cloud_provider" | "cloud" | "provider" => TriangleWorkerMode::CloudProvider,
        _ => TriangleWorkerMode::Ask,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalSpecialistStatus {
    pub telemach_online: bool,
    pub nostos_online: bool,
    pub utis_online: bool,
    pub telemach_cfg: Option<Value>,
    pub nostos_cfg: Option<Value>,
    pub provider_name: String,
    pub telemach_cloud_cfg: Value,
    pub telemach_cloud_model: String,
    pub nostos_cloud_cfg: Value,
    pub nostos_cloud_model: String,
}

impl Default for LocalSpecialistStatus {
    fn default() -> Self {
        Self {
            telemach_online: false,
            nostos_online: false,
            utis_online: false,
            telemach_cfg: None,
            nostos_cfg: None,
            provider_name: String::new(),
            telemach_cloud_cfg: Value::Null,
            telemach_cloud_model: String::new(),
            nostos_cloud_cfg: Value::Null,
            nostos_cloud_model: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskIntent {
    TransferOrOrchestration,
    ChatOrReasoning,
    ToolCalling,
    CodingEditExisting,
    CodingNewMultiFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriangleDispatchTarget {
    MainModel,
    NostosToolCalling,
    OrchestratorWithTelemachTool,
    TelemachLtpV2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingDecision {
    pub intent: TaskIntent,
    pub target: TriangleDispatchTarget,
    pub worker_mode: TriangleWorkerMode,
    pub reason: String,
    pub specialists: LocalSpecialistStatus,
    pub active_telemach_cfg: Option<Value>,
    pub active_nostos_cfg: Option<Value>,
    pub using_cloud_fallback: bool,
    pub downgraded_from: Option<String>,
}

fn extract_local_host_port(url: &str) -> Option<String> {
    let trimmed = url.trim();
    let (is_https, rest) = if let Some(r) = trimmed.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = trimmed.strip_prefix("http://") {
        (false, r)
    } else {
        return None;
    };
    let authority = rest.split('/').next()?.trim();
    if authority.is_empty() {
        return None;
    }
    let low = authority.to_ascii_lowercase();
    if low.starts_with("[::1]") {
        let port = low
            .strip_prefix("[::1]:")
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(if is_https { 443 } else { 80 });
        return Some(format!("[::1]:{port}"));
    }
    let (host, port_opt) = match authority.split_once(':') {
        Some((h, p)) => (h.trim(), p.trim().parse::<u16>().ok()),
        None => (authority, None),
    };
    let host_low = host.to_ascii_lowercase();
    if host_low != "127.0.0.1" && host_low != "localhost" {
        return None;
    }
    let port = port_opt.unwrap_or(if is_https { 443 } else { 80 });
    Some(format!("127.0.0.1:{port}"))
}

fn probe_role_with<F>(ctx: &Ctx, role: TriangleRole, default_port: u16, probe: &F) -> Option<Value>
where
    F: Fn(&str) -> bool,
{
    let key = role.as_str();
    let slot_val = &ctx.cfg["triangle"]["slots"][key];

    if slot_val.is_object() {
        if is_local_model_cfg(slot_val) {
            if let Some(url) = slot_val["base_url"].as_str() {
                if let Some(host_port) = extract_local_host_port(url) {
                    if probe(&host_port) {
                        return Some(slot_val.clone());
                    }
                    return None;
                }
            }
            let addr = format!("127.0.0.1:{default_port}");
            if probe(&addr) {
                return Some(slot_val.clone());
            }
            return None;
        }
        return None;
    }

    if let Some(spec) = slot_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(host_port) = extract_local_host_port(spec) {
            if probe(&host_port) {
                let mut cfg = local_spec_cfg(default_port, role);
                cfg["base_url"] = json!(spec);
                return Some(cfg);
            }
            return None;
        }
        if spec != "auto" && !spec.starts_with("local:") {
            return None;
        }
    }

    let addr = format!("127.0.0.1:{default_port}");
    if probe(&addr) {
        Some(local_spec_cfg(default_port, role))
    } else {
        None
    }
}

pub fn probe_local_specialists_with<F>(ctx: &Ctx, probe: F) -> LocalSpecialistStatus
where
    F: Fn(&str) -> bool,
{
    let telemach_cfg = probe_role_with(ctx, TriangleRole::Telemach, 11436, &probe);
    let nostos_cfg = probe_role_with(ctx, TriangleRole::Nostos, 11435, &probe);
    let utis_cfg = probe_role_with(ctx, TriangleRole::Utis, 11437, &probe);

    let provider_name = active_provider_label(ctx);
    let telemach_cloud_cfg = provider_fallback_model(ctx, TriangleRole::Telemach);
    let telemach_cloud_model = telemach_cloud_cfg["model"].as_str().unwrap_or("").to_string();
    let nostos_cloud_cfg = provider_fallback_model(ctx, TriangleRole::Nostos);
    let nostos_cloud_model = nostos_cloud_cfg["model"].as_str().unwrap_or("").to_string();

    LocalSpecialistStatus {
        telemach_online: telemach_cfg.is_some(),
        nostos_online: nostos_cfg.is_some(),
        utis_online: utis_cfg.is_some(),
        telemach_cfg,
        nostos_cfg,
        provider_name,
        telemach_cloud_cfg,
        telemach_cloud_model,
        nostos_cloud_cfg,
        nostos_cloud_model,
    }
}

const PROBE_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(20);

fn probe_cache_key(ctx: &Ctx) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        crate::triangle::backend::cross_provider_enabled(ctx),
        ctx.cfg["prices"],
        ctx.cfg["triangle"]["slots"],
        ctx.cfg["main"],
        ctx.cfg["weak"],
        ctx.cfg["providers"],
    )
}

type ProbeCacheMap = std::collections::HashMap<String, (std::time::Instant, LocalSpecialistStatus)>;

fn probe_cache() -> &'static std::sync::Mutex<ProbeCacheMap> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<ProbeCacheMap>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

pub(crate) fn probe_local_specialists_cached_at_with<F>(
    ctx: &Ctx,
    now: std::time::Instant,
    probe: F,
) -> LocalSpecialistStatus
where
    F: Fn(&str) -> bool,
{
    let key = probe_cache_key(ctx);
    if let Ok(guard) = probe_cache().lock() {
        if let Some((ts, status)) = guard.get(&key) {
            if now.duration_since(*ts) < PROBE_CACHE_TTL {
                return status.clone();
            }
        }
    }
    let fresh = probe_local_specialists_with(ctx, probe);
    if let Ok(mut guard) = probe_cache().lock() {
        if guard.len() > 64 {
            guard.retain(|_, (ts, _)| now.duration_since(*ts) < PROBE_CACHE_TTL);
        }
        guard.insert(key, (now, fresh.clone()));
    }
    fresh
}

pub fn probe_local_specialists(ctx: &Ctx) -> LocalSpecialistStatus {
    probe_local_specialists_cached_at_with(ctx, std::time::Instant::now(), probe_tcp_ready)
}

fn contains_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.contains(n))
}

fn contains_word(haystack: &str, word: &str) -> bool {
    if word.is_empty() {
        return false;
    }
    let mut start = 0usize;
    while let Some(rel) = haystack[start..].find(word) {
        let idx = start + rel;
        let end = idx + word.len();
        let left_ok = idx == 0
            || !haystack[..idx]
                .chars()
                .next_back()
                .unwrap_or(' ')
                .is_alphanumeric();
        let right_ok = end == haystack.len()
            || !haystack[end..]
                .chars()
                .next()
                .unwrap_or(' ')
                .is_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = idx + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

pub fn classify_intent(prompt: &str) -> TaskIntent {
    let low = prompt.to_lowercase();
    let trimmed = low.trim_start();

    // 1. Transfer / Cross-session / Blob / Graph / Workflow orchestration
    const TRANSFER_MARKERS: &[&str] = &[
        "übergebe",
        "übergib",
        "übertrage",
        "übernimm und bearbeite diese nachricht aus sitzung",
        "übergabe aus sitzung",
        "an eine code session",
        "an die session",
        "an einen blob",
        "an den blob",
        "session_message",
        "agent_send",
        "team_send",
        "mesh_request",
        "wissensgraph",
        "wissenskarte",
        "hand_off",
        "hand off",
        "starte workflow",
        "workflow starten",
    ];
    if contains_any(&low, TRANSFER_MARKERS) {
        return TaskIntent::TransferOrOrchestration;
    }

    // Pure question prompts (German & English) must not be misclassified as multi-file builds or code edits.
    // Anchored to the start of the prompt so imperative edits like "refactor parse and show me the diff" still match.
    const QUESTION_STARTS: &[&str] = &[
        "what is",
        "what are",
        "what does",
        "how does",
        "how do",
        "how is",
        "how can",
        "how to",
        "why does",
        "why is",
        "why are",
        "explain",
        "summarize",
        "show me",
        "warum",
        "wieso",
        "weshalb",
        "was ist",
        "was sind",
        "was macht",
        "wie funktioniert",
        "wie arbeitet",
        "erkläre",
        "fasse zusammen",
    ];
    let starts_with_question = QUESTION_STARTS.iter().any(|q| {
        trimmed.starts_with(q)
            && trimmed
                .as_bytes()
                .get(q.len())
                .map(|b| !b.is_ascii_alphanumeric())
                .unwrap_or(true)
    });

    // 2. Greenfield / Multi-File coding suitable for full DAG LTP v2
    const CREATE_VERBS: &[&str] = &[
        "erstelle",
        "baue",
        "bau ",
        "implementiere",
        "generiere",
        "schreibe",
        "create",
        "build",
        "implement",
        "scaffold",
    ];
    const MULTI_FILE_CUES: &[&str] = &[
        "mit tests",
        "inklusive tests",
        "mit unit tests",
        "mit testdatei",
        "mehrere dateien",
        "mehrdatei",
        "mehrere module",
        "multi-file",
        "models.py",
        "storage.py",
        "service.py",
        "paket",
        "neues modul",
        "rest-api",
        "cli-tool",
        "cli mit",
        "service mit",
        "web-app",
        "neues projekt",
        "neue anwendung",
        "from scratch",
    ];
    const EXISTING_EDIT_OVERRIDE: &[&str] = &[
        "fixe",
        "behebe",
        "repariere",
        "ändere in",
        "entferne aus",
        "bug in",
        "fix the bug",
        "fix a bug",
        "fix in ",
    ];
    if !starts_with_question
        && contains_any(&low, CREATE_VERBS)
        && contains_any(&low, MULTI_FILE_CUES)
        && !contains_any(&low, EXISTING_EDIT_OVERRIDE)
    {
        return TaskIntent::CodingNewMultiFile;
    }

    // 3. Existing-file code edit (bilingual: German stem cues + word-boundary English edit/fix/create verbs)
    const EDIT_CUES: &[&str] = &[
        "fixe",
        "behebe",
        "repariere",
        "ändere",
        "refactore",
        "erweitere",
        "füge",
        "patch",
        "refactor",
        "bug",
        "funktion",
        "klasse",
        "methode",
        "datei",
    ];
    const ENGLISH_EDIT_VERBS: &[&str] = &[
        "fix",
        "update",
        "add",
        "refactor",
        "implement",
        "rename",
        "remove",
        "delete",
        "debug",
        "create",
        "change",
        "patch",
        "modify",
        "write",
    ];
    const CODE_CONTEXT_CUES: &[&str] = &[
        ".rs",
        ".py",
        ".js",
        ".ts",
        ".html",
        ".css",
        ".go",
        ".java",
        "code",
        "src/",
        "tests/",
        "funktion",
        "function",
        "klasse",
        "class",
        "methode",
        "method",
        "modul",
        "module",
        "bug",
        "patch",
        "refactor",
        "endpoint",
        "rust",
        "python",
        "typescript",
        "javascript",
    ];
    const PURE_READ_OR_QUESTION: &[&str] = &[
        "erkläre",
        "warum",
        "wieso",
        "was macht",
        "lese",
        "zeige",
        "prüfe ob",
        "fasse zusammen",
    ];
    let has_edit_cue = contains_any(&low, EDIT_CUES)
        || ENGLISH_EDIT_VERBS.iter().any(|v| contains_word(&low, v));
    if has_edit_cue
        && contains_any(&low, CODE_CONTEXT_CUES)
        && !contains_any(&low, PURE_READ_OR_QUESTION)
        && !starts_with_question
    {
        return TaskIntent::CodingEditExisting;
    }

    // 4. Operational / inspection / command / search / tool calling
    const TOOL_CALLING_CUES: &[&str] = &[
        "git status",
        "git diff",
        "git log",
        "cargo test",
        "pytest",
        "npm test",
        "führe tests",
        "run tests",
        "suche nach",
        "finde alle",
        "grep",
        "lese datei",
        "read file",
        "zeige dateien",
        "liste ordner",
        "mcp",
        "screencodec",
        "cursor",
        "öffne browser",
        "prüfe port",
        "check status",
    ];
    if contains_any(&low, TOOL_CALLING_CUES) {
        return TaskIntent::ToolCalling;
    }

    // 5. General conversation, planning, reviews, reasoning
    TaskIntent::ChatOrReasoning
}

pub fn decide_route_with_mode(
    prompt: &str,
    specialists: LocalSpecialistStatus,
    worker_mode: TriangleWorkerMode,
) -> RoutingDecision {
    let intent = classify_intent(prompt);
    let prov = if specialists.provider_name.is_empty() {
        "Anbieter".to_string()
    } else {
        specialists.provider_name.clone()
    };

    let resolved_nostos_cfg: Option<Value> =
        if specialists.nostos_online && worker_mode != TriangleWorkerMode::CloudProvider {
            specialists.nostos_cfg.clone()
        } else if worker_mode == TriangleWorkerMode::CloudProvider {
            Some(specialists.nostos_cloud_cfg.clone())
        } else {
            None
        };

    match intent {
        TaskIntent::TransferOrOrchestration => RoutingDecision {
            intent,
            target: TriangleDispatchTarget::MainModel,
            worker_mode,
            reason: "Übergabe-/Orchestrierungs-Aufgabe erfordert das Hauptmodell mit vollen Penelope-Tools.".to_string(),
            specialists,
            active_telemach_cfg: None,
            active_nostos_cfg: resolved_nostos_cfg,
            using_cloud_fallback: false,
            downgraded_from: None,
        },
        TaskIntent::ChatOrReasoning => RoutingDecision {
            intent,
            target: TriangleDispatchTarget::MainModel,
            worker_mode,
            reason: "Konversations-, Analyse- oder Planungsaufgabe läuft direkt über das Hauptmodell.".to_string(),
            specialists,
            active_telemach_cfg: None,
            active_nostos_cfg: resolved_nostos_cfg,
            using_cloud_fallback: false,
            downgraded_from: None,
        },
        TaskIntent::ToolCalling => {
            if specialists.nostos_online && worker_mode != TriangleWorkerMode::CloudProvider {
                let active_nostos = specialists.nostos_cfg.clone();
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::NostosToolCalling,
                    worker_mode,
                    reason: "Tool-/Inspektionsaufgabe wird lokal über Nostos (mit Orchestrator-Eskalation) ausgeführt.".to_string(),
                    specialists,
                    active_telemach_cfg: None,
                    active_nostos_cfg: active_nostos,
                    using_cloud_fallback: false,
                    downgraded_from: None,
                }
            } else {
                let cloud_model = specialists.nostos_cloud_model.clone();
                let active_nostos = Some(specialists.nostos_cloud_cfg.clone());
                let downgraded = if specialists.nostos_online {
                    None
                } else {
                    Some("nostos".to_string())
                };
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::NostosToolCalling,
                    worker_mode,
                    reason: format!(
                        "Tool-Calling über Anbieter-Modell '{}' ({}) statt lokalem Nostos.",
                        cloud_model, prov
                    ),
                    specialists,
                    active_telemach_cfg: None,
                    active_nostos_cfg: active_nostos,
                    using_cloud_fallback: true,
                    downgraded_from: downgraded,
                }
            }
        }
        TaskIntent::CodingNewMultiFile => {
            let allow_local_tele = matches!(
                worker_mode,
                TriangleWorkerMode::Ask | TriangleWorkerMode::LocalBoth
            );
            if specialists.telemach_online && allow_local_tele {
                let active_tele = specialists.telemach_cfg.clone();
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::TelemachLtpV2,
                    worker_mode,
                    reason: "Neue Multi-File-Bauaufgabe erkannt und Telemach ist online — starte lokale DAG-Pipeline.".to_string(),
                    specialists,
                    active_telemach_cfg: active_tele,
                    active_nostos_cfg: resolved_nostos_cfg,
                    using_cloud_fallback: false,
                    downgraded_from: None,
                }
            } else {
                let cloud_model = specialists.telemach_cloud_model.clone();
                let active_tele = Some(specialists.telemach_cloud_cfg.clone());
                let downgraded = if specialists.telemach_online {
                    None
                } else {
                    Some("telemach".to_string())
                };
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::TelemachLtpV2,
                    worker_mode,
                    reason: format!(
                        "Multi-File-Build über Anbieter-Coder '{}' ({}) statt lokalem Telemach.",
                        cloud_model, prov
                    ),
                    specialists,
                    active_telemach_cfg: active_tele,
                    active_nostos_cfg: resolved_nostos_cfg,
                    using_cloud_fallback: true,
                    downgraded_from: downgraded,
                }
            }
        }
        TaskIntent::CodingEditExisting => {
            let allow_local_tele = matches!(
                worker_mode,
                TriangleWorkerMode::Ask | TriangleWorkerMode::LocalBoth
            );
            if specialists.telemach_online && allow_local_tele {
                let active_tele = specialists.telemach_cfg.clone();
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::OrchestratorWithTelemachTool,
                    worker_mode,
                    reason: "Änderung an bestehendem Code mit aktivem Telemach — Orchestrator steuert und delegiert Slots via telemach_code.".to_string(),
                    specialists,
                    active_telemach_cfg: active_tele,
                    active_nostos_cfg: resolved_nostos_cfg,
                    using_cloud_fallback: false,
                    downgraded_from: None,
                }
            } else {
                let cloud_model = specialists.telemach_cloud_model.clone();
                let active_tele = Some(specialists.telemach_cloud_cfg.clone());
                let downgraded = if specialists.telemach_online {
                    None
                } else {
                    Some("telemach".to_string())
                };
                RoutingDecision {
                    intent,
                    target: TriangleDispatchTarget::OrchestratorWithTelemachTool,
                    worker_mode,
                    reason: format!(
                        "Code-Edit mit Orchestrator + Anbieter-Coder '{}' ({}) via telemach_code.",
                        cloud_model, prov
                    ),
                    specialists,
                    active_telemach_cfg: active_tele,
                    active_nostos_cfg: resolved_nostos_cfg,
                    using_cloud_fallback: true,
                    downgraded_from: downgraded,
                }
            }
        }
    }
}

pub fn decide_route(prompt: &str, specialists: LocalSpecialistStatus) -> RoutingDecision {
    decide_route_with_mode(prompt, specialists, TriangleWorkerMode::Ask)
}

/// Extracts inline text previews (up to 6 KB total across at most 3 files) from any
/// `.penelope/pasted/...` or `.penelope/attachments/...` paths referenced in `prompt`,
/// so attachment-driven prompts are classified accurately instead of looking like 5-word follow-ups.
pub fn expand_prompt_with_attachments(ctx: &Ctx, prompt: &str) -> String {
    let mut extras = Vec::new();
    let mut total_bytes = 0usize;
    let base_dir = ctx.root.parent().unwrap_or(&ctx.root);
    for raw_tok in prompt.split_whitespace() {
        if extras.len() >= 3 || total_bytes >= 6144 {
            break;
        }
        let cleaned = raw_tok.trim_matches(|c: char| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']' | ',' | ';' | '`'));
        let (allowed_sub, rel) = if let Some(idx) = cleaned.find(".penelope/pasted/") {
            (".penelope/pasted", &cleaned[idx..])
        } else if let Some(idx) = cleaned.find(".penelope/attachments/") {
            (".penelope/attachments", &cleaned[idx..])
        } else {
            continue;
        };
        if std::path::Path::new(rel)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            continue;
        }
        let Ok(canon_root) = std::fs::canonicalize(base_dir.join(allowed_sub)) else {
            continue;
        };
        let Ok(canon_path) = std::fs::canonicalize(base_dir.join(rel)) else {
            continue;
        };
        if !canon_path.starts_with(&canon_root) || !canon_path.is_file() {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&canon_path) {
            let take = bytes.len().min(6144usize.saturating_sub(total_bytes));
            let slice = &bytes[..take];
            let txt_opt = match std::str::from_utf8(slice) {
                Ok(txt) => Some(txt),
                Err(e) if e.error_len().is_none() => std::str::from_utf8(&slice[..e.valid_up_to()]).ok(),
                Err(_) => None,
            };
            if let Some(txt) = txt_opt {
                if !txt.trim().is_empty() {
                    total_bytes += txt.len();
                    extras.push(txt.to_string());
                }
            }
        }
    }
    if extras.is_empty() {
        prompt.to_string()
    } else {
        format!("{prompt}\n\n{}", extras.join("\n\n"))
    }
}

/// Rough relative cost tier ($/M blended in+out) used when `config.json` has no price for one of the two models.
fn estimated_model_cost_tier(model: &str) -> f64 {
    let m = model.trim().to_ascii_lowercase();
    if m.contains("opus") || m.contains("fable") {
        90.0
    } else if m.contains("sonnet") || m.contains("gpt-5") && !m.contains("mini") && !m.contains("nano") {
        18.0
    } else if m.contains("gpt-4o") || m.contains("pro") {
        12.0
    } else if m.contains("haiku") {
        6.0
    } else if m.contains("flash") || m.contains("mini") || m.contains("nano") || m.contains("deepseek") || m.contains("ember") {
        1.5
    } else {
        10.0
    }
}

/// Returns true only when delegating to a cloud worker actually saves money compared to `main_model`.
/// Local specialists (0 €) bypass this gate and always route when online.
pub fn cloud_worker_worth_routing(ctx: &Ctx, main_model: &str, worker_model: &str) -> bool {
    let main_m = main_model.trim();
    let work_m = worker_model.trim();
    if work_m.is_empty() || main_m.eq_ignore_ascii_case(work_m) {
        return false;
    }
    // Two list prices are compared as they are. The tiers are another scale, so they never meet a list price.
    let (main_cost, work_cost) = match (crate::cost::price(ctx, main_m), crate::cost::price(ctx, work_m)) {
        (Some((mi, mo)), Some((wi, wo))) => (mi + mo, wi + wo),
        _ => (estimated_model_cost_tier(main_m), estimated_model_cost_tier(work_m)),
    };
    main_cost > work_cost * 1.15
}

/// The local workers the person asked for (`triangle.worker_mode`) that do not answer. `ask` and `cloud_provider` ask for none.
pub fn missing_local(mode: TriangleWorkerMode, s: &LocalSpecialistStatus) -> Vec<&'static str> {
    let wanted = [("telemach", s.telemach_online, mode == TriangleWorkerMode::LocalBoth),
                  ("nostos", s.nostos_online, matches!(mode, TriangleWorkerMode::LocalBoth | TriangleWorkerMode::NostosOnly))];
    wanted.iter().filter(|(_, online, want)| *want && !online).map(|(name, _, _)| *name).collect()
}

/// Work the person wanted on this PC goes to a model of a provider: this is never silent. One line goes to
/// `triangle/fallback.log` in the state folder, and the same text is the answer, for the report of the caller.
pub fn note_cloud_fallback(ctx: &Ctx, s: &LocalSpecialistStatus, role: &str, to: &str) -> Option<String> {
    let mode = worker_mode_from_ctx(ctx);
    if !missing_local(mode, s).contains(&role) { return None; }
    let line = format!("worker_mode {}: {} does not answer on this PC, fallback to {}", mode.as_str(), role, if to.is_empty() { "a model of the provider" } else { to });
    let dir = ctx.root.join("triangle");
    use std::io::Write;
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("fallback.log")) {
        let _ = writeln!(f, "{} {}", crate::sessions::stamp(crate::ask::now_secs()), line);
    }
    Some(line)
}

pub fn route_prompt(ctx: &Ctx, prompt: &str) -> RoutingDecision {
    let specialists = probe_local_specialists(ctx);
    let worker_mode = worker_mode_from_ctx(ctx);
    let eval_prompt = expand_prompt_with_attachments(ctx, prompt);
    let mut decision = decide_route_with_mode(&eval_prompt, specialists, worker_mode);
    if decision.using_cloud_fallback && decision.target != TriangleDispatchTarget::MainModel {
        let main_model = ctx.cfg["main"]["model"].as_str().unwrap_or("");
        let worker_model = match decision.target {
            TriangleDispatchTarget::NostosToolCalling => decision.specialists.nostos_cloud_model.as_str(),
            TriangleDispatchTarget::TelemachLtpV2 | TriangleDispatchTarget::OrchestratorWithTelemachTool => {
                decision.specialists.telemach_cloud_model.as_str()
            }
            TriangleDispatchTarget::MainModel => "",
        };
        if !cloud_worker_worth_routing(ctx, main_model, worker_model) {
            decision.target = TriangleDispatchTarget::MainModel;
            decision.active_telemach_cfg = None;
            decision.active_nostos_cfg = None;
            decision.using_cloud_fallback = false;
            decision.reason = format!(
                "Hauptmodell '{}' ist bereits genauso günstig oder günstiger als Cloud-Worker '{}' — kein Cache-Bruch nötig (lokale Spezialisten offline).",
                main_model, worker_model
            );
        }
    }
    if let Some(role) = decision.downgraded_from.clone() {
        let to = match (decision.target, role.as_str()) {
            (TriangleDispatchTarget::MainModel, _) => ctx.cfg["main"]["model"].as_str().unwrap_or("").to_string(),
            (_, "nostos") => decision.specialists.nostos_cloud_model.clone(),
            _ => decision.specialists.telemach_cloud_model.clone(),
        };
        if let Some(line) = note_cloud_fallback(ctx, &decision.specialists, &role, &to) {
            decision.reason = format!("{} [{}]", decision.reason, line);
        }
    }
    decision
}

#[cfg(test)]
mod tests {
    #[test]
    fn english_explain_prompt_is_chat_not_edit() {
        assert_ne!(classify_intent("Explain what the bug in src/main.rs means"), TaskIntent::CodingEditExisting);
        assert_ne!(classify_intent("What does the function parse in src/lib.rs do?"), TaskIntent::CodingEditExisting);
        assert_eq!(classify_intent("Fixe den Bug in src/main.rs"), TaskIntent::CodingEditExisting);
        assert_eq!(classify_intent("refactor parse in src/lib.rs and show me the diff"), TaskIntent::CodingEditExisting);
    }

    #[test]
    fn bilingual_english_edit_verbs_route_to_edit_and_pure_questions_never_route_to_multifile() {
        for edit_prompt in [
            "Fix the null check in src/auth.rs",
            "Update parse_port in core/src/router.rs",
            "Add retry logic to src/client.ts",
            "Refactor the cache layer in src/store.rs",
            "Implement Display for Config in src/config.rs",
            "Rename helper to format_name in src/util.py",
            "Remove unused imports in src/lib.rs",
            "Delete dead code in src/legacy.go",
            "Debug the panic in src/parser.rs",
            "Create a helper function in src/util.rs",
            "Change the return type of function parse in src/lib.rs",
            "Patch the race condition in src/worker.rs",
            "Modify the endpoint handler in src/api.rs",
            "Write a unit test for function parse in src/lib.rs",
        ] {
            assert_eq!(
                classify_intent(edit_prompt),
                TaskIntent::CodingEditExisting,
                "expected CodingEditExisting for: {edit_prompt}"
            );
        }

        // Substring trap guard: "address" (contains "add") and "prefix" (contains "fix") must not trigger edit verbs.
        assert_eq!(
            classify_intent("Inspect the IP address prefix in src/net.rs"),
            TaskIntent::ChatOrReasoning
        );

        // Pure question prompts must NOT be misclassified as CodingNewMultiFile or CodingEditExisting.
        for question in [
            "What is a multi-file rest-api and how do you build one from scratch?",
            "How does service.py create a web-app?",
            "How does parse_port work in src/router.rs?",
            "Warum erstellt service.py mehrere Dateien?",
            "Was ist ein neues Modul mit Tests?",
        ] {
            let intent = classify_intent(question);
            assert_ne!(
                intent,
                TaskIntent::CodingNewMultiFile,
                "pure question must not route to CodingNewMultiFile: {question}"
            );
            assert_ne!(
                intent,
                TaskIntent::CodingEditExisting,
                "pure question must not route to CodingEditExisting: {question}"
            );
        }
    }

    #[test]
    fn cost_gate_skips_cloud_routing_when_main_is_already_cheaper_or_equal() {
        let dir = std::env::temp_dir().join(format!("penelope-router-cost-{}", std::process::id()));
        let ctx = Ctx { root: dir, cfg: json!({}) };
        assert!(!cloud_worker_worth_routing(&ctx, "deepseek-v4.1-flash", "haiku"));
        assert!(!cloud_worker_worth_routing(&ctx, "deepseek-v4.1-flash", "deepseek-v4.1-flash"));
        assert!(cloud_worker_worth_routing(&ctx, "claude-opus-4-6", "haiku"));
        assert!(cloud_worker_worth_routing(&ctx, "claude-sonnet-4-6", "deepseek-v4.1-flash"));
    }

    #[test]
    fn attachment_expansion_reads_pasted_file_for_routing() {
        let dir = std::env::temp_dir().join(format!("penelope-router-att-{}", std::process::id()));
        let pasted = dir.join(".penelope/pasted");
        let _ = std::fs::create_dir_all(&pasted);
        let f = pasted.join("brief.txt");
        std::fs::write(&f, "Fixe den Bug in src/main.rs und baue Tests").unwrap();
        let ctx = Ctx { root: dir.join(".penelope"), cfg: json!({}) };
        let expanded = expand_prompt_with_attachments(&ctx, "Bitte umsetzen: .penelope/pasted/brief.txt");
        assert!(expanded.contains("src/main.rs"));
        assert_eq!(classify_intent(&expanded), TaskIntent::CodingEditExisting);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn status(telemach: bool, nostos: bool, utis: bool) -> LocalSpecialistStatus {
        LocalSpecialistStatus {
            telemach_online: telemach,
            nostos_online: nostos,
            utis_online: utis,
            telemach_cfg: telemach.then(|| local_spec_cfg(11436, TriangleRole::Telemach)),
            nostos_cfg: nostos.then(|| local_spec_cfg(11435, TriangleRole::Nostos)),
            provider_name: "OpenCode Go".to_string(),
            telemach_cloud_cfg: json!({"kind": "openai", "base_url": "https://opencode.ai/zen/go/v1", "model": "qwen3.8-flash", "effort": "low"}),
            telemach_cloud_model: "qwen3.8-flash".to_string(),
            nostos_cloud_cfg: json!({"kind": "openai", "base_url": "https://opencode.ai/zen/go/v1", "model": "muse-spark-1.3-contributor", "effort": "low"}),
            nostos_cloud_model: "muse-spark-1.3-contributor".to_string(),
        }
    }

    #[test]
    fn routes_transfer_prompts_always_to_main_model_even_when_specialists_online() {
        let all_on = status(true, true, true);
        let d1 = decide_route(
            "Übergebe bitte eine Nachricht egal was an eine Code Session und an einen Blob",
            all_on.clone(),
        );
        assert_eq!(d1.intent, TaskIntent::TransferOrOrchestration);
        assert_eq!(d1.target, TriangleDispatchTarget::MainModel);
        assert!(d1.downgraded_from.is_none());

        let d2 = decide_route(
            "Übernimm und bearbeite diese Nachricht aus Sitzung (api-18efb1a10da23142-1804801):\nKI-CORTEX Kurzplan",
            all_on,
        );
        assert_eq!(d2.intent, TaskIntent::TransferOrOrchestration);
        assert_eq!(d2.target, TriangleDispatchTarget::MainModel);
    }

    #[test]
    fn routes_tool_calling_to_nostos_local_or_provider_cloud_fallback() {
        let prompt = "Führe bitte git status aus und prüfe port 11436";
        let on = decide_route(prompt, status(false, true, false));
        assert_eq!(on.intent, TaskIntent::ToolCalling);
        assert_eq!(on.target, TriangleDispatchTarget::NostosToolCalling);
        assert!(!on.using_cloud_fallback);
        assert!(on.downgraded_from.is_none());

        let off = decide_route(prompt, status(true, false, false));
        assert_eq!(off.intent, TaskIntent::ToolCalling);
        assert_eq!(off.target, TriangleDispatchTarget::NostosToolCalling);
        assert!(off.using_cloud_fallback);
        assert_eq!(off.downgraded_from.as_deref(), Some("nostos"));
        assert_eq!(
            off.active_nostos_cfg.as_ref().unwrap()["model"],
            json!("muse-spark-1.3-contributor")
        );
    }

    #[test]
    fn routes_new_multifile_and_edits_to_telemach_or_provider_cloud_fallback() {
        let new_prompt = "Erstelle ein neues Modul für Task-Tracking mit mehreren Dateien inklusive Tests";
        let on = decide_route(new_prompt, status(true, false, false));
        assert_eq!(on.target, TriangleDispatchTarget::TelemachLtpV2);
        assert!(!on.using_cloud_fallback);

        let off = decide_route(new_prompt, status(false, true, false));
        assert_eq!(off.target, TriangleDispatchTarget::TelemachLtpV2);
        assert!(off.using_cloud_fallback);
        assert_eq!(off.downgraded_from.as_deref(), Some("telemach"));
        assert_eq!(off.active_telemach_cfg.as_ref().unwrap()["model"], json!("qwen3.8-flash"));

        let edit_prompt = "Fixe den Bug in core/src/router.rs und erweitere die Funktion parse_port";
        let on_edit = decide_route(edit_prompt, status(true, true, false));
        assert_eq!(on_edit.target, TriangleDispatchTarget::OrchestratorWithTelemachTool);
        assert!(!on_edit.using_cloud_fallback);

        let off_edit = decide_route(edit_prompt, status(false, true, false));
        assert_eq!(off_edit.target, TriangleDispatchTarget::OrchestratorWithTelemachTool);
        assert!(off_edit.using_cloud_fallback);
        assert_eq!(off_edit.downgraded_from.as_deref(), Some("telemach"));
    }

    #[test]
    fn respects_worker_modes_nostos_only_and_cloud_provider() {
        let all_on = status(true, true, false);
        let nostos_only_tool = decide_route_with_mode(
            "Führe cargo test aus",
            all_on.clone(),
            TriangleWorkerMode::NostosOnly,
        );
        assert!(!nostos_only_tool.using_cloud_fallback);

        let nostos_only_code = decide_route_with_mode(
            "Erstelle ein neues Modul mit mehreren Dateien inklusive Tests",
            all_on.clone(),
            TriangleWorkerMode::NostosOnly,
        );
        assert_eq!(nostos_only_code.target, TriangleDispatchTarget::TelemachLtpV2);
        assert!(nostos_only_code.using_cloud_fallback);

        let cloud_only_tool = decide_route_with_mode(
            "Führe cargo test aus",
            all_on,
            TriangleWorkerMode::CloudProvider,
        );
        assert_eq!(cloud_only_tool.target, TriangleDispatchTarget::NostosToolCalling);
        assert!(cloud_only_tool.using_cloud_fallback);
    }

    /// Runs `f` with one more provider signed in, on this test thread only.
    fn with_key(provider: &'static str, f: impl FnOnce()) {
        crate::triangle::backend::TEST_KEYS.with(|k| k.borrow_mut().push(provider));
        f();
        crate::triangle::backend::TEST_KEYS.with(|k| k.borrow_mut().clear());
    }

    fn opus_ctx(name: &str) -> (Ctx, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("penelope-tri-cross-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        std::fs::create_dir_all(&root).unwrap();
        let mut ctx = crate::config::load(&root);
        ctx.cfg["main"] = json!({"kind": "anthropic", "base_url": "https://api.anthropic.com", "model": "claude-opus-5-6", "api_key_env": "ANTHROPIC_API_KEY"});
        ctx.cfg["weak"] = json!(null);
        (ctx, dir)
    }

    #[test]
    fn an_opus_head_routes_workers_to_deepseek_only_with_a_key_and_consent() {
        let (mut ctx, dir) = opus_ctx("deepseek");
        let models = |ctx: &Ctx| {
            let st = probe_local_specialists_with(ctx, |_| false);
            (st.telemach_cloud_model, st.nostos_cloud_model)
        };
        let haiku = ("claude-haiku-5-5".to_string(), "claude-haiku-5-5".to_string());
        assert_eq!(models(&ctx), haiku, "no key, no other provider");
        with_key("deepseek", || {
            let st = probe_local_specialists_with(&ctx, |_| false);
            assert_eq!((st.telemach_cloud_model.as_str(), st.nostos_cloud_model.as_str()), ("deepseek-chat", "deepseek-chat"));
            assert_eq!(st.telemach_cloud_cfg["base_url"], json!("https://api.deepseek.com"));
            assert_eq!(st.telemach_cloud_cfg["api_key_env"], json!("DEEPSEEK_API_KEY"));
            for off in [json!(false), json!("false"), json!("off")] {
                ctx.cfg["triangle"]["cross_provider"] = off;
                assert_eq!(models(&ctx), haiku);
            }
            ctx.cfg["triangle"]["cross_provider"] = json!("auto");
            ctx.cfg["privacy"] = json!("pii");
            assert_eq!(models(&ctx), haiku, "the privacy mode stays on one provider");
            ctx.cfg["privacy"] = json!("rules");
            // The cost gate: a worker that is dearer than the main model is never taken.
            ctx.cfg["prices"] = json!({"opus": [4.0, 20.0], "haiku": [0.1, 0.5], "deepseek-chat": [5.0, 25.0]});
            assert_eq!(models(&ctx), haiku);
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_weak_model_of_another_provider_works_when_it_has_a_key_and_saves() {
        let (mut ctx, dir) = opus_ctx("weak");
        ctx.cfg["weak"] = json!({"kind": "openai", "base_url": "https://api.groq.com/openai/v1", "model": "mimo-v2.6-flash", "api_key_env": "GROQ_API_KEY"});
        let model = |ctx: &Ctx| probe_local_specialists_with(ctx, |_| false).telemach_cloud_model;
        assert_eq!(model(&ctx), "claude-haiku-5-5");
        with_key("groq", || {
            assert_eq!(model(&ctx), "mimo-v2.6-flash");
            // The id of a slot finds its provider; an id of the main provider stays there.
            ctx.cfg["triangle"]["slots"]["telemach"] = json!("claude-sonnet-5-6");
            assert_eq!(probe_local_specialists_with(&ctx, |_| false).telemach_cloud_cfg["kind"], json!("anthropic"));
            ctx.cfg["triangle"]["slots"]["telemach"] = json!("mimo-v2.6-flash");
            assert_eq!(probe_local_specialists_with(&ctx, |_| false).telemach_cloud_cfg["api_key_env"], json!("GROQ_API_KEY"));
            ctx.cfg["triangle"]["slots"]["telemach"] = json!("auto");
            ctx.cfg["prices"] = json!({"opus": [4.0, 20.0], "mimo": [9.0, 30.0]});
            assert_eq!(model(&ctx), "claude-haiku-5-5", "a dearer weak model is no saving");
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_claude_head_starts_an_agent_on_another_provider_by_name() {
        let (mut ctx, dir) = opus_ctx("agent");
        let ask = |ctx: &Ctx| crate::agents::agent_model(ctx, "deepseek:deepseek-chat");
        assert!(ask(&ctx).unwrap_err().contains("has no key"));
        with_key("deepseek", || {
            let m = ask(&ctx).unwrap();
            assert_eq!((m["model"].as_str(), m["base_url"].as_str()), (Some("deepseek-chat"), Some("https://api.deepseek.com")));
            ctx.cfg["triangle"]["cross_provider"] = json!(false);
            assert!(ask(&ctx).unwrap_err().contains("cross_provider"));
        });
        // The id of a slot keeps the provider of the slot instead of moving to the Claude address.
        ctx.cfg["weak"] = json!({"kind": "openai", "base_url": "https://api.deepseek.com", "model": "deepseek-chat", "api_key_env": "DEEPSEEK_API_KEY"});
        assert_eq!(crate::agents::agent_model(&ctx, "deepseek-chat").unwrap()["base_url"], json!("https://api.deepseek.com"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_fallback_stays_strictly_on_selected_provider() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-prov-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        std::fs::create_dir_all(&root).unwrap();
        let mut ctx = crate::config::load(&root);

        // Configure Anthropic as `main`, while `weak` points to OpenCode -> MUST NOT leak OpenCode!
        ctx.cfg["main"] = json!({
            "kind": "anthropic",
            "base_url": "https://api.anthropic.com",
            "model": "claude-sonnet-5-5",
            "api_key_env": "ANTHROPIC_API_KEY",
        });
        ctx.cfg["weak"] = json!({
            "kind": "openai",
            "base_url": "https://opencode.ai/zen/go/v1",
            "model": "muse-spark-1.3-contributor",
            "api_key_env": "OPENCODE_API_KEY",
        });

        let st = probe_local_specialists_with(&ctx, |_| false);
        assert_eq!(st.provider_name, "Anthropic API");
        assert_eq!(st.telemach_cloud_model, "claude-haiku-5-5");
        assert_eq!(st.nostos_cloud_model, "claude-haiku-5-5");
        assert_eq!(st.telemach_cloud_cfg["kind"], json!("anthropic"));
        assert_eq!(st.nostos_cloud_cfg["api_key_env"], json!("ANTHROPIC_API_KEY"));

        // Configure OpenCode as `main` with same-provider `weak`
        ctx.cfg["main"] = json!({
            "kind": "openai",
            "base_url": "https://opencode.ai/zen/go/v1",
            "model": "deepseek-v4.1-flash",
            "api_key_env": "OPENCODE_API_KEY",
        });
        let st_oc = probe_local_specialists_with(&ctx, |_| false);
        assert_eq!(st_oc.provider_name, "OpenCode Go");
        assert_eq!(st_oc.telemach_cloud_model, "qwen3.8-flash");
        assert_eq!(st_oc.nostos_cloud_model, "muse-spark-1.3-contributor");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn routes_pure_read_and_explanation_away_from_coding_edit() {
        let explain = decide_route(
            "Erkläre mir was die Funktion parse_port in router.rs macht",
            status(true, true, false),
        );
        assert_eq!(explain.intent, TaskIntent::ChatOrReasoning);
        assert_eq!(explain.target, TriangleDispatchTarget::MainModel);

        let read_file = decide_route("Lese datei core/src/lib.rs bitte", status(true, true, false));
        assert_eq!(read_file.intent, TaskIntent::ToolCalling);
        assert_eq!(read_file.target, TriangleDispatchTarget::NostosToolCalling);
    }

    #[test]
    fn probe_ignores_ollama_11434_unless_explicitly_configured() {
        let dir = std::env::temp_dir().join(format!("penelope-tri-router-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        std::fs::create_dir_all(&root).unwrap();
        let mut ctx = crate::config::load(&root);

        let st = probe_local_specialists_with(&ctx, |addr| addr == "127.0.0.1:11434");
        assert!(!st.telemach_online);
        assert!(!st.nostos_online);
        assert!(!st.utis_online);

        ctx.cfg["triangle"]["slots"]["nostos"] = json!({
            "kind": "openai",
            "base_url": "http://127.0.0.1:11434/v1",
            "model": "nostos-ollama",
            "api_key": "local",
        });
        let st2 = probe_local_specialists_with(&ctx, |addr| addr == "127.0.0.1:11434");
        assert!(!st2.telemach_online);
        assert!(st2.nostos_online);
        assert_eq!(st2.nostos_cfg.unwrap()["model"], "nostos-ollama");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_tool_calling_intents_wire_active_nostos_when_online() {
        let edit = decide_route(
            "Fixe den Bug in core/src/router.rs und erweitere die Funktion parse_port",
            status(true, true, false),
        );
        assert_eq!(edit.target, TriangleDispatchTarget::OrchestratorWithTelemachTool);
        assert_eq!(edit.active_nostos_cfg.as_ref().unwrap()["model"], json!("nostos"));

        let chat = decide_route(
            "Erkläre mir was die Funktion parse_port in router.rs macht",
            status(true, true, false),
        );
        assert_eq!(chat.target, TriangleDispatchTarget::MainModel);
        assert_eq!(chat.active_nostos_cfg.as_ref().unwrap()["model"], json!("nostos"));

        let edit_offline = decide_route(
            "Fixe den Bug in core/src/router.rs",
            status(true, false, false),
        );
        assert!(edit_offline.active_nostos_cfg.is_none());
    }

    #[test]
    fn local_both_uses_the_local_workers_and_logs_every_fallback() {
        let dir = std::env::temp_dir().join(format!("penelope-local-both-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        let build = "Baue ein neues Python-Projekt mit den Dateien a.py, b.py und c.py samt Tests";
        let log = ctx.root.join("triangle/fallback.log");
        ctx.cfg["triangle"]["worker_mode"] = json!("local_both");
        let mode = worker_mode_from_ctx(&ctx);
        assert_eq!(mode, TriangleWorkerMode::LocalBoth);
        // Both answer: the work stays on this PC, for the lead route and for a direct build.
        let on = probe_local_specialists_with(&ctx, |_| true);
        assert!(missing_local(mode, &on).is_empty());
        let d = decide_route_with_mode(build, on.clone(), mode);
        assert!(!d.using_cloud_fallback && d.active_telemach_cfg.is_some(), "{:?}", d);
        assert!(note_cloud_fallback(&ctx, &on, "telemach", "x").is_none() && !log.exists());
        // None answers: the fallback is explicit, named and in the log.
        let off = probe_local_specialists_with(&ctx, |_| false);
        assert_eq!(missing_local(mode, &off), ["telemach", "nostos"]);
        let d = decide_route_with_mode(build, off.clone(), mode);
        assert_eq!(d.downgraded_from.as_deref(), Some("telemach"));
        let line = note_cloud_fallback(&ctx, &off, "telemach", "deepseek-v4.1-flash").unwrap();
        assert!(line.contains("local_both") && line.contains("telemach") && line.contains("deepseek-v4.1-flash"), "{}", line);
        assert!(std::fs::read_to_string(&log).unwrap().trim_end().ends_with(&line));
        // The other modes did not ask for a local Telemach, so nothing is a fallback there.
        for mode in ["ask", "nostos_only", "cloud_provider"] {
            ctx.cfg["triangle"]["worker_mode"] = json!(mode);
            assert!(note_cloud_fallback(&ctx, &off, "telemach", "x").is_none(), "{}", mode);
        }
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_local_specialists_caches_for_20s_ttl_and_refreshes_after_expiry() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = std::env::temp_dir().join(format!("penelope-tri-router-ttl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        std::fs::create_dir_all(&root).unwrap();
        let mut ctx = crate::config::load(&root);
        ctx.cfg["triangle"]["slots"]["nostos"] = json!("http://127.0.0.1:19435/v1");

        let calls = AtomicUsize::new(0);
        let t0 = std::time::Instant::now();
        let s1 = probe_local_specialists_cached_at_with(&ctx, t0, |addr| {
            calls.fetch_add(1, Ordering::SeqCst);
            addr == "127.0.0.1:19435"
        });
        assert!(s1.nostos_online);
        let after_first = calls.load(Ordering::SeqCst);
        assert_eq!(after_first, 3);

        // Within 20s TTL: cache hit -> zero additional probe calls
        let s2 = probe_local_specialists_cached_at_with(&ctx, t0 + std::time::Duration::from_secs(10), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert!(s2.nostos_online);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Past 20s TTL: cache expired -> re-probes
        let s3 = probe_local_specialists_cached_at_with(&ctx, t0 + std::time::Duration::from_secs(21), |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            false
        });
        assert!(!s3.nostos_online);
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expand_prompt_with_attachments_blocks_path_traversal_and_handles_utf8_truncation() {
        let dir = std::env::temp_dir().join(format!(
            "penelope-tri-router-attach-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let root = dir.join(".penelope");
        let pasted = root.join("pasted");
        let attachments = root.join("attachments");
        std::fs::create_dir_all(&pasted).unwrap();
        std::fs::create_dir_all(&attachments).unwrap();
        let ctx = crate::config::load(&root);

        std::fs::write(dir.join("secret.txt"), "TOP_SECRET_VALUE").unwrap();
        std::fs::write(pasted.join("note.txt"), "hello pasted note").unwrap();

        // 1. Valid pasted file expands cleanly
        let ok = expand_prompt_with_attachments(&ctx, "please read .penelope/pasted/note.txt");
        assert!(ok.contains("hello pasted note"), "{}", ok);

        // 2. `..` path traversal outside `.penelope/pasted` is rejected
        let trav = expand_prompt_with_attachments(&ctx, "read .penelope/pasted/../../secret.txt");
        assert!(!trav.contains("TOP_SECRET_VALUE"), "{}", trav);

        // 3. Symlink escape outside `.penelope/attachments` is rejected
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.txt"), attachments.join("escape.txt")).unwrap();
            let sym = expand_prompt_with_attachments(&ctx, "read .penelope/attachments/escape.txt");
            assert!(!sym.contains("TOP_SECRET_VALUE"), "{}", sym);
        }

        // 4. Multi-byte UTF-8 character straddling the 6144-byte cap is safely truncated instead of dropped
        let mut big = "a".repeat(6142);
        big.push('€'); // 3 bytes: occupies bytes 6142..6145, straddling 6144
        big.push_str("tail");
        std::fs::write(pasted.join("utf8_edge.txt"), big.as_bytes()).unwrap();
        let expanded = expand_prompt_with_attachments(&ctx, "inspect .penelope/pasted/utf8_edge.txt");
        assert!(expanded.contains(&"a".repeat(6142)), "valid UTF-8 prefix should not be dropped");
        assert!(!expanded.contains("tail"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
