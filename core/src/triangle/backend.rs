//! Live async-capable HTTP OpenAI/Anthropic inference backend for LTP v2 (`Laertes-Dreieck v3`).
//!
//! Connects stateless local specialists on `127.0.0.1` (`Utis`, `Telemach`, `Nostos`) with the
//! stateful `Orchestrator` and an optional pluggable `CloudWorker` (`cloud:fast`) for single-slot
//! escalations, with full support for assistant code prefill, stop sequences, temperature control,
//! and `finish_reason == "length"` auto-continuation.

use crate::config::Ctx;
use crate::triangle::protocol::{
    decode_latent_plug, encode_latent_plug, select_handoff_mode, DualModeHandoff,
    LatentPlugPayload,
};
use crate::triangle::roles::TriangleRole;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Read as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PLUG_NEG_CACHE_UNSUPPORTED_TTL: Duration = Duration::from_secs(60);
const PLUG_NEG_CACHE_TRANSPORT_TTL: Duration = Duration::from_secs(15);
const PLUG_NEG_CACHE_MAX_ENTRIES: usize = 64;

fn plug_neg_cache() -> &'static Mutex<HashMap<String, Instant>> {
    static PLUG_NEG_CACHE: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
    PLUG_NEG_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Clears the negative cache for `/v1/triangle/plug` endpoints (e.g. after starting a local model server).
pub fn clear_plug_neg_cache() {
    if let Ok(mut guard) = plug_neg_cache().lock() {
        guard.clear();
    }
}

fn plug_neg_cache_hit(endpoint: &str, now: Instant) -> bool {
    let Ok(mut guard) = plug_neg_cache().lock() else {
        return false;
    };
    if let Some(&expires_at) = guard.get(endpoint) {
        if now < expires_at {
            return true;
        }
        guard.remove(endpoint);
    }
    false
}

fn plug_neg_cache_record(endpoint: &str, now: Instant, ttl: Duration) {
    let Ok(mut guard) = plug_neg_cache().lock() else {
        return;
    };
    if guard.len() >= PLUG_NEG_CACHE_MAX_ENTRIES {
        guard.retain(|_, exp| now < *exp);
    }
    guard.insert(endpoint.to_string(), now + ttl);
}

fn plug_neg_cache_clear_entry(endpoint: &str) {
    if let Ok(mut guard) = plug_neg_cache().lock() {
        guard.remove(endpoint);
    }
}

