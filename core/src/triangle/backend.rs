//! Live async-capable HTTP OpenAI/Anthropic inference backend for LTP v2 (`Laertes-Dreieck v3`).
//!
//! Connects stateless local specialists on `127.0.0.1` (`Utis`, `Telemach`, `Nostos`) with the
//! stateful `Orchestrator` and an optional pluggable `CloudWorker` (`cloud:fast`) for single-slot
//! escalations, with full support for assistant code prefill, stop sequences, temperature control,
//! and `finish_reason == "length"` auto-continuation.

use crate::config::Ctx;
use crate::triangle::roles::TriangleRole;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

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
}

pub fn probe_tcp_ready(host_port: &str) -> bool {
    let Ok(addr) = host_port.parse::<SocketAddr>() else {
        return false;
    };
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

pub fn resolve_triangle_role_model(ctx: &Ctx, role: TriangleRole) -> Value {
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

    // Worker roles (`Utis`, `Telemach`, `Nostos`): local port probe -> Ollama -> fallback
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
        if probe_tcp_ready("127.0.0.1:11434") {
            return local_spec_cfg(11434, role);
        }
        let mut fallback = {
            let cand = &ctx.cfg[if role == TriangleRole::Telemach {
                "weak"
            } else {
                "scout"
            }];
            if has_usable_http_model(cand) {
                cand.clone()
            } else if has_usable_http_model(&ctx.cfg["weak"]) {
                ctx.cfg["weak"].clone()
            } else if has_usable_http_model(&ctx.cfg["main"]) {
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

    if spec.starts_with("http://") || spec.starts_with("https://") {
        let mut cfg = local_spec_cfg(11435, role);
        cfg["base_url"] = json!(spec);
        return cfg;
    }

    let mut base = if ctx.cfg["weak"]["base_url"].is_string() {
        ctx.cfg["weak"].clone()
    } else {
        ctx.cfg["main"].clone()
    };
    base["model"] = json!(spec);
    base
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

    fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, String> {
        let mut cfg = self.model_for(req.role).clone();
        let is_local = is_local_model_cfg(&cfg);
        if let Some(obj) = cfg.as_object_mut() {
            obj.remove("reasoning_effort");
            if is_local {
                obj.remove("effort");
            } else {
                // Prevent hidden reasoning tokens from starving single-slot code completions
                obj.insert("effort".to_string(), json!("low"));
            }
        }
        let is_anthropic = crate::llm::kind_of(&cfg) == "anthropic";
        if req.max_tokens > 0 {
            cfg["max_tokens"] = json!(req.max_tokens);
        }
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
        let reply = crate::llm::chat(&cfg, &req.system, &history, &[])?;
        let latency_ms = started.elapsed().as_millis() as u64;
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

#[cfg(test)]
mod tests {
    use super::*;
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
}