fn plug_http_agent() -> &'static ureq::Agent {
    static PLUG_HTTP_AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    PLUG_HTTP_AGENT.get_or_init(|| {
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .timeout(Duration::from_secs(3))
            .build()
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".to_string(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub role: TriangleRole,
    pub system: String,
    pub messages: Vec<ChatMessage>,
    pub assistant_prefill: Option<String>,
    pub stop: Vec<String>,
    pub max_tokens: u32,
    pub temperature: f32,
    pub latent_plug_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompletionResponse {
    pub text: String,
    pub finish_reason: String,
    pub in_tokens: u64,
    pub out_tokens: u64,
    pub latency_ms: u64,
    pub is_local: bool,
}

pub trait LtpInferenceBackend: Send + Sync {
    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String>;

    fn role_is_local(&self, role: TriangleRole) -> bool {
        !matches!(role, TriangleRole::Orchestrator | TriangleRole::CloudWorker)
    }

    fn role_base_url(&self, _role: TriangleRole) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatentPlugHandoff {
    pub mode: DualModeHandoff,
    pub plug_id: Option<String>,
    pub fallback_reason: Option<String>,
}

fn normalize_plug_endpoint(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed).trim_end_matches('/');
    if root.is_empty() {
        return None;
    }
    Some(format!("{root}/v1/triangle/plug"))
}

/// Attempts a live white-box `LPLG` latent plug handoff (`POST {base}/v1/triangle/plug`) when both
/// `from_role` and `to_role` are local, falling back gracefully to `HybridLtpV2PreWarm` on remote
/// hops, HTTP 404, or unavailable local plug endpoints.
pub fn perform_latent_plug_handoff(
    backend: &dyn LtpInferenceBackend,
    from_role: TriangleRole,
    to_role: TriangleRole,
    payload: &LatentPlugPayload,
    urgent: bool,
) -> LatentPlugHandoff {
    let from_local = backend.role_is_local(from_role);
    let to_local = backend.role_is_local(to_role);
    let mode = select_handoff_mode(from_local, to_local);
    if mode != DualModeHandoff::WhiteBoxLatentPlug {
        return LatentPlugHandoff {
            mode,
            plug_id: None,
            fallback_reason: Some("remote_hop".to_string()),
        };
    }

    let frame = match encode_latent_plug(payload, urgent) {
        Ok(f) => f,
        Err(e) => {
            return LatentPlugHandoff {
                mode: DualModeHandoff::HybridLtpV2PreWarm,
                plug_id: None,
                fallback_reason: Some(format!("lplg_encode_error: {e}")),
            };
        }
    };

    let Some(endpoint) = backend
        .role_base_url(to_role)
        .as_deref()
        .and_then(normalize_plug_endpoint)
    else {
        return LatentPlugHandoff {
            mode: DualModeHandoff::HybridLtpV2PreWarm,
            plug_id: None,
            fallback_reason: Some("missing_local_base_url".to_string()),
        };
    };

    if plug_neg_cache_hit(&endpoint, Instant::now()) {
        return LatentPlugHandoff {
            mode: DualModeHandoff::HybridLtpV2PreWarm,
            plug_id: None,
            fallback_reason: Some("plug_neg_cached".to_string()),
        };
    }

    let mut req = plug_http_agent()
        .post(&endpoint)
        .set("Content-Type", "application/octet-stream");
    if let Ok(tok) = std::env::var("LAERTES_LOCAL_TOKEN") {
        let tok = tok.trim();
        if !tok.is_empty() {
            req = req.set("Authorization", &format!("Bearer {tok}"));
        }
    }

    match req.send_bytes(&frame) {
        Ok(resp) => {
            let mut body = Vec::new();
            let _ = resp.into_reader().take(256 * 1024).read_to_end(&mut body);
            let plug_id = serde_json::from_slice::<Value>(&body)
                .ok()
                .and_then(|v| {
                    v["plug_id"]
                        .as_str()
                        .or_else(|| v["latent_handle"].as_str())
                        .or_else(|| v["handle"].as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    decode_latent_plug(&body)
                        .ok()
                        .map(|_| format!("lplg:{}", &crate::brief::sha256_hex(&body)[..16]))
                });
            match plug_id {
                Some(id) => {
                    plug_neg_cache_clear_entry(&endpoint);
                    LatentPlugHandoff {
                        mode: DualModeHandoff::WhiteBoxLatentPlug,
                        plug_id: Some(id),
                        fallback_reason: None,
                    }
                }
                None => LatentPlugHandoff {
                    mode: DualModeHandoff::HybridLtpV2PreWarm,
                    plug_id: None,
                    fallback_reason: Some("missing_plug_id_in_response".to_string()),
                },
            }
        }
        Err(ureq::Error::Status(code, _)) => {
            if matches!(code, 404 | 405 | 501) {
                plug_neg_cache_record(&endpoint, Instant::now(), PLUG_NEG_CACHE_UNSUPPORTED_TTL);
            }
            LatentPlugHandoff {
                mode: DualModeHandoff::HybridLtpV2PreWarm,
                plug_id: None,
                fallback_reason: Some(format!("http_{code}")),
            }
        }
        Err(ureq::Error::Transport(e)) => {
            plug_neg_cache_record(&endpoint, Instant::now(), PLUG_NEG_CACHE_TRANSPORT_TTL);
            LatentPlugHandoff {
                mode: DualModeHandoff::HybridLtpV2PreWarm,
                plug_id: None,
                fallback_reason: Some(format!("transport_unavailable: {e}")),
            }
        }
    }
}

pub fn probe_tcp_ready(host_port: &str) -> bool {
    let Ok(addr) = host_port.parse::<SocketAddr>() else {
        return false;
    };
    TcpStream::connect_timeout(&addr, Duration::from_millis(180)).is_ok()
}

/// The host of a URL when it is this machine, lowercased as written: localhost and any `*.localhost` (RFC 6761),
/// 127.0.0.0/8, 0.0.0.0 and [::1]. The host is parsed: `https://nostos.localhost.example.com` or `?next=localhost`
/// is not local.
pub fn loopback_host(url: &str) -> Option<String> {
    let low = url.trim().to_ascii_lowercase();
    let rest = low.split_once("://").map(|(_, r)| r).unwrap_or(&low);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let host = if authority.starts_with('[') {
        authority.split(']').next().map(|h| format!("{}]", h)).unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or("").to_string()
    };
    let local = host == "localhost"
        || host.ends_with(".localhost")
        || host == "[::1]"
        || host.parse::<std::net::Ipv4Addr>().map(|ip| ip.is_loopback() || ip.is_unspecified()).unwrap_or(false);
    local.then_some(host)
}

pub fn is_local_model_cfg(cfg: &Value) -> bool {
    let url = cfg["base_url"].as_str().unwrap_or("");
    let kind = cfg["kind"].as_str().unwrap_or("");
    // Ollama counts as local on any address: it runs on the person's own hardware, also on another machine in the LAN.
    kind.eq_ignore_ascii_case("ollama") || loopback_host(url).is_some()
}

pub fn local_spec_cfg(port: u16, role: TriangleRole) -> Value {
    json!({
        "slot": role.default_slot(),
        "kind": "openai",
        "base_url": format!("http://127.0.0.1:{}/v1", port),
        "model": role.as_str(),
        "api_key_env": "LAERTES_LOCAL_TOKEN",
    })
}

fn is_loopback_http_url(url: &str) -> bool {
    let trimmed = url.trim().to_ascii_lowercase();
    [
        "http://127.0.0.1:",
        "http://127.0.0.1/",
        "http://localhost:",
        "http://localhost/",
        "http://[::1]:",
        "http://[::1]/",
    ]
    .iter()
    .any(|prefix| trimmed.starts_with(prefix))
}

fn has_usable_http_model(cfg: &Value) -> bool {
    cfg["model"]
        .as_str()
        .map(|m| !m.trim().is_empty())
        .unwrap_or(false)
        && cfg["kind"]
            .as_str()
            .map(|k| !k.eq_ignore_ascii_case("claude-cli"))
            .unwrap_or(true)
}

fn has_usable_model(cfg: &Value) -> bool {
    cfg["model"]
        .as_str()
        .map(|m| !m.trim().is_empty())
        .unwrap_or(false)
}

fn same_provider(a: &Value, b: &Value) -> bool {
    match (crate::providers::of(a), crate::providers::of(b)) {
        (Some(pa), Some(pb)) => pa.name == pb.name,
        _ => {
            let ka = crate::llm::kind_of(a);
            let kb = crate::llm::kind_of(b);
            let ba = a["base_url"].as_str().unwrap_or("").trim().trim_end_matches('/');
            let bb = b["base_url"].as_str().unwrap_or("").trim().trim_end_matches('/');
            !ka.is_empty() && ka == kb && ba == bb
        }
    }
}

pub fn active_provider_label(ctx: &Ctx) -> String {
    if let Some(p) = crate::providers::of(&ctx.cfg["main"]) {
        return p.label.to_string();
    }
    let url = ctx.cfg["main"]["base_url"].as_str().unwrap_or("").trim();
    if !url.is_empty() {
        return url
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or(url)
            .to_string();
    }
    crate::llm::kind_of(&ctx.cfg["main"]).to_string()
}

fn apply_low_effort(cfg: &mut Value, prov_name: &str) {
    let model = cfg["model"].as_str().unwrap_or("").to_string();
    if prov_name.is_empty() || crate::providers::supports_effort(prov_name, &model) {
        cfg["effort"] = json!("low");
    } else if let Some(obj) = cfg.as_object_mut() {
        obj.remove("effort");
    }
}

/// True when a Triangle worker may run on another provider than the main model. `triangle.cross_provider` is "auto"
/// (default), true or false. The privacy mode (`privacy: "pii"`) keeps every text on the provider of the main model.
pub fn cross_provider_enabled(ctx: &Ctx) -> bool {
    let off = match &ctx.cfg["triangle"]["cross_provider"] {
        Value::Bool(b) => !b,
        Value::String(s) => matches!(s.trim().to_ascii_lowercase().as_str(), "false" | "off" | "no" | "never"),
        _ => false,
    };
    !off && ctx.cfg["privacy"].as_str() != Some("pii")
}

#[cfg(test)]
thread_local! {
    /// Providers a test treats as signed in. The environment is shared by all test threads, this is not.
    pub(crate) static TEST_KEYS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// True when a provider has a key now, or the Claude command its own login.
pub(crate) fn provider_ready(p: &crate::providers::Provider) -> bool {
    #[cfg(test)]
    if TEST_KEYS.with(|k| k.borrow().contains(&p.name)) {
        return true;
    }
    crate::providers::connected(p)
}

/// True when a request with this setting has a key now.
fn has_credentials(cfg: &Value) -> bool {
    match crate::providers::of(cfg) {
        Some(p) => provider_ready(p),
        None => !crate::providers::key(cfg).is_empty(),
    }
}

/// The setting of a model id from a slot that belongs to another connected provider than `main_provider`: the weak
/// model, or an entry of a provider's model list. None when the main provider knows the id, or nobody does.
fn foreign_slot_model(ctx: &Ctx, main_provider: &str, id: &str) -> Option<Value> {
    let roots = [ctx.root.clone(), crate::platform::penelope_home()];
    let claude_name = |p: &str| matches!(p, "claude-cli" | "anthropic") && (id.starts_with("claude-") || matches!(id, "haiku" | "sonnet" | "opus" | "fable"));
    if claude_name(main_provider) || crate::providers::model_known(main_provider, id, &roots) {
        return None;
    }
    let weak = &ctx.cfg["weak"];
    if weak["model"].as_str() == Some(id) && has_credentials(weak) {
        return Some(weak.clone());
    }
    crate::providers::TABLE
        .iter()
        .filter(|p| p.name != main_provider && provider_ready(p) && (claude_name(p.name) || crate::providers::model_known(p.name, id, &roots)))
        .find_map(|p| crate::providers::setting(p, Some(id), None, None).ok())
}

/// Fast coder models a provider is known to serve, in the order that breaks a tie. A model without a list price is not
/// chosen on its own: nobody could say that it saves money. The person can still set it as the weak model or in a slot.
const CHEAP_WORKERS: &[(&str, &str)] = &[
    ("deepseek", "deepseek-chat"),
    ("opencode", "deepseek-v4.1-flash"),
    ("alibaba-token-plan", "qwen3.8-flash"),
    ("alibaba-coding-plan", "qwen3.8-flash"),
];

/// The cheapest worker of the other providers that have a key, by the prices in the settings.
fn cheapest_cloud_worker(ctx: &Ctx, main_provider: &str) -> Option<Value> {
    let roots = [ctx.root.clone(), crate::platform::penelope_home()];
    let mut best: Option<(f64, Value)> = None;
    for (name, model) in CHEAP_WORKERS {
        let Some(p) = crate::providers::get(name).filter(|p| p.name != main_provider && provider_ready(p)) else { continue };
        // The plans of Alibaba serve different lists; the model must be in the list that was fetched.
        if name.starts_with("alibaba") && !crate::providers::model_known(name, model, &roots) {
            continue;
        }
        let Some((i, o)) = crate::cost::price(ctx, model) else { continue };
        let Ok(cfg) = crate::providers::setting(p, Some(model), None, None) else { continue };
        if best.as_ref().map(|(b, _)| i + o < *b).unwrap_or(true) {
            best = Some((i + o, cfg));
        }
    }
    best.map(|(_, cfg)| cfg)
}

pub fn provider_fallback_model(ctx: &Ctx, role: TriangleRole) -> Value {
    let key = role.as_str();
    let slot_val = &ctx.cfg["triangle"]["slots"][key];
    if slot_val.is_object() && !is_local_model_cfg(slot_val) && has_usable_model(slot_val) {
        let mut out = slot_val.clone();
        out["slot"] = json!(role.default_slot());
        return out;
    }

    let main = &ctx.cfg["main"];
    let weak = &ctx.cfg["weak"];
    let prov_name = crate::providers::of(main).map(|p| p.name).unwrap_or("");
    let cross = cross_provider_enabled(ctx);
    // A worker of another provider, with the effort that provider accepts.
    let foreign = |mut out: Value| {
        let name = crate::providers::of(&out).map(|p| p.name).unwrap_or("");
        apply_low_effort(&mut out, name);
        out["slot"] = json!(role.default_slot());
        out
    };
    let mut cfg = if main.is_object() {
        main.clone()
    } else {
        json!({})
    };

    if let Some(spec) = slot_val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if spec != "auto"
            && spec != "fast"
            && spec != "cloud:fast"
            && !spec.starts_with("local:")
            && !spec.starts_with("http://")
            && !spec.starts_with("https://")
        {
            // The settings screen lists the models of every connected provider and stores the bare id.
            if cross {
                if let Some(found) = foreign_slot_model(ctx, prov_name, spec) {
                    return foreign(found);
                }
            }
            cfg["model"] = json!(spec);
            apply_low_effort(&mut cfg, prov_name);
            cfg["slot"] = json!(role.default_slot());
            return cfg;
        }
    }

    let weak_same = same_provider(main, weak) && has_usable_model(weak);
    if cross {
        let main_model = main["model"].as_str().unwrap_or("");
        let saves = |m: &Value| crate::triangle::router::cloud_worker_worth_routing(ctx, main_model, m["model"].as_str().unwrap_or(""));
        let weak_other = !weak_same && has_usable_model(weak) && !is_local_model_cfg(weak);
        if weak_other && has_credentials(weak) && saves(weak) {
            return foreign(weak.clone());
        }
        // A helper the person chose on an HTTP provider stays. The Claude providers have no such choice here: their
        // worker is always Haiku, and `claude -p` starts a process for every call.
        if !(weak_same && !matches!(prov_name, "claude-cli" | "anthropic")) {
            if let Some(found) = cheapest_cloud_worker(ctx, prov_name).filter(saves) {
                return foreign(found);
            }
        }
    }
    match prov_name {
        "opencode" => {
            if role == TriangleRole::Telemach {
                let model = if main["model"].as_str() == Some("qwen3.8-flash") {
                    "mimo-v2.6-flash"
                } else {
                    "qwen3.8-flash"
                };
                cfg["model"] = json!(model);
            } else if weak_same {
                cfg = weak.clone();
            } else {
                cfg["model"] = json!("mimo-v2.6-flash");
            }
        }
        "anthropic" => {
            cfg["model"] = json!("claude-haiku-5-5");
        }
        "claude-cli" => {
            cfg["model"] = json!("haiku");
        }
        "openai" => {
            if weak_same {
                cfg = weak.clone();
            } else {
                cfg["model"] = json!("gpt-4o-mini");
            }
        }
        "deepseek" => {
            if weak_same {
                cfg = weak.clone();
            } else {
                cfg["model"] = json!("deepseek-chat");
            }
        }
        "gemini" => {
            if weak_same {
                cfg = weak.clone();
            } else {
                cfg["model"] = json!("gemini-4-argon");
            }
        }
        "mistral" => {
            cfg["model"] = json!(if role == TriangleRole::Telemach {
                "codestral-latest"
            } else {
                "mistral-small-latest"
            });
        }
        _ => {
            if weak_same {
                cfg = weak.clone();
            }
        }
    }

    apply_low_effort(&mut cfg, prov_name);
    cfg["slot"] = json!(role.default_slot());
    cfg
}

pub fn resolve_triangle_role_model(ctx: &Ctx, role: TriangleRole) -> Value {
    let mut cfg = role_model(ctx, role);
    if cfg.is_object() && !is_local_model_cfg(&cfg) {
        if let Some(level) = chosen_effort(ctx, role, &cfg) {
            cfg["effort"] = json!(level); // the first pipeline sends the setting as it is
            cfg["chosen_effort"] = json!(level);
        }
    }
    cfg
}

/// The level the person chose for a role in `triangle.efforts.<role>`, as the model of the role takes it. It lives apart
/// from the slot, so it stays when the slot follows the main model or gets another one.
fn chosen_effort(ctx: &Ctx, role: TriangleRole, cfg: &Value) -> Option<String> {
    let level = ctx.cfg["triangle"]["efforts"][role.as_str()].as_str().map(str::trim).filter(|l| !l.is_empty())?;
    let provider = match crate::llm::kind_of(cfg) {
        kind @ ("claude-cli" | "anthropic") => kind,
        _ => crate::providers::of(cfg).map(|p| p.name).unwrap_or(""),
    };
    Some(crate::providers::nearest_effort(provider, cfg["model"].as_str().unwrap_or(""), level).to_string())
}

/// The setting one call runs on. Without a chosen level a cloud role thinks on `low`: hidden reasoning counts against
/// `max_tokens`, and a deep one left no room for the answer (`finish=length`, empty text). A chosen level brings the
/// room for its reasoning along; the limit costs nothing while it is not used.
fn call_setting(mut cfg: Value, is_local: bool, max_tokens: u32) -> Value {
    let mut room = 0;
    if let Some(obj) = cfg.as_object_mut() {
        obj.remove("reasoning_effort");
        let chosen = obj.remove("chosen_effort").and_then(|v| v.as_str().map(str::to_string));
        if is_local {
            obj.remove("effort");
        } else {
            let level = chosen.unwrap_or_else(|| "low".to_string());
            room = match level.as_str() { "medium" => 4_096, "high" => 8_192, "xhigh" | "max" => 16_384, _ => 0 };
            obj.insert("effort".to_string(), json!(level));
        }
    }
    if max_tokens > 0 {
        cfg["max_tokens"] = json!(max_tokens + room);
    }
    cfg
}

fn role_model(ctx: &Ctx, role: TriangleRole) -> Value {
    // The same parser as the router, so the aliases (cloud, provider, nostos, local, both) mean the same in both places.
    let worker_mode = crate::triangle::router::worker_mode_from_ctx(ctx);
    if worker_mode == crate::triangle::router::TriangleWorkerMode::CloudProvider
        && matches!(role, TriangleRole::Telemach | TriangleRole::Nostos)
    {
        return provider_fallback_model(ctx, role);
    }
    if worker_mode == crate::triangle::router::TriangleWorkerMode::NostosOnly && role == TriangleRole::Telemach {
        return provider_fallback_model(ctx, TriangleRole::Telemach);
    }

    let key = role.as_str();
    let slot_val = if !ctx.cfg["triangle"]["slots"][key].is_null() {
        &ctx.cfg["triangle"]["slots"][key]
    } else if role == TriangleRole::CloudWorker {
        &ctx.cfg["triangle"]["slots"]["cloud-worker"]
    } else {
        &Value::Null
    };

    // 1. Explicit full endpoint object in config
    if slot_val.is_object()
        && slot_val["model"]
            .as_str()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    {
        return slot_val.clone();
    }

    let spec = slot_val
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if role == TriangleRole::Orchestrator {
                ctx.cfg["roles"]["deep"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
            } else {
                None
            }
        })
        .unwrap_or_else(|| role.default_slot())
        .trim()
        .to_string();

    if role == TriangleRole::Orchestrator {
        if spec == "deep" || spec == "auto" {
            if has_usable_http_model(&ctx.cfg["roles"]["deep"]) {
                return ctx.cfg["roles"]["deep"].clone();
            }
            return ctx.cfg["main"].clone();
        }
        let mut head = ctx.cfg["main"].clone();
        head["model"] = json!(spec);
        return head;
    }

    if role == TriangleRole::CloudWorker {
        if spec == "cloud:fast" || spec == "auto" || spec == "fast" {
            if has_usable_http_model(&ctx.cfg["weak"]) && !is_local_model_cfg(&ctx.cfg["weak"]) {
                return ctx.cfg["weak"].clone();
            }
            return ctx.cfg["main"].clone();
        }
        if spec.starts_with("http://") || spec.starts_with("https://") {
            let mut cfg = ctx.cfg["main"].clone();
            cfg["kind"] = json!("openai");
            cfg["base_url"] = json!(spec);
            return cfg;
        }
        let mut cfg = if has_usable_http_model(&ctx.cfg["weak"]) {
            ctx.cfg["weak"].clone()
        } else {
            ctx.cfg["main"].clone()
        };
        cfg["model"] = json!(spec);
        return cfg;
    }

    // Worker roles (`Utis`, `Telemach`, `Nostos`): dedicated local port probe -> selected provider's fallback
    if spec == "auto" || spec.starts_with("local:") {
        let port = match role {
            TriangleRole::Telemach => 11436,
            TriangleRole::Nostos => 11435,
            TriangleRole::Utis => 11437,
            _ => 11435,
        };
        if probe_tcp_ready(&format!("127.0.0.1:{port}")) {
            return local_spec_cfg(port, role);
        }
        return provider_fallback_model(ctx, role);
    }

    if spec.starts_with("http://") || spec.starts_with("https://") {
        let mut cfg = local_spec_cfg(11435, role);
        cfg["base_url"] = json!(spec);
        return cfg;
    }

    provider_fallback_model(ctx, role)
}

/// Real HTTP OpenAI/Anthropic inference backend for LTP v2 role execution.
#[derive(Debug, Clone)]
pub struct HttpOpenAiBackend {
    pub utis_model: Value,
    pub orchestrator_model: Value,
    pub telemach_model: Value,
    pub nostos_model: Value,
    pub cloud_worker_model: Value,
}

impl HttpOpenAiBackend {
    pub fn from_ctx(ctx: &Ctx) -> Self {
        Self {
            utis_model: resolve_triangle_role_model(ctx, TriangleRole::Utis),
            orchestrator_model: resolve_triangle_role_model(ctx, TriangleRole::Orchestrator),
            telemach_model: resolve_triangle_role_model(ctx, TriangleRole::Telemach),
            nostos_model: resolve_triangle_role_model(ctx, TriangleRole::Nostos),
            cloud_worker_model: resolve_triangle_role_model(ctx, TriangleRole::CloudWorker),
        }
    }

    pub fn model_for(&self, role: TriangleRole) -> &Value {
        match role {
            TriangleRole::Utis => &self.utis_model,
            TriangleRole::Orchestrator => &self.orchestrator_model,
            TriangleRole::Telemach => &self.telemach_model,
            TriangleRole::Nostos => &self.nostos_model,
            TriangleRole::CloudWorker => &self.cloud_worker_model,
        }
    }
}

impl LtpInferenceBackend for HttpOpenAiBackend {
    fn role_is_local(&self, role: TriangleRole) -> bool {
        is_local_model_cfg(self.model_for(role))
    }

    fn role_base_url(&self, role: TriangleRole) -> Option<String> {
        self.model_for(role)["base_url"]
            .as_str()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
    }

    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
        let is_local = is_local_model_cfg(self.model_for(req.role));
        let mut cfg = call_setting(self.model_for(req.role).clone(), is_local, req.max_tokens);
        if is_local {
            let base = cfg["base_url"].as_str().unwrap_or("");
            let env_missing = cfg["api_key_env"].as_str().unwrap_or("").trim().is_empty();
            if env_missing
                && is_loopback_http_url(base)
                && std::env::var("LAERTES_LOCAL_TOKEN")
                    .ok()
                    .map(|v| !v.trim().is_empty())
                    .unwrap_or(false)
            {
                cfg["api_key_env"] = json!("LAERTES_LOCAL_TOKEN");
            }
            if let Some(plug_id) = req.latent_plug_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                cfg["latent_plug_id"] = json!(plug_id);
                if !cfg["headers"].is_object() {
                    cfg["headers"] = json!({});
                }
                cfg["headers"]["X-Laertes-Latent-Plug"] = json!(plug_id);
            }
        }
        let is_anthropic = crate::llm::kind_of(&cfg) == "anthropic";
        if req.temperature.is_finite() && req.temperature >= 0.0 {
            cfg["temperature"] = json!(req.temperature);
        }
        if !req.stop.is_empty() && (is_local || is_anthropic) {
            cfg["stop"] = json!(req.stop);
        }
        let mut history: Vec<Value> = req
            .messages
            .iter()
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();

        if let Some(prefill) = req.assistant_prefill.as_deref().filter(|p| !p.is_empty()) {
            if is_local || is_anthropic {
                history.push(json!({ "role": "assistant", "content": prefill }));
            } else if let Some(last_user) = history.iter_mut().rev().find(|m| m["role"] == "user") {
                let prev = last_user["content"].as_str().unwrap_or("");
                last_user["content"] = json!(format!(
                    "{prev}\n\nContinue immediately after this exact code prefix without repeating it:\n{prefill}"
                ));
            } else {
                history.push(crate::llm::user_message(&format!(
                    "Continue immediately after this exact code prefix:\n{prefill}"
                )));
            }
        }

        let started = Instant::now();
        if crate::llm::kind_of(&cfg) == "claude-cli" {
            return complete_via_claude_cli(&cfg, &req.system, &history, started);
        }
        let reply = crate::llm::chat(&cfg, &req.system, &history, &[])?;
        let latency_ms = started.elapsed().as_millis() as u64;
        if !is_local {
            let model = reply.served_model.clone().unwrap_or_else(|| cfg["model"].as_str().unwrap_or("").to_string());
            let usage = crate::llm::Usage {
                tokens_in: reply.tokens_in,
                cache_read_in: reply.cache_read_in,
                cache_write_in: reply.cache_write_in,
                cache_read_half: crate::llm::model_uses_half_cache_rate(&cfg),
                ..Default::default()
            };
            note_http_usage(&model, reply.tokens_in, usage.billed_in(), reply.tokens_out, reply.cached);
        }
        let finish_reason = if reply.stop.trim().is_empty() {
            "stop".to_string()
        } else {
            reply.stop
        };

        Ok(CompletionResponse {
            text: reply.text,
            finish_reason,
            in_tokens: reply.tokens_in,
            out_tokens: reply.tokens_out,
            latency_ms,
            is_local,
        })
    }
}

/// Usage of Triangle calls that went through the claude command, per model: input with cache writes, output, cache
/// reads. The claude command reports cache reads apart from `input_tokens`; they cost a tenth of an input token, so the
/// caller books them with `cost::record_cached` under the model that spent them. Triangle metrics see input and output.
static CLAUDE_CLI_USAGE: std::sync::Mutex<std::collections::BTreeMap<String, [u64; 3]>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Usage of Triangle calls to an HTTP provider, per model: raw input, input as billed, output, cached input. A worker
/// of another provider than the main model has its own price, so it is booked under its own name.
static HTTP_USAGE: std::sync::Mutex<std::collections::BTreeMap<String, [u64; 4]>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// The build the calls of a thread belong to: its project, role and run.
#[derive(Clone)]
pub(crate) struct BillTo {
    pub ctx: Ctx,
    pub role: &'static str,
    pub run: String,
}

thread_local! {
    static BILL_TO: std::cell::RefCell<Option<BillTo>> = const { std::cell::RefCell::new(None) };
}

/// For the thread of one racing model. Its usage is booked the moment it arrives, also when the build is over by then.
pub(crate) fn bill_this_thread(to: BillTo) {
    BILL_TO.with(|b| *b.borrow_mut() = Some(to));
}

/// True when this thread names its build and the usage is booked there.
fn booked_at_once(model: &str, input: u64, output: u64, cached: u64, cache_read: u64) -> bool {
    let Some(to) = BILL_TO.with(|b| b.borrow().clone()) else { return false };
    crate::ask::with_origin(&to.run, || crate::cost::record_cached(&to.ctx, to.role, model, input, output, cached, cache_read));
    true
}

pub(crate) fn note_http_usage(model: &str, raw_in: u64, billed_in: u64, output: u64, cached: u64) {
    if booked_at_once(model, billed_in, output, cached, 0) {
        return;
    }
    let mut map = HTTP_USAGE.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.entry(model.to_string()).or_insert([0; 4]);
    for (slot, n) in e.iter_mut().zip([raw_in, billed_in, output, cached]) {
        *slot += n;
    }
}

/// Takes the claude command usage collected since the last call. Parallel Triangle runs in one process share it.
pub fn take_claude_cli_usage() -> Vec<(String, [u64; 3])> {
    let mut map = CLAUDE_CLI_USAGE.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *map).into_iter().collect()
}

/// Books the usage of the claude command and of the HTTP providers collected since the last take, each model at its own
/// price, under `role`. Returns input (with cache writes) and output summed over the models, and the euro they cost.
pub fn book_claude_cli_usage(ctx: &Ctx, role: &str) -> (u64, u64, f64) {
    let before = crate::cost::total_eur(ctx);
    let (mut cin, mut cout) = (0u64, 0u64);
    for (model, [i, o, r]) in take_claude_cli_usage() {
        crate::cost::record_cached(ctx, role, &model, i, o, 0, r);
        cin += i;
        cout += o;
    }
    let http = std::mem::take(&mut *HTTP_USAGE.lock().unwrap_or_else(|e| e.into_inner()));
    for (model, [raw, billed, out, cached]) in http {
        crate::cost::record_cached(ctx, role, &model, billed, out, cached, 0);
        cin += raw;
        cout += out;
    }
    (cin, cout, (crate::cost::total_eur(ctx) - before).max(0.0))
}

/// Books one Triangle run: every call per model, and cloud tokens of the run that no call reported under `model`. Returns the cloud input and output of the run and the euro booked for it.
pub fn book_triangle_metrics(ctx: &Ctx, role: &str, model: &str, m: &crate::triangle::metrics::TriangleMetrics) -> (u64, u64, f64) {
    let (cli_in, cli_out, cli_eur) = book_claude_cli_usage(ctx, role);
    let (m_in, m_out) = if m.cloud_in_tokens + m.cloud_out_tokens > 0 { (m.cloud_in_tokens, m.cloud_out_tokens) } else { (m.cloud_tokens_used, 0) };
    let (rest_in, rest_out) = (m_in.saturating_sub(cli_in), m_out.saturating_sub(cli_out));
    let before = crate::cost::total_eur(ctx);
    crate::cost::record(ctx, role, model, rest_in, rest_out);
    let rest_eur = (crate::cost::total_eur(ctx) - before).max(0.0);
    (m_in.max(cli_in), m_out.max(cli_out), cli_eur + rest_eur)
}

/// Tests that touch the shared collector hold this lock, so parallel test threads do not take each other's usage.
#[cfg(test)]
pub(crate) static CLI_USAGE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn note_claude_cli_usage(model: &str, input: u64, output: u64, cache_read: u64) {
    if booked_at_once(model, input, output, 0, cache_read) {
        return;
    }
    let mut map = CLAUDE_CLI_USAGE.lock().unwrap_or_else(|e| e.into_inner());
    let e = map.entry(model.to_string()).or_insert([0; 3]);
    e[0] += input;
    e[1] += output;
    e[2] += cache_read;
}

/// The arguments of one Triangle call through `claude -p`: no tools, no MCP server of the person, the effort of the
/// role, and the role's system prompt in place of the Claude Code one.
fn claude_cli_args(model: &str, effort: Option<&str>, system: &str) -> Vec<String> {
    let mut args: Vec<String> = ["-p", "--model", model, "--output-format", "json", "--tools", "", "--strict-mcp-config",
                                 "--mcp-config", r#"{"mcpServers":{}}"#, "--no-session-persistence"]
        .iter().map(|s| s.to_string()).collect();
    if let Some(level) = effort.map(str::trim).filter(|l| matches!(*l, "low" | "medium" | "high" | "xhigh" | "max")) {
        args.extend(["--effort".to_string(), level.to_string()]);
    }
    if !system.trim().is_empty() {
        args.extend(["--system-prompt".to_string(), system.to_string()]);
    }
    args
}

fn complete_via_claude_cli(
    cfg: &Value,
    system: &str,
    history: &[Value],
    started: Instant,
) -> Result<CompletionResponse, String> {
    let model = cfg["model"].as_str().map(str::trim).filter(|m| !m.is_empty()).unwrap_or("sonnet");
    let mut prompt = String::new();
    for m in history {
        let role = m["role"].as_str().unwrap_or("user");
        let content = m["content"].as_str().unwrap_or("");
        if history.len() == 1 && role == "user" {
            prompt.push_str(content);
        } else {
            prompt.push_str(&format!("[{role}]\n{content}\n\n"));
        }
    }
    // The shared command keeps the key variables out and the user settings, hooks and plugins of the person away.
    let mut cmd = match std::env::var("PENELOPE_CLAUDE_BIN").ok().filter(|b| !b.trim().is_empty()) {
        Some(bin) => {
            let mut c = std::process::Command::new(bin);
            for key in ["ANTHROPIC_API_KEY", "CLAUDE_API_KEY", "CLAUDECODE"] {
                c.env_remove(key);
            }
            c.args(crate::claudecli::isolation_flags(&Value::Null));
            c
        }
        None => crate::claudecli::print_command(&Value::Null),
    };
    cmd.args(claude_cli_args(model, cfg["effort"].as_str(), system));
    cmd.arg(&prompt);
    let output = cmd
        .output()
        .map_err(|e| format!("claude-cli failed to start for triangle role: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "claude-cli exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let parsed: Value = serde_json::from_str(raw.trim())
        .map_err(|e| format!("claude-cli JSON parse error: {e}"))?;
    let text = parsed["result"].as_str().unwrap_or("").to_string();
    let usage = &parsed["usage"];
    let in_tokens = usage["input_tokens"].as_u64().unwrap_or(0)
        + usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
    let cache_read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
    let out_tokens = usage["output_tokens"].as_u64().unwrap_or(0);
    note_claude_cli_usage(model, in_tokens, out_tokens, cache_read);
    Ok(CompletionResponse {
        text,
        finish_reason: "stop".to_string(),
        in_tokens,
        out_tokens,
        latency_ms: started.elapsed().as_millis() as u64,
        is_local: false,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_url_that_only_contains_localhost_is_not_local() {
        for url in ["http://localhost:11434/v1", "http://127.0.0.1:11435", "http://[::1]:8080/v1", "HTTP://LOCALHOST/v1",
                    "http://ollama.localhost:11434/v1", "ws://localhost:9000", "http://127.0.1.1:8000", "http://0.0.0.0:11434"] {
            assert!(is_local_model_cfg(&json!({"kind": "openai", "base_url": url})), "{}", url);
        }
        for url in ["https://nostos.localhost.example.com/v1", "https://api.example.com/v1?next=localhost",
                    "https://127.0.0.1.example.com/v1", "http://192.168.1.20:11434/v1"] {
            assert!(!is_local_model_cfg(&json!({"kind": "openai", "base_url": url})), "{}", url);
        }
        assert!(is_local_model_cfg(&json!({"kind": "ollama", "base_url": "http://192.168.1.20:11434"})));
    }

    #[test]
    fn resolve_triangle_role_model_honours_the_cloud_alias() {
        let dir = std::env::temp_dir().join(format!("penelope-wm-alias-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["triangle"]["slots"]["telemach"] = json!({"kind": "openai", "base_url": "http://127.0.0.1:11436/v1", "model": "telemach"});
        let local = resolve_triangle_role_model(&ctx, TriangleRole::Telemach);
        assert_eq!(local["model"], "telemach");
        for alias in ["cloud", "provider", "cloud_provider", "nostos"] {
            ctx.cfg["triangle"]["worker_mode"] = json!(alias);
            let picked = resolve_triangle_role_model(&ctx, TriangleRole::Telemach);
            assert_ne!(picked["model"], "telemach", "{}", alias);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    #[test]
    fn claude_cli_role_runs_without_mcp_and_with_its_effort() {
        let args = claude_cli_args("haiku", Some("low"), "sys");
        let joined = args.join(" ");
        assert!(joined.contains("--strict-mcp-config --mcp-config {\"mcpServers\":{}}"), "{joined}");
        assert!(joined.contains("--effort low"), "{joined}");
        assert!(joined.contains("--model haiku"), "{joined}");
        assert!(joined.contains("--system-prompt sys"), "{joined}");
        assert!(!claude_cli_args("haiku", Some("bogus"), "").join(" ").contains("--effort"));
        assert!(!claude_cli_args("haiku", None, "").join(" ").contains("--system-prompt"));
    }

    #[test]
    fn claude_cli_usage_is_kept_per_model_with_cache_reads_apart() {
        let _lock = CLI_USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _ = take_claude_cli_usage();
        note_claude_cli_usage("haiku", 100, 10, 1000);
        note_claude_cli_usage("haiku", 50, 5, 0);
        note_claude_cli_usage("sonnet", 7, 3, 70);
        let got = take_claude_cli_usage();
        assert_eq!(got, vec![("haiku".to_string(), [150, 15, 1000]), ("sonnet".to_string(), [7, 3, 70])]);
        assert!(take_claude_cli_usage().is_empty());
    }
    use crate::llm::fake;

    #[test]
    fn http_backend_sends_prefill_stop_temp_and_captures_length_finish_reason() {
        let (addr, seen) = fake::serve(vec![(
            200,
            json!({
                "choices": [{
                    "finish_reason": "length",
                    "message": { "role": "assistant", "content": "    return a + b" }
                }],
                "usage": { "prompt_tokens": 110, "completion_tokens": 360 }
            })
            .to_string(),
        )]);

        let dir = std::env::temp_dir().join(format!(
            "penelope-ltp-backend-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["triangle"]["slots"]["telemach"] = json!({
            "kind": "openai",
            "base_url": format!("{addr}/v1"),
            "model": "telemach-test",
            "api_key": "local",
        });

        let backend = HttpOpenAiBackend::from_ctx(&ctx);
        assert!(backend.role_is_local(TriangleRole::Telemach));
        let resp = backend
            .complete(&CompletionRequest {
                role: TriangleRole::Telemach,
                system: "sys".into(),
                messages: vec![ChatMessage::user("implement add")],
                assistant_prefill: Some("```python\ndef add(a, b):\n".into()),
                stop: vec!["\n```".into()],
                max_tokens: 360,
                temperature: 0.15,
                latent_plug_id: None,
            })
            .unwrap();

        assert_eq!(resp.finish_reason, "length");
        assert_eq!(resp.in_tokens, 110);
        assert_eq!(resp.out_tokens, 360);
        assert!(resp.is_local);

        let recorded = seen.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let body = &recorded[0].body;
        assert_eq!(body["max_tokens"], 360);
        assert_eq!(body["stop"], json!(["\n```"]));
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.last().unwrap()["role"], "assistant");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_chosen_level_reaches_the_call_of_its_role_and_nothing_else_does() {
        let mut ctx = crate::config::load(std::path::Path::new("/nonexistent-triangle-effort"));
        ctx.cfg["main"] = json!({"kind": "openai", "base_url": "https://token-plan.ap-southeast-1.maas.aliyuncs.com/compatible-mode/v1",
                                 "model": "deepseek-v4.1-flash", "api_key_env": "DASHSCOPE_API_KEY", "effort": "max"});
        ctx.cfg["triangle"]["slots"] = json!({"nostos": {"kind": "claude-cli", "model": "haiku", "effort": "high"}});
        let sent = |ctx: &Ctx, role| call_setting(resolve_triangle_role_model(ctx, role), false, 360);
        // The level of the main model or of a slot setting alone changes nothing: those were always there.
        for role in [TriangleRole::Orchestrator, TriangleRole::Nostos] {
            let cfg = sent(&ctx, role);
            assert_eq!((&cfg["effort"], &cfg["max_tokens"]), (&json!("low"), &json!(360)), "{cfg}");
        }
        ctx.cfg["triangle"]["efforts"] = json!({"orchestrator": "xhigh", "nostos": "medium"});
        let planner = sent(&ctx, TriangleRole::Orchestrator);
        assert_eq!(planner["effort"], json!("max"), "the nearest level DeepSeek takes at Alibaba: {planner}");
        assert_eq!(planner["max_tokens"], json!(360 + 16_384));
        assert!(planner["chosen_effort"].is_null(), "an own field never leaves the program");
        assert_eq!(sent(&ctx, TriangleRole::Nostos)["effort"], json!("medium"));
        let local = call_setting(json!({"model": "telemach", "effort": "high", "chosen_effort": "max"}), true, 360);
        assert!(local["effort"].is_null() && local["max_tokens"] == json!(360), "{local}");
    }

    #[test]
    fn lplg_bridge_posts_canonical_frame_with_token_and_falls_back_on_404_or_remote() {
        use crate::triangle::protocol::{decode_latent_plug, LPLG_FLAG_SUBQ4};
        use std::io::Write;
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            let mut seen_auth = None;
            let mut seen_plug_header = None;
            let mut seen_plug_body = None;
            let mut decoded_frame = None;
            for (idx, stream) in listener.incoming().take(3).enumerate() {
                let stream = stream.unwrap();
                let mut reader = BufReader::new(stream);
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut headers = Vec::new();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
                        break;
                    }
                    let low = line.trim().to_ascii_lowercase();
                    if let Some(n) = low.strip_prefix("content-length:") {
                        len = n.trim().parse().unwrap_or(0);
                    }
                    headers.push(line.trim().to_string());
                }
                let mut body_bytes = vec![0u8; len];
                let _ = reader.read_exact(&mut body_bytes);
                let mut stream = reader.into_inner();

                if idx == 0 && first.starts_with("POST /v1/triangle/plug") {
                    for line in &headers {
                        if let Some(v) = line.strip_prefix("Authorization: ").or_else(|| line.strip_prefix("authorization: ")) {
                            seen_auth = Some(v.trim().to_string());
                        }
                    }
                    decoded_frame = decode_latent_plug(&body_bytes).ok();
                    let resp_body = json!({"plug_id": "plug-live-42", "ok": true}).to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else if idx == 1 && first.starts_with("POST /v1/chat/completions") {
                    for line in &headers {
                        if let Some(v) = line.strip_prefix("X-Laertes-Latent-Plug: ").or_else(|| line.strip_prefix("x-laertes-latent-plug: ")) {
                            seen_plug_header = Some(v.trim().to_string());
                        }
                    }
                    if let Ok(v) = serde_json::from_slice::<Value>(&body_bytes) {
                        seen_plug_body = v["latent_plug_id"].as_str().map(str::to_string);
                    }
                    let resp_body = json!({
                        "choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}],
                        "usage": {"prompt_tokens": 4, "completion_tokens": 2}
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(resp.as_bytes());
                } else {
                    // 404 fallback probe on third request
                    let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found";
                    let _ = stream.write_all(resp.as_bytes());
                }
                let _ = stream.flush();
            }
            (seen_auth, decoded_frame, seen_plug_header, seen_plug_body)
        });

        let prev_tok = std::env::var("LAERTES_LOCAL_TOKEN").ok();
        std::env::set_var("LAERTES_LOCAL_TOKEN", "secret-local-tok");

        let dir = std::env::temp_dir().join(format!(
            "penelope-lplg-bridge-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        let local_cfg = json!({
            "kind": "openai",
            "base_url": format!("http://{addr}/v1"),
            "model": "local-test",
            "api_key": "local",
        });
        ctx.cfg["triangle"]["slots"]["utis"] = local_cfg.clone();
        ctx.cfg["triangle"]["slots"]["telemach"] = local_cfg;
        ctx.cfg["main"] = json!({
            "kind": "openai",
            "base_url": "https://api.openai.com/v1",
            "model": "gpt-4o",
            "api_key_env": "",
        });
        let backend = HttpOpenAiBackend::from_ctx(&ctx);

        let payload = LatentPlugPayload::new(LPLG_FLAG_SUBQ4, 4, 16, vec![1, 2, 3, 4]);
        let handoff = perform_latent_plug_handoff(&backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(handoff.mode, DualModeHandoff::WhiteBoxLatentPlug);
        assert_eq!(handoff.plug_id.as_deref(), Some("plug-live-42"));

        // Propagate returned plug_id to the receiving local call
        let resp = backend
            .complete(&CompletionRequest {
                role: TriangleRole::Telemach,
                system: "sys".into(),
                messages: vec![ChatMessage::user("run")],
                assistant_prefill: None,
                stop: Vec::new(),
                max_tokens: 64,
                temperature: 0.1,
                latent_plug_id: handoff.plug_id.clone(),
            })
            .unwrap();
        assert_eq!(resp.text, "ok");

        // 404 falls back gracefully to HybridLtpV2PreWarm
        let fallback_404 = perform_latent_plug_handoff(&backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(fallback_404.mode, DualModeHandoff::HybridLtpV2PreWarm);
        assert!(fallback_404.plug_id.is_none());
        assert_eq!(fallback_404.fallback_reason.as_deref(), Some("http_404"));

        // Remote hop falls back immediately without hitting network
        let remote_fb = perform_latent_plug_handoff(&backend, TriangleRole::Orchestrator, TriangleRole::Telemach, &payload, false);
        assert_eq!(remote_fb.mode, DualModeHandoff::HybridLtpV2PreWarm);
        assert!(remote_fb.plug_id.is_none());

        let (seen_auth, decoded_frame, seen_plug_header, seen_plug_body) = server.join().unwrap();
        match prev_tok {
            Some(v) => std::env::set_var("LAERTES_LOCAL_TOKEN", v),
            None => std::env::remove_var("LAERTES_LOCAL_TOKEN"),
        }
        assert_eq!(seen_auth.as_deref(), Some("Bearer secret-local-tok"));
        assert_eq!(decoded_frame, Some(payload));
        assert_eq!(seen_plug_header.as_deref(), Some("plug-live-42"));
        assert_eq!(seen_plug_body.as_deref(), Some("plug-live-42"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_http_worker_is_booked_once_under_its_own_price() {
        let _lock = CLI_USAGE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("penelope-http-book-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".penelope")).unwrap();
        let mut ctx = crate::config::load(&dir.join(".penelope"));
        ctx.cfg["eur_per_usd"] = json!(1.0);
        ctx.cfg["prices"] = json!({"opus": [4.0, 20.0], "deepseek-chat": [0.25, 1.0]});
        ctx.cfg["main"] = json!({"kind": "claude-cli", "model": "opus"});
        let _ = book_claude_cli_usage(&ctx, "other");
        let before = crate::cost::total_eur(&ctx);
        note_http_usage("deepseek-chat", 1_000_000, 1_000_000, 0, 0);
        let m: crate::triangle::metrics::TriangleMetrics = serde_json::from_value(json!({
            "task_id": "t", "succeeded": true, "escalated": false, "cloud_tokens_used": 1_000_000, "local_tokens_used": 0,
            "monolith_baseline_tokens": 0, "saved_tokens": 0, "saved_pct": 0.0, "hops": 0, "local_retries": 0, "p50_frame_us": 0.0,
            "p99_frame_us": 0.0, "packet_loss_count": 0, "sisyphus_interventions": 0, "cascade_escalations": 0, "speculate_hits": 0,
            "budget_regime": "", "cloud_in_tokens": 1_000_000
        })).unwrap();
        let (tin, _, eur) = book_triangle_metrics(&ctx, "triangle", "opus", &m);
        assert_eq!(tin, 1_000_000);
        assert!((eur - 0.25).abs() < 1e-9 && (crate::cost::total_eur(&ctx) - before - 0.25).abs() < 1e-9, "{eur}");
        assert!((crate::cost::today_saved_eur(&ctx) - 3.75).abs() < 1e-9, "{}", crate::cost::saved_summary(&ctx));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plug_neg_cache_suppresses_repeated_404_and_transport_calls_and_respects_ttls() {
        use crate::triangle::protocol::LPLG_FLAG_SUBQ4;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        struct StubLocalBackend {
            base_url: String,
        }
        impl LtpInferenceBackend for StubLocalBackend {
            fn complete(&self, _req: &CompletionRequest) -> Result<CompletionResponse, String> {
                unreachable!("complete is not called by perform_latent_plug_handoff")
            }
            fn role_is_local(&self, _role: TriangleRole) -> bool {
                true
            }
            fn role_base_url(&self, _role: TriangleRole) -> Option<String> {
                Some(self.base_url.clone())
            }
        }

        // 1. HTTP 404 is negative-cached so the second handoff makes zero network calls until cleared.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                hits_srv.fetch_add(1, Ordering::SeqCst);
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
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                let mut stream = reader.into_inner();
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found");
                let _ = stream.flush();
            }
        });

        let backend = StubLocalBackend { base_url: format!("http://{addr}/v1") };
        let payload = LatentPlugPayload::new(LPLG_FLAG_SUBQ4, 4, 16, vec![1, 2, 3, 4]);

        let first = perform_latent_plug_handoff(&backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(first.mode, DualModeHandoff::HybridLtpV2PreWarm);
        assert_eq!(first.fallback_reason.as_deref(), Some("http_404"));
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let second = perform_latent_plug_handoff(&backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(second.mode, DualModeHandoff::HybridLtpV2PreWarm);
        assert_eq!(second.fallback_reason.as_deref(), Some("plug_neg_cached"));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "second call must hit neg cache without TCP connection");

        clear_plug_neg_cache();
        let third = perform_latent_plug_handoff(&backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(third.fallback_reason.as_deref(), Some("http_404"));
        assert_eq!(hits.load(Ordering::SeqCst), 2, "clearing cache allows probing again");
        server.join().unwrap();

        // 2. Transport error (closed local port) is negative-cached on the second immediate call.
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);
        let dead_backend = StubLocalBackend { base_url: format!("http://{closed_addr}/v1") };
        let t1 = perform_latent_plug_handoff(&dead_backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert!(t1.fallback_reason.as_deref().unwrap_or("").starts_with("transport_unavailable:"));
        let t2 = perform_latent_plug_handoff(&dead_backend, TriangleRole::Utis, TriangleRole::Telemach, &payload, false);
        assert_eq!(t2.fallback_reason.as_deref(), Some("plug_neg_cached"));

        // 3. Direct TTL expiry checks for 60s (404/405/501) and 15s (transport).
        let now = Instant::now();
        let ep_404 = format!("http://127.0.0.1:19991/v1/triangle/plug");
        let ep_err = format!("http://127.0.0.1:19992/v1/triangle/plug");
        plug_neg_cache_record(&ep_404, now, PLUG_NEG_CACHE_UNSUPPORTED_TTL);
        plug_neg_cache_record(&ep_err, now, PLUG_NEG_CACHE_TRANSPORT_TTL);
        assert!(plug_neg_cache_hit(&ep_404, now + Duration::from_secs(59)));
        assert!(!plug_neg_cache_hit(&ep_404, now + Duration::from_secs(61)));
        assert!(plug_neg_cache_hit(&ep_err, now + Duration::from_secs(14)));
        assert!(!plug_neg_cache_hit(&ep_err, now + Duration::from_secs(16)));
    }
}
